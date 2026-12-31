// QIDI's config table (from QIDI's changes to moonraker/components/database.py)
//
// Rows of a section, a key and a text. They hold the touchscreen's settings
// and, in the section print_state, what a print needs to go on after a power
// cut. Klipper and vo-qidi-agent use the same rows, so each write is a
// transaction of its own and none stays open.

use super::*;
use crate::components::history::History;
use crate::components::klippy_apis::SubCallback;
use crate::pyfmt::py_str;
use indexmap::IndexMap;
use rusqlite::types::Value as Sql;

const CONFIG_TABLE: &str = "config";
/// The record of the print that runs, or that a power cut or an error ended
const PRINT_STATE: &str = "print_state";
/// The most objects a resumed print's command names
const MAX_OBJECTS: usize = 64;

/// The settings kept in memory, with QIDI's defaults
const DEFAULTS: [(&str, &str); 39] = [
    ("box.auto_read_rfid", "1"),
    ("box.auto_refill", "1"),
    ("box.self_test", "1"),
    ("ai.noodle_detection", "0"),
    ("ai.sensitivity", "HIGH"),
    ("ai.spool_detection", "0"),
    ("ai.foreign_object_detection", "0"),
    ("ai.bed_detection", "0"),
    ("printing.cache", "1"),
    ("printing.polar_cooler", "1"),
    ("general.video", "1"),
    ("general.sound", "1"),
    ("general.sleep_time", "5"),
    ("general.chamber_light", "1"),
    ("general.screen_state", "1"),
    ("general.indicator_light", "1"),
    ("general.language", "en_US"),
    ("general.lan_mode", "0"),
    ("general.startup_guide", "1"),
    ("general.expert_mode", "0"),
    ("general.wlan", "1"),
    ("general.self_check_state", "0"),
    ("general.url_domain", "uat-cn"),
    ("user.nickname", ""),
    ("user.avatarUrl", ""),
    ("user.token", ""),
    ("user.userId", ""),
    ("user.region", "NA"),
    ("user.alias", ""),
    ("mqtt.account", ""),
    ("mqtt.password", ""),
    ("mqtt.shard", ""),
    ("p2p.license", ""),
    ("p2p.connect", ""),
    ("p2p.peer", ""),
    ("p2p.p2pPassword", ""),
    // these two are lists, see default_of
    ("nozzle.type", ""),
    ("nozzle.diameter", ""),
    ("update.close_loop_hd_version", ""),
];

/// Settings kept at one value, as Valve Oil keeps them in Moonraker
/// (vo_moonraker_fixes.py, PINNED): LAN only mode on, and the detections of a
/// service that never runs off
const PINNED: [(&str, &str); 5] = [
    ("general.lan_mode", "1"),
    ("ai.noodle_detection", "0"),
    ("ai.spool_detection", "0"),
    ("ai.foreign_object_detection", "0"),
    ("ai.bed_detection", "0"),
];

pub(super) type Settings = RefCell<IndexMap<String, Value>>;

fn default_of(name: &str) -> Option<Value> {
    match name {
        "nozzle.type" => Some(json!(["hardened_steel"])),
        "nozzle.diameter" => Some(json!(["0.4"])),
        "user.alias" => {
            let info = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
            let serial = info.lines().find(|l| l.contains("Serial")).and_then(|l| l.split(':').nth(1)).map(|s| s.trim().to_uppercase());
            let serial: Vec<char> = serial.unwrap_or_else(|| "0000000000".into()).chars().collect();
            let (first, last) = (&serial[..serial.len().min(3)], &serial[serial.len().saturating_sub(3)..]);
            Some(json!(format!("3DP-{}-{}", String::from_iter(first), String::from_iter(last))))
        }
        _ => DEFAULTS.iter().find(|(n, _)| *n == name).map(|(_, v)| json!(v)),
    }
}

pub(super) fn default_settings() -> Settings {
    RefCell::new(DEFAULTS.iter().filter_map(|(n, _)| Some((n.to_string(), default_of(n)?))).collect())
}

