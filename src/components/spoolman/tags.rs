// The Spoolman spool of a tag in a QIDI Box slot (port of Valve Oil's
// additions to spoolman.py)
//
// Klipper reads the tag and asks with vo_spoolman_find_tag. It is answered
// with _VO_SPOOL_LIBRARY_TAG, where CHECK=1 says that somebody has to look.

use super::library::{is_lower_hex, is_uid, optional, slot_of};
use super::places::sha256;
use super::*;

type Failure = String;
/// A spool, 0 for none, and whether somebody has to look
type Found = (i64, bool);
const NONE: Found = (0, false);
const CHECK: Found = (0, true);

const FORMATS: [&str; 9] = ["qidi", "anycubic", "elegoo", "bambu", "creality", "tigertag", "opentag3d", "openspool", "snapmaker"];
/// Approximate densities in g/cm3, as for Spoolman's own tag imports
const DENSITIES: [(&str, f64); 11] = [
    ("PLA", 1.24),
    ("PETG", 1.27),
    ("ABS", 1.04),
    ("ASA", 1.07),
    ("TPU", 1.21),
    ("PA6", 1.14),
    ("PA12", 1.01),
    ("PC", 1.20),
    ("PCTG", 1.23),
    ("HIPS", 1.04),
    ("PVA", 1.23),
];

struct TagRead {
    slot: i64,
    tag: String,
    uid: String,
    /// the read's number. None from a Klipper that has not restarted since the update
    request: Option<String>,
    profile: Value,
    /// in grams, to register a spool with
    weight: Option<i64>,
    /// the spool to link the tag to
    link: Option<i64>,
    report: bool,
}

/// A field that has to be there
fn need<'a>(row: &'a Value, name: &str) -> Result<&'a Value, Failure> {
    row.get(name).ok_or_else(|| format!("no {}", name))
}

pub(super) fn id_of(row: &Value) -> Result<i64, Failure> {
    valid_id(need(row, "id")?)
}

fn valid_id(id: &Value) -> Result<i64, Failure> {
    id.as_i64().filter(|id| *id > 0).ok_or_else(|| "an invalid ID".into())
}

fn rows(answer: &Value) -> Result<&Vec<Value>, Failure> {
    answer.as_array().ok_or_else(|| "not a list".into())
}

fn has_tag(spool: &Value, uid: &str) -> Result<bool, Failure> {
    for tag in rows(need(spool, "tags")?)? {
        if need(tag, "uid")? == uid {
            return Ok(true);
        }
    }
    Ok(false)
}

fn in_use(spool: &Value) -> Result<bool, Failure> {
    Ok(need(spool, "archived")? == false)
}

/// Whether the spool's card_uids has the UID, as tools that write OpenSpool
/// tags record it without linking a tag of Spoolman's
fn lists_uid(spool: &Value, uid: &str) -> bool {
    let Some(text) = spool["extra"]["card_uids"].as_str() else { return false };
    // a JSON string of the list, as those tools write it
    let text = text.strip_prefix('"').and_then(|t| t.strip_suffix('"')).unwrap_or(text);
    text.replace([':', ' '], "").to_uppercase().split(',').any(|listed| listed == uid)
}

fn same_text(value: &Value, text: &str) -> bool {
    value.as_str().unwrap_or("").to_lowercase() == text.to_lowercase()
}

fn tag_read(args: Map<String, Value>) -> Result<TagRead, ()> {
    let text = |name: &str| args.get(name).and_then(Value::as_str).unwrap_or("").to_string();
    let read = TagRead {
        slot: slot_of(&args)?,
        tag: text("tag"),
        uid: text("uid"),
        request: optional(&args, "request", |v| v.as_str().filter(|r| is_lower_hex(r, 16)).map(String::from))?,
        profile: args.get("profile").cloned().unwrap_or(Value::Null),
        weight: optional(&args, "weight", |v| v.as_i64().filter(|w| (0..=100_000).contains(w)))?,
        link: optional(&args, "link", |v| v.as_i64().filter(|l| *l > 0))?,
        report: args.get("report") != Some(&json!(false)),
    };
    if is_lower_hex(&read.tag, 8) && is_uid(&read.uid) { Ok(read) } else { Err(()) }
}

