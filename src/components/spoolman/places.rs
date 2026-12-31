// A spool's location in Spoolman, while it is in a slot of this printer
//
// The location it had before is kept in the database and put back when it
// leaves the slot, unless somebody moved it since.

use super::*;
use sha2::{Digest, Sha256};

pub(super) fn sha256(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

/// Whether a location names a slot, of this printer or another
fn is_slot(place: &str) -> bool {
    place.rsplit_once(" \u{b7} ").is_some_and(|(_, slot)| {
        let slot: Vec<char> = slot.chars().collect();
        matches!(slot[..], [box_number, 'A'..='D'] if box_number.is_ascii_digit()) || slot.iter().collect::<String>() == "External spool"
    })
}

impl SpoolManager {
    pub(super) fn update_places(self: &Rc<Self>) {
        let sm = self.clone();
        spawn(async move {
            if let Err(e) = sm.set_places().await {
                log::error!("Unable to set the locations of the slots' spools: {}", e.message);
            }
        });
    }

    async fn set_places(&self) -> Result<(), ServerError> {
        let _one_at_a_time = self.locating.lock().await;
        if !self.ws_connected.get() || self.is_closing.get() {
            return Ok(());
        }
        let state = self.slots(&["spools", "locations"]).await;
        // without it, Klipper isn't Valve Oil's or has not restarted since the update
        let Some(chosen) = state["locations"].as_bool() else { return Ok(()) };
        let db = server().database();
        let key = json!(format!("vo_locations_{}", sha256(&self.spoolman_url)));
        let kept = db.get_item(DB_NAMESPACE, Some(&key), Some(Value::Null)).await?;
        let mut kept = kept.as_object().cloned().unwrap_or_default();
        let mut places = std::collections::BTreeMap::new();
        if chosen {
            let name = db.get_item("fluidd", Some(&json!("uiSettings.general.instanceName")), Some(Value::Null)).await.unwrap_or_default();
            let name = name.as_str().map(str::trim).filter(|n| !n.is_empty()).map_or_else(crate::utils::hostname, String::from);
            let name: String = name.chars().take(45).collect(); // Spoolman takes 64 characters
            for (slot, spool) in state["spools"].as_object().into_iter().flatten() {
                let slot: usize = slot.strip_prefix("slot").and_then(|n| n.parse().ok()).ok_or_else(|| ServerError::exc("a slot without a number"))?;
                let slot = match slot {
                    16 => "External spool".to_string(),
                    _ => format!("{}{}", slot / 4 + 1, ["A", "B", "C", "D"][slot % 4]),
                };
                places.insert(crate::pyfmt::py_str(spool), format!("{} \u{b7} {}", name, slot));
            }
        }
        let spools: std::collections::BTreeSet<String> = places.keys().chain(kept.keys()).cloned().collect();
        for spool in spools {
            if self.set_place(&spool, places.get(&spool).map(String::as_str), &mut kept, &key).await.is_err() {
                log::warn!("Could not set the location of Spoolman spool {}", spool);
            }
        }
        Ok(())
    }

    /// Puts a spool where it is now, or without a place where it was before
    async fn set_place(&self, spool: &str, place: Option<&str>, kept: &mut Map<String, Value>, key: &Value) -> Result<(), ServerError> {
        let path = format!("spool/{}", spool);
        let response = self.ask("GET", &path, None).await;
        if response.status_code == 404 {
            return self.keep(spool, None, kept, key).await;
        }
        response.raise_for_status(None)?;
        let text = |v: &Value| v.as_str().filter(|t| !t.is_empty()).map(String::from);
        let here = text(&response.json()?["location"]);
        let (ours, mut before) = kept.get(spool).map_or((None, here.clone()), |entry| (text(&entry[0]), text(&entry[1])));
        let Some(place) = place else {
            if here == ours {
                self.ask("PATCH", &path, Some(json!({"location": before}))).await.raise_for_status(None)?;
            }
            return self.keep(spool, None, kept, key).await;
        };
        if here != ours && here != before && here.as_deref() != Some(place) {
            // moved by hand, or by another printer
            if ours.as_deref() == Some(place) {
                return Ok(());
            }
            before = here.clone();
        }
        // a slot the spool is no longer in
        let before = before.filter(|before| !is_slot(before));
        let entry = json!([place, before]);
        if kept.get(spool) != Some(&entry) {
            self.keep(spool, Some(entry), kept, key).await?;
        }
        if here.as_deref() != Some(place) {
            self.ask("PATCH", &path, Some(json!({"location": place}))).await.raise_for_status(None)?;
        }
        Ok(())
    }

    async fn keep(&self, spool: &str, entry: Option<Value>, kept: &mut Map<String, Value>, key: &Value) -> Result<(), ServerError> {
        match entry {
            Some(entry) => drop(kept.insert(spool.into(), entry)),
            None if kept.shift_remove(spool).is_none() => return Ok(()),
            None => {}
        }
        server().database().insert_item(DB_NAMESPACE, key, Value::Object(kept.clone())).await
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_slots_name() {
        assert!(super::is_slot("Printer \u{b7} 1A") && super::is_slot("a \u{b7} b \u{b7} External spool"));
        assert!(!super::is_slot("Shelf") && !super::is_slot("Printer \u{b7} 1E") && !super::is_slot("1A"));
    }
}