fn pinned_value(name: &str) -> Option<&'static str> {
    PINNED.iter().find(|(n, _)| *n == name).map(|(_, v)| *v)
}

pub(super) struct ConfigTable;

impl SqlTableDefinition for ConfigTable {
    fn name(&self) -> &str {
        CONFIG_TABLE
    }
    fn version(&self) -> i64 {
        1
    }
    fn prototype(&self) -> String {
        format!(
            "\n    {} (\n        id INTEGER PRIMARY KEY AUTOINCREMENT,\n        section TEXT NOT NULL,\n        key TEXT NOT NULL,\n        value TEXT,\n        UNIQUE(section, key)\n    )\n",
            CONFIG_TABLE
        )
    }
    fn migrate(&self, _last_version: i64, _db: &MoonrakerDatabase) -> Result<(), ServerError> {
        Ok(())
    }
}

/// A value as Python's sqlite3 stores it. A list or an object becomes JSON bytes
fn to_sql(v: Value) -> Sql {
    match v {
        Value::Null => Sql::Null,
        Value::Bool(b) => Sql::Integer(b as i64),
        Value::Number(n) => match n.as_i64() {
            Some(i) => Sql::Integer(i),
            None => Sql::Real(n.as_f64().unwrap_or(0.0)),
        },
        Value::String(s) => Sql::Text(s),
        v => Sql::Blob(v.to_string().into_bytes()),
    }
}

fn to_json(v: ValueRef) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
        // JSON from a list or an object
        ValueRef::Blob(b) => json!(String::from_utf8_lossy(b)),
    }
}

/// A stored setting as QIDI's keeps it in memory, a list or object read from its JSON
fn decoded(v: Value) -> Value {
    let text = v.as_str().map(str::trim_start).filter(|t| t.starts_with(['[', '{']));
    text.and_then(|t| serde_json::from_str(t).ok()).unwrap_or(v)
}

type Row = (String, String, Value);

impl SqlProvider {
    fn config_get(&self, section: &str, key: &str) -> Result<Option<Value>, ServerError> {
        let mut stmt = self.conn.prepare_cached(&format!("SELECT value FROM {} WHERE section = ? AND key = ?", CONFIG_TABLE))?;
        let mut rows = stmt.query(params![section, key])?;
        Ok(rows.next()?.map(|r| r.get_ref(0).map(to_json)).transpose()?)
    }