impl SpoolManager {
    pub(super) fn find_tag(self: &Rc<Self>, args: Map<String, Value>) {
        let Ok(read) = tag_read(args) else { return };
        let sm = self.clone();
        spawn(async move {
            let (spool, check) = sm.spool_of(&read).await.unwrap_or_else(|e| {
                log::warn!("Could not register the QIDI Box tag in slot {}: {}", read.slot, e);
                (0, read.weight.is_some() || read.link.is_some())
            });
            let request = read.request.as_ref().map(|r| format!(" READ={}", r)).unwrap_or_default();
            let check = if check { " CHECK=1" } else { "" };
            sm.tell_klipper(&format!("_VO_SPOOL_LIBRARY_TAG SLOT={} TAG={} SPOOL={}{}{}", read.slot, read.tag, spool, request, check)).await;
        });
    }

    async fn spool_of(&self, read: &TagRead) -> Result<Found, Failure> {
        if !self.ws_connected.get() || self.is_closing.get() {
            return Ok(NONE);
        }
        if read.request.is_none() {
            return Ok((self.look_up(&read.uid).await?, false));
        }
        let _one_at_a_time = self.registering.lock().await;
        self.scan(read).await
    }

    /// The spool a tag is linked to, or that lists its UID
    async fn look_up(&self, uid: &str) -> Result<i64, Failure> {
        let list = |response: HttpResponse| -> Result<Vec<Value>, Failure> {
            if response.has_error() {
                return Ok(Vec::new());
            }
            Ok(response.json().map_err(|e| e.message)?.as_array().cloned().unwrap_or_default())
        };
        let is_archived = |spool: &Value| spool["archived"] == true;
        // servers before 0.27 ignore the filter and return every spool
        for spool in list(self.ask("GET", &format!("spool?tag={}", uid), None).await)? {
            let is_tagged = spool["tags"].as_array().is_some_and(|tags| tags.iter().any(|t| t["uid"] == uid));
            if is_tagged && !is_archived(&spool) {
                return id_of(&spool);
            }
        }
        let spools = list(self.ask("GET", "spool", None).await)?;
        spools.iter().find(|spool| !is_archived(spool) && lists_uid(spool, uid)).map_or(Ok(0), id_of)
    }

    /// Asks Spoolman. A change is only made for the slot's latest read
    async fn api(&self, read: &TagRead, path: &str, body: Option<Value>) -> Result<Option<Value>, Failure> {
        if body.is_some() && self.slots(&["tag_reads"]).await["tag_reads"][format!("slot{}", read.slot)].as_str() != read.request.as_deref() {
            return Err("superseded by another read".into());
        }
        if !self.ws_connected.get() || self.is_closing.get() {
            return Err("disconnected".into());
        }
        let response = self.ask(if body.is_some() { "POST" } else { "GET" }, path, body).await;
        match response.status_code {
            404 | 405 if path == "tag/scan" => Ok(None),
            200..=299 => match response.json().map_err(|e| e.message)? {
                Value::Null => Err("an empty answer".into()),
                answer => Ok(Some(answer)),
            },
            status => Err(format!("status {}", status)),
        }
    }

    async fn need_api(&self, read: &TagRead, path: &str, body: Option<Value>) -> Result<Value, Failure> {
        self.api(read, path, body).await?.ok_or_else(|| "no answer".into())
    }

