// The printer's own spool library (port of Valve Oil's vo_spool_library.py)
//
// A SpoolManager connected to the library that vo-services serves on this
// printer, with settings of its own. It loads when moonraker.conf has no
// [spoolman], needs no section, and stays out of the print history and the
// announcements. Its active spool has a key of its own, so a number from a
// Spoolman server is never charged here.

use super::*;

const HOST: &str = "127.0.0.1:7135/spools";
/// Each spool's use is written at most once a minute
const SYNC_RATE: i64 = 60;
pub(super) const ACTIVE_SPOOL_KEY: &str = "vo_spool_library.spool_id";
const ACTIONS: [&str; 5] = ["find", "start", "new", "give", "filament"];
/// Longer than any name in the filament library
const MAX_TEXT: usize = 128;

pub struct SpoolLibrary {
    pub manager: Rc<SpoolManager>,
}

pub(super) fn is_hex(text: &str, digits: std::ops::RangeInclusive<usize>) -> bool {
    digits.contains(&text.len()) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A tag's UID, as Klipper writes it
pub(super) fn is_uid(text: &str) -> bool {
    is_hex(text, 8..=20) && text.len() % 2 == 0 && text == text.to_uppercase()
}

/// A read's number, as Klipper writes it
pub(super) fn is_lower_hex(text: &str, digits: usize) -> bool {
    is_hex(text, digits..=digits) && text == text.to_lowercase()
}

/// None for null too, an error for what isn't as `f` takes it
pub(super) fn optional<T>(args: &Map<String, Value>, name: &str, f: impl Fn(&Value) -> Option<T>) -> Result<Option<T>, ()> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => f(v).map(Some).ok_or(()),
    }
}

pub(super) fn slot_of(args: &Map<String, Value>) -> Result<i64, ()> {
    args.get("slot").and_then(Value::as_i64).filter(|slot| (0..=16).contains(slot)).ok_or(())
}

fn is_filament(value: &Value) -> bool {
    let is_text = |v: &Value| v.is_null() || v.as_str().is_some_and(|t| t.chars().count() <= MAX_TEXT && !t.chars().any(|c| c.is_ascii_control()));
    let is_color = |v: &Value| v.as_str().is_some_and(|c| is_hex(c, 6..=6));
    value.is_object()
        && ["library", "vendor", "name", "material"].iter().all(|name| is_text(&value[name]))
        && value["colors"].as_array().is_some_and(|colors| colors.len() <= 16 && colors.iter().all(is_color))
        && value.get("gradient").is_none_or(Value::is_boolean)
}

/// A slot's request in the form Klipper sends it: the read's number, and what the library is asked
fn slot_request(args: &Map<String, Value>) -> Result<(String, Value), ()> {
    let slot = slot_of(args)?;
    let read = args.get("read").and_then(Value::as_str).filter(|r| is_lower_hex(r, 16)).ok_or(())?;
    let action = args.get("action").and_then(Value::as_str).filter(|a| ACTIONS.contains(a)).ok_or(())?;
    let spool = optional(args, "spool", |v| v.as_i64().filter(|s| *s > 0))?;
    let tag = optional(args, "tag", |v| v.as_str().filter(|t| is_uid(t)).map(String::from))?;
    let filament = optional(args, "filament", |v| is_filament(v).then(|| v.clone()))?;
    Ok((read.into(), json!({"slot": slot, "action": action, "spool": spool, "tag": tag, "filament": filament})))
}

impl SpoolLibrary {
    pub fn new() -> Result<Rc<Self>, ConfigError> {
        let manager = SpoolManager::connected_to("http", HOST, SYNC_RATE, true)?;
        let sm = manager.clone();
        let slot = remote(move |args| match slot_request(&args) {
            Ok((read, body)) => {
                let sm = sm.clone();
                spawn(async move { sm.answer_slot(&read, body).await });
            }
            Err(()) => log::warn!("vo_spool_library: ignored a slot request that isn't in the form Klipper sends"),
        });
        server().register_remote_method("vo_spool_library_slot", slot).map_err(|e| ConfigHelper::error(e.message))?;
        Ok(Rc::new(SpoolLibrary { manager }))
    }
}

impl SpoolManager {
    async fn answer_slot(&self, read: &str, body: Value) {
        let slot = body["slot"].clone();
        let answer = {
            // one at a time, so the library has them in Klipper's order
            let _in_order = self.registering.lock().await;
            self.ask_library(body).await
        };
        let spool = answer.unwrap_or_else(|e| {
            // the request holds a tag's UID, so only what went wrong is logged
            log::warn!("vo_spool_library: no answer for slot {}: {}", slot, e);
            "0 CHECK=1".into()
        });
        self.tell_klipper(&format!("_VO_SPOOL_LIBRARY_TAG SLOT={} READ={} SPOOL={}", slot, read, spool)).await;
    }

    async fn ask_library(&self, body: Value) -> Result<String, String> {
        if !self.ws_connected.get() || self.is_closing.get() {
            return Err("not connected".into());
        }
        let response = self.ask("POST", "spool/slot", Some(body)).await;
        if response.has_error() {
            return Err(format!("status {}", response.status_code));
        }
        match response.json().map_err(|_| "not JSON")?.get("spool") {
            None => Err("no spool in the answer".into()),
            Some(Value::Null) => Ok("0".into()),
            Some(spool) => Ok(format!("{}{}", tags::id_of(spool)?, colors_of(&spool["filament"]))),
        }
    }
}

/// The colors of a filament that has several, which its spool's tag may not know all of, and whether they blend
fn colors_of(filament: &Value) -> String {
    let colors = filament["multi_color_hexes"].as_str().unwrap_or("");
    if !colors.contains(',') || !colors.split(',').all(|c| is_hex(c, 6..=6)) {
        return String::new();
    }
    format!(" COLORS={} GRADIENT={}", colors, (filament["multi_color_direction"] == "longitudinal") as u8)
}

#[async_trait(?Send)]
impl Component for SpoolLibrary {
    fn has_init(&self) -> bool {
        true
    }

    async fn component_init(self: Rc<Self>) -> Result<(), ServerError> {
        // an error would be a warning in every client
        if let Err(e) = self.manager.clone().component_init().await {
            log::error!("vo_spool_library: spools aren't counted: {}", e.message);
        }
        Ok(())
    }

    async fn close(self: Rc<Self>) {
        self.manager.clone().close().await;
    }
}