    fn config_section(&self, section: &str) -> Result<Map<String, Value>, ServerError> {
        let mut stmt = self.conn.prepare_cached(&format!("SELECT key, value FROM {} WHERE section = ?", CONFIG_TABLE))?;
        let rows = stmt.query_map(params![section], |r| Ok((r.get(0)?, to_json(r.get_ref(1)?))))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn config_set(&self, rows: Vec<Row>) -> Result<(), ServerError> {
        Ok(self.with_commit(|c| {
            let mut stmt = c.prepare_cached(&format!(
                "INSERT INTO {} (section, key, value) VALUES(?, ?, ?) ON CONFLICT(section, key) DO UPDATE SET value=excluded.value",
                CONFIG_TABLE
            ))?;
            for (section, key, value) in rows {
                stmt.execute(params![section, key, to_sql(value)])?;
            }
            Ok(())
        })?)
    }

    fn config_delete(&self, section: &str, key: Option<&str>) -> Result<(), ServerError> {
        self.with_commit(|c| match key {
            None => c.execute(&format!("DELETE FROM {} WHERE section = ?", CONFIG_TABLE), params![section]),
            Some(k) => c.execute(&format!("DELETE FROM {} WHERE section = ? AND key = ?", CONFIG_TABLE), params![section, k]),
        })?;
        Ok(())
    }
}

/// QIDI's answer to a request that failed, which its clients look for in the result
fn answer(what: &str, res: Result<Value, ServerError>) -> ApiResult {
    Ok(res.unwrap_or_else(|e| {
        log::error!("Failed to {}: {}", what, e);
        json!({"status": "error", "message": format!("Failed to {}: {}", what, e.message)})
    }))
}

/// A resumed print's command, from the record of the print
fn resume_command(mut record: Map<String, Value>) -> String {
    let list = |v: Option<&Value>| v.and_then(Value::as_str).and_then(|t| serde_json::from_str::<Vec<Value>>(t).ok());
    let (mut objects, mut excluded) = match (list(record.get("all_objects")), list(record.get("exclude_objects"))) {
        (Some(o), e) if e.is_some() || !record.contains_key("exclude_objects") => (o, e.unwrap_or_default()),
        (None, Some(e)) if !record.contains_key("all_objects") => (vec![], e),
        _ => Default::default(),
    };
    if objects.len() > MAX_OBJECTS {
        log::warn!("Object count ({}) exceeds limit {}. Clearing object data for flow control.", objects.len(), MAX_OBJECTS);
        (objects, excluded) = Default::default();
    }
    for obj in objects.iter_mut().filter_map(Value::as_object_mut) {
        if let Some(center) = obj.get("center").and_then(Value::as_array) {
            obj["center"] = json!(center.iter().map(py_str).collect::<Vec<_>>().join(","));
        }
        // every fifth point of a long outline, and its last
        if let Some(outline) = obj.get("polygon").and_then(Value::as_array).filter(|p| p.len() > 30) {
            let mut fewer: Vec<&Value> = outline.iter().step_by(5).collect();
            if fewer.last() != outline.last().as_ref() {
                fewer.extend(outline.last());
            }
            obj["polygon"] = json!(json!(fewer).to_string());
        }
    }
    record.insert("all_objects".into(), json!(objects));
    record.insert("exclude_objects".into(), json!(excluded));
    for key in ["gcode_position", "homing_position", "base_position"] {
        let given = match record.get(key) {
            None => Some(vec![]),
            v => list(v).and_then(|p| p.iter().take(4).map(crate::common::value_to_float).collect::<Option<Vec<f64>>>()),
        };
        let mut position = given.unwrap_or_else(|| {
            log::error!("Failed to parse {}", key);
            vec![]
        });
        position.resize(4, 0.0);
        record.insert(key.into(), json!(position));
    }
    use base64::Engine;
    let state = json!({"params": record, "timestamp": crate::utils::time_now()}).to_string();
    format!("SDCARD_POWER_OFF_CONTINUES_PINT_FILE STATE={}", base64::engine::general_purpose::STANDARD.encode(state))
}

impl MoonrakerDatabase {
    pub(super) fn register_config_table(self: &Rc<Self>) -> Result<(), ServerError> {
        let srv = server();
        self.register_table(&ConfigTable)?;
        macro_rules! config_endpoint {
            ($name:literal, $type:ident, $method:ident) => {{
                let d = self.clone();
                srv.register_endpoint(concat!("/server/database/config/", $name), RequestType::$type, callback(move |req: WebRequest| {
                    let d = d.clone();
                    async move { d.$method(req).await }
                }))?;
            }};
        }
        config_endpoint!("select", POST, handle_config_select);
        config_endpoint!("select_all", POST, handle_config_select_all);
        config_endpoint!("update", POST, handle_config_update);
        config_endpoint!("update_batch", POST, handle_config_update_batch);
        config_endpoint!("delete", DELETE, handle_config_delete);

        let d = Rc::downgrade(self);
        // registered before history's handler, so an earlier job is still open here
        srv.on_async::<crate::events::JobStateChanged, _, _>(move |args| {
            let d = d.upgrade();
            async move {
                let over = match args.event {
                    JobEvent::Started => server().get::<History>().is_some_and(|h| h.has_job()),
                    JobEvent::Complete | JobEvent::Cancelled | JobEvent::Standby => true,
                    // a print that failed can go on from its record
                    _ => false,
                };
                if let (Some(d), true) = (d, over) {
                    d.forget_print_record().await;
                }
            }
        });
        let d = Rc::downgrade(self);
        srv.on_async::<crate::events::KlippyReady, _, _>(move |_| {
            let d = d.upgrade();
            async move {
                if let Some(d) = d {
                    d.send_lights_to_klipper().await;
                }
            }
        });
        let d = Rc::downgrade(self);
        srv.on_async::<crate::events::KlippyStarted, _, _>(move |args| {
            let d = d.clone();
            async move {
                if args.0 == KlippyState::READY {
                    Self::follow_driver_version(d).await;
                }
            }
        });
        Ok(())
    }