    async fn scan(&self, read: &TagRead) -> Result<Found, Failure> {
        let uid = read.uid.as_str();
        let slot = read.slot;
        let instance = sha256(&server().app_arg_str("instance_uuid"));
        let reader = format!("vo-{}-{}", &instance[..12], if slot == 16 { "usb".into() } else { (slot / 2).to_string() });
        let name = match slot {
            16 => "External spool".to_string(),
            _ => format!("QIDI Box {} {}", slot / 4 + 1, if slot % 4 < 2 { "AB" } else { "CD" }),
        };
        let mut link_body = json!({"uid": uid});
        if let Some(format) = read.profile["format"].as_str().filter(|f| FORMATS.contains(f)) {
            link_body["format"] = json!(format);
        }
        if read.report {
            let mut body = link_body.clone();
            body["reader_id"] = json!(reader);
            body["name"] = json!(name);
            let Some(found) = self.api(read, "tag/scan", Some(body)).await? else {
                return Ok((self.look_up(uid).await?, false));
            };
            if need(&found, "uid")? != uid || *need(&found, "reader_id")? != reader {
                return Err("the answer of another read".into());
            }
            if !need(&found, "matched_spool_id")?.is_null() {
                let spool = need(&found, "spool")?;
                let is_it = id_of(spool)? == found["matched_spool_id"] && in_use(spool)? && has_tag(spool, uid)?;
                return Ok(if is_it { (id_of(spool)?, false) } else { CHECK });
            }
            let is_set = |name: &str| found.get(name).is_some_and(|v| !v.is_null() && *v != json!({}));
            if !need(&found, "matched_filament_id")?.is_null() || is_set("filament") || is_set("spool") {
                return Ok(CHECK);
            }
            // a list that fails ends the read, rather than in a second spool
            for spool in rows(&self.need_api(read, "spool", None).await?)? {
                if in_use(spool)? && lists_uid(spool, uid) {
                    return Ok((id_of(spool)?, false));
                }
            }
            if read.link.is_none() && read.weight.is_none() {
                return Ok(NONE);
            }
        } else if let Some(owner) = self.owner(read).await? {
            return Ok(owner);
        }

        // A spool and its tag are two transactions. A spool is never made twice
        // after a lost answer, and only a known one of this server is gone on with
        let db = server().database();
        let key = json!(format!("vo_pending_{}", sha256(&format!("{}\0{}", self.spoolman_url, uid))));
        let failed = |e: ServerError| e.message;
        let mut pending = db.get_item(DB_NAMESPACE, Some(&key), Some(Value::Null)).await.map_err(failed)?;
        let link = match read.link {
            Some(link) => link,
            None => {
                if pending == 0 {
                    return Ok(CHECK);
                }
                if pending.is_null() {
                    if !read.profile.as_object().is_some_and(|p| !p.is_empty()) {
                        return Ok(CHECK);
                    }
                    let Some((filament, grams)) = self.filament(read).await? else { return Ok(NONE) };
                    if !grams.as_f64().is_some_and(|g| g > 0.0 && g <= 100_000.0) {
                        return Ok(NONE);
                    }
                    // another reader may have registered it meanwhile
                    if let Some(owner) = self.owner(read).await? {
                        return Ok(owner);
                    }
                    db.insert_item(DB_NAMESPACE, &key, json!(0)).await.map_err(failed)?;
                    let made = self.need_api(read, "spool", Some(json!({"filament_id": filament, "initial_weight": grams}))).await?;
                    pending = json!(id_of(&made)?);
                    db.insert_item(DB_NAMESPACE, &key, pending.clone()).await.map_err(failed)?;
                }
                valid_id(&pending)?
            }
        };
        let path = format!("spool/{}", link);
        let spool = self.need_api(read, &path, None).await?;
        let is_new = pending == link;
        if id_of(&spool)? != link || !in_use(&spool)? || (is_new && !rows(need(&spool, "tags")?)?.is_empty()) {
            return Ok(CHECK);
        }
        self.need_api(read, &format!("{}/tag", path), Some(link_body)).await?;
        let spool = self.need_api(read, &path, None).await?;
        if id_of(&spool)? != link || !in_use(&spool)? || !has_tag(&spool, uid)? {
            return Ok(CHECK);
        }
        if !pending.is_null() {
            db.delete_item(DB_NAMESPACE, &key).await.map_err(failed)?;
        }
        Ok((link, false))
    }