    /// The stored settings, once the server starts
    pub(super) async fn load_config_items(&self) -> Result<(), ServerError> {
        let names: Vec<String> = self.settings.borrow().keys().cloned().collect();
        let stored = self
            .run(move |p| {
                let read = |n: String| Ok(p.config_get(n.split('.').next().unwrap_or(""), n.split_once('.').map_or("", |s| s.1))?.map(|v| (n, v)));
                names.into_iter().map(read).collect::<Result<Vec<_>, ServerError>>()
            })
            .await?;
        self.settings.borrow_mut().extend(stored.into_iter().flatten().map(|(n, v)| (n, decoded(v))));
        // also one that has no row yet, for whatever else reads the table
        for (name, value) in PINNED {
            let (section, key) = name.split_once('.').unwrap_or_default();
            let row = self.run(move |p| p.config_get(section, key)).await?;
            if row != Some(json!(value)) {
                self.pin(name, value).await;
            }
        }
        Ok(())
    }

    async fn pin(&self, name: &'static str, value: &'static str) {
        let (section, key) = name.split_once('.').unwrap_or_default();
        self.settings.borrow_mut().insert(name.into(), json!(value));
        match self.run(move |p| p.config_set(vec![(section.into(), key.into(), json!(value))])).await {
            Ok(()) => log::info!("{} kept at {}", name, value),
            Err(e) => log::error!("Keeping {} at {} failed: {}", name, value, e),
        }
    }

    /// Puts back what a write changed of the settings that stay
    async fn pin_changed(&self) {
        for (name, value) in PINNED {
            if self.settings.borrow().get(name) != Some(&json!(value)) {
                self.pin(name, value).await;
            }
        }
    }

    /// Deletes the record of a print, which a resume after a power cut goes by
    pub async fn forget_print_record(&self) {
        if let Err(e) = self.run(|p| p.config_delete(PRINT_STATE, None)).await {
            log::error!("Unable to delete the last print's power-loss record: {}", e);
        }
    }

    /// printer.print.power_off_print: goes on with the print of the record.
    /// Only an operator asks for it
    pub async fn resume_after_power_loss(&self) -> ApiResult {
        let record = self.run(|p| p.config_section(PRINT_STATE)).await?;
        if !record.get("file_position").is_some_and(|v| !v.is_null()) {
            return Err(ServerError::bad("There is no print to resume after a power loss"));
        }
        let script = resume_command(record);
        log::info!("Requesting the resume after a power loss, {} bytes", script.len());
        server().klippy_apis().run_gcode(&script).await
    }

    fn setting(&self, name: &str) -> String {
        self.settings.borrow().get(name).map(py_str).unwrap_or_else(|| "None".into())
    }

    async fn send_lights_to_klipper(&self) {
        let (light, screen) = (self.setting("general.chamber_light"), self.setting("general.screen_state"));
        let script = format!("SMART_STATUS MODE={} SCREEN={}\nNEOPIXEL_ENABLE ENABLE={}", light, screen, self.setting("general.indicator_light"));
        if let Err(e) = server().klippy_apis().run_gcode(&script).await {
            log::error!("Failed to send the light settings to Klipper: {}", e);
        }
    }