    /// Who has the tag, asked without another event of the reader. None when nobody has
    async fn owner(&self, read: &TagRead) -> Result<Option<Found>, Failure> {
        let spools = self.need_api(read, &format!("spool?tag={}&allow_archived=true", read.uid), None).await?;
        match rows(&spools)?.as_slice() {
            [] => {}
            [spool] => {
                let is_it = in_use(spool)? && has_tag(spool, &read.uid)?;
                let spool = id_of(spool)?;
                return Ok(Some(if is_it && read.link.is_none_or(|link| link == spool) { (spool, false) } else { CHECK }));
            }
            _ => return Err("several spools with the tag".into()),
        }
        let filaments = self.need_api(read, &format!("filament?tag={}", read.uid), None).await?;
        Ok((!rows(&filaments)?.is_empty()).then_some(CHECK))
    }

    /// The filament a tag describes, made when Spoolman has none, and the
    /// grams of its spool. None without a weight to make one with
    async fn filament(&self, read: &TagRead) -> Result<Option<(i64, Value)>, Failure> {
        let text = |name: &str| -> Result<String, Failure> {
            let text = need(&read.profile, name)?.as_str().filter(|t| !t.trim().is_empty() && t.chars().count() <= 64 && !t.chars().any(char::is_control));
            text.map(String::from).ok_or_else(|| "an incomplete tag".into())
        };
        let (vendor, mut name, material) = (text("vendor")?, text("name")?, text("material")?);
        let colors: Option<Vec<String>> = rows(need(&read.profile, "colors")?)?.iter().map(|c| c.as_str().filter(|c| library::is_hex(c, 6..=6)).map(str::to_uppercase)).collect();
        let colors = colors.filter(|c| (1..=4).contains(&c.len())).ok_or("an incomplete tag")?;
        if name.to_lowercase().starts_with(&format!("{} ", vendor.to_lowercase())) {
            name = name.chars().skip(vendor.chars().count() + 1).collect();
        }
        let weight = read.weight.filter(|w| *w > 0);
        let color = if colors.len() == 1 { "color_hex" } else { "multi_color_hexes" };
        let vendors = self.need_api(read, "vendor", None).await?;
        let vendors: Vec<&Value> = rows(&vendors)?.iter().filter(|v| same_text(&v["name"], &vendor)).collect();
        let mut vendor_id = None;
        if let Some(row) = vendors.first() {
            if vendors.len() > 1 {
                return Err("several vendors of the name".into());
            }
            let id = id_of(row)?;
            vendor_id = Some(id);
            let filaments = self.need_api(read, &format!("filament?vendor.id={}", id), None).await?;
            let is_it = |f: &&Value| {
                f["vendor"]["id"] == id
                    && f["diameter"].as_f64() == Some(1.75)
                    && same_text(&f["name"], &name)
                    && same_text(&f["material"], &material)
                    && f[color].as_str().unwrap_or("").to_uppercase() == colors.join(",")
            };
            match rows(&filaments)?.iter().filter(is_it).collect::<Vec<_>>()[..] {
                [] => {}
                [row] => return Ok(Some((id_of(row)?, weight.map_or_else(|| row["weight"].clone(), |w| json!(w))))),
                _ => return Err("several filaments like it".into()),
            }
        }
        let Some(weight) = weight else { return Ok(None) };
        let density = DENSITIES.iter().find(|(m, _)| *m == material.to_uppercase()).map_or(1.24, |(_, d)| *d);
        let mut filament = json!({"name": name, "material": material, color: colors.join(","), "diameter": 1.75, "density": density});
        if colors.len() > 1 {
            filament["multi_color_direction"] = json!("coaxial");
        }
        let vendor_id = match vendor_id {
            Some(id) => id,
            None => id_of(&self.need_api(read, "vendor", Some(json!({"name": vendor}))).await?)?,
        };
        filament["vendor_id"] = json!(vendor_id);
        Ok(Some((id_of(&self.need_api(read, "filament", Some(filament)).await?)?, json!(weight))))
    }
}