    /// Follows the closed-loop drivers' version into update.close_loop_hd_version
    async fn follow_driver_version(db: std::rc::Weak<Self>) {
        let objects: Map<String, Value> = ["closed_loop x", "closed_loop y"].iter().map(|o| (o.to_string(), Value::Null)).collect();
        let follow = move |data: &Map<String, Value>| {
            let version = data.values().filter_map(|o| o.get("stepper_hd_version")).find(|v| !matches!(py_str(v).as_str(), "" | "None" | "0"));
            let (db, version) = (db.upgrade()?, version?.clone());
            const NAME: &str = "update.close_loop_hd_version";
            let old = db.settings.borrow_mut().insert(NAME.into(), version.clone());
            (old.as_ref() != Some(&version)).then(|| {
                log::info!("Updating hardware version: {} -> {}", old.as_ref().map(py_str).unwrap_or_default(), py_str(&version));
                db.run(move |p| p.config_set(vec![("update".into(), "close_loop_hd_version".into(), version)]))
            })
        };
        let first = follow.clone();
        // the write is asked for here, and nothing waits for it
        let cb: SubCallback = Rc::new(move |data, _| {
            let changed: Map<_, _> = data.iter().filter(|(k, _)| k.starts_with("closed_loop ")).map(|(k, v)| (k.clone(), v.clone())).collect();
            drop(follow(&changed));
            None
        });
        match server().klippy_apis().subscribe_objects(&objects, Some(cb)).await {
            Ok(status) => {
                let status: Map<_, _> = status.into_iter().filter(|(k, _)| k.starts_with("closed_loop ")).collect();
                drop(first(&status));
            }
            Err(_) => log::error!("Error subscribing to closed_loop"),
        }
    }

    async fn handle_config_select(self: Rc<Self>, req: WebRequest) -> ApiResult {
        let res = async {
            let (section, key) = (req.get_str("section")?, req.get_str("key")?);
            let name = format!("{}.{}", section, key);
            let row = self.run(move |p| p.config_get(&section, &key)).await?;
            Ok(match row.or_else(|| req.get_opt("default").filter(|d| !d.is_null())) {
                Some(value) => json!({"status": "success", "result": {name: value}}),
                None => json!({"status": "error", "message": format!("Config item '{}' not found", name)}),
            })
        };
        answer("select config item", res.await)
    }

    async fn handle_config_select_all(self: Rc<Self>, _req: WebRequest) -> ApiResult {
        Ok(json!(*self.settings.borrow()))
    }

    async fn handle_config_update(self: Rc<Self>, req: WebRequest) -> ApiResult {
        let (section, key) = (req.get_str_or("section", ""), req.get_str_or("key", ""));
        if let Some(value) = pinned_value(&format!("{}.{}", section.trim(), key.trim())) {
            let name = format!("{}.{}", section.trim(), key.trim());
            return Ok(json!({"status": "success", "result": {name: value}}));
        }
        let res = async {
            let (section, key, value) = (req.get_str("section")?, req.get_str("key")?, req.get("value")?);
            let name = format!("{}.{}", section, key);
            // the screen's state is only for now
            if name != "general.screen_state" {
                let row = vec![(section, key, value.clone())];
                self.run(move |p| p.config_set(row)).await?;
            }
            if let Some(v) = self.settings.borrow_mut().get_mut(&name) {
                *v = value.clone();
            }
            if name == "general.chamber_light" || name == "general.screen_state" {
                let (light, screen) = (self.setting("general.chamber_light"), self.setting("general.screen_state"));
                server().klippy_apis().run_gcode(&format!("SMART_STATUS MODE={} SCREEN={}", light, screen)).await?;
            }
            Ok(json!({"status": "success", "result": {name: value}}))
        };
        answer("update config item", res.await)
    }

    async fn handle_config_update_batch(self: Rc<Self>, req: WebRequest) -> ApiResult {
        let res = async {
            let items = match req.get_opt("items") {
                None => vec![],
                Some(Value::Array(a)) => a,
                Some(Value::String(s)) if s.starts_with('[') => {
                    serde_json::from_str(&s).map_err(|_| ServerError::bad("Argument 'items' is not a valid JSON list string"))?
                }
                Some(_) => return Err(ServerError::bad("Argument 'items' expected List")),
            };
            let mut rows: Vec<Row> = Vec::new();
            for item in items.iter().filter_map(Value::as_object) {
                let text = |name: &str| match item.get(name) {
                    None => Ok(String::new()),
                    Some(Value::String(s)) => Ok(s.trim().to_string()),
                    Some(_) => Err(ServerError::bad(format!("An item's {} isn't a text", name))),
                };
                let (section, key) = (text("section")?, text("key")?);
                if section.is_empty() || key.is_empty() {
                    log::warn!("Skipping invalid config item: {}", Value::Object(item.clone()));
                    continue;
                }
                rows.push((section, key, item.get("value").cloned().unwrap_or(Value::Null)));
            }
            let result: Vec<Value> = rows.iter().map(|(s, k, v)| json!({format!("{}.{}", s, k): v})).collect();
            if !rows.is_empty() {
                let written = rows.clone();
                self.run(move |p| p.config_set(written)).await?;
                let mut settings = self.settings.borrow_mut();
                for (section, key, value) in rows {
                    if let Some(v) = settings.get_mut(&format!("{}.{}", section, key)) {
                        *v = value;
                    }
                }
            }
            Ok(json!({"status": "success", "count": result.len(), "result": result}))
        };
        let res = res.await;
        self.pin_changed().await;
        answer("update config item", res)
    }

    async fn handle_config_delete(self: Rc<Self>, req: WebRequest) -> ApiResult {
        let res = async {
            let (section, key) = (req.get_str("section")?, req.get_opt("key").filter(|k| !k.is_null()).map(|k| py_str(&k)));
            let name = key.as_ref().map(|k| format!("{}.{}", section, k)).unwrap_or_else(|| section.clone());
            let prefix = format!("{}.", section);
            let one = key.is_some();
            self.run(move |p| p.config_delete(&section, key.as_deref())).await?;
            for (n, v) in self.settings.borrow_mut().iter_mut() {
                if if one { *n == name } else { n.starts_with(&prefix) } {
                    *v = default_of(n).unwrap_or(Value::Null);
                }
            }
            Ok(json!({"status": "success", "message": format!("Config item '{}' deleted successfully", name)}))
        };
        let res = res.await;
        self.pin_changed().await;
        answer("delete config item", res)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_resume_names_the_print_as_recorded() {
        let outline: Vec<Value> = (0..32).map(|i| json!([i, i])).collect();
        let objects = json!([{"name": "A", "center": [1.5, 20], "polygon": outline}, {"name": "B", "polygon": [[1, 2]]}]);
        let record = json!({"file_position": "4096", "all_objects": objects.to_string(), "exclude_objects": "[\"A\"]", "gcode_position": "[1, 2.5, 3]", "homing_position": "none"});
        let script = resume_command(record.as_object().unwrap().clone());
        use base64::Engine;
        let state = base64::engine::general_purpose::STANDARD.decode(script.strip_prefix("SDCARD_POWER_OFF_CONTINUES_PINT_FILE STATE=").unwrap()).unwrap();
        let params = serde_json::from_slice::<Value>(&state).unwrap()["params"].clone();
        assert_eq!(params["file_position"], "4096");
        assert_eq!(params["all_objects"][0]["center"], "1.5,20");
        assert_eq!(params["all_objects"][0]["polygon"], "[[0,0],[5,5],[10,10],[15,15],[20,20],[25,25],[30,30],[31,31]]");
        assert_eq!(params["all_objects"][1]["polygon"], json!([[1, 2]]));
        assert_eq!(params["exclude_objects"], json!(["A"]));
        assert_eq!(params["gcode_position"], json!([1.0, 2.5, 3.0, 0.0]));
        assert_eq!(params["homing_position"], json!(vec![0.0; 4]));
        assert_eq!(params["base_position"], json!(vec![0.0; 4]));
    }
}
