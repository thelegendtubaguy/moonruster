// The metadata of a sliced .3mf (from QIDI's changes to metadata.py, and
// Valve Oil's to those, moonraker_used_extruders.py)
//
// The archive holds a plate_N.gcode for each plate it was sliced with, what
// the slicer says of each in slice_info.config, and the slicer's settings. Its
// plates' pictures are vo-qidi-agent's to write, and are only named here.

use super::*;
use crate::pycompat::posixpath::{basename, dirname, join, normpath, splitext};

/// Changes with what is read from a .3mf, so what an earlier version, or
/// QIDI's Moonraker, stored of one is read again
pub const READER: &str = "moonruster 1";
/// The most of one of the archive's settings files that is read
const MAX_SETTINGS: u64 = 64 * 1024 * 1024;

type Archive = zip::ZipArchive<std::io::BufReader<std::fs::File>>;

/// Where vo-qidi-agent puts the picture of a plate, from the gcodes folder
pub fn picture(filename: &str, plate: i64) -> String {
    let stem = splitext(basename(filename)).0;
    normpath(&join(".thumbs", &[dirname(filename), stem, &format!("plate_{}.png", plate)]))
}

/// Names the pictures after the file's new name, as vo-qidi-agent does with the pictures
pub fn rename_pictures(metadata: &mut Value, filename: &str) {
    for thumb in metadata["thumbnails"].as_array_mut().into_iter().flatten() {
        let plate = thumb["relative_path"].as_str().and_then(|p| basename(p).strip_prefix("plate_")?.strip_suffix(".png")?.parse().ok());
        thumb["relative_path"] = json!(picture(filename, plate.unwrap_or(1)));
    }
}

fn text(archive: &mut Archive, name: &str) -> Option<String> {
    let mut data = Vec::new();
    archive.by_name(name).ok()?.take(MAX_SETTINGS).read_to_end(&mut data).ok()?;
    Some(String::from_utf8_lossy(&data).into_owned())
}

/// Digits, with a point in them or not. Nothing else is a number in slice_info.config
fn number(text: Option<&str>) -> Option<f64> {
    let text = text?.trim();
    text.bytes().all(|b| b.is_ascii_digit() || b == b'.').then(|| text.parse().ok()).flatten()
}

/// What slice_info.config says of a plate
fn plate_metadata(plate: roxmltree::Node, position: usize) -> Map<String, Value> {
    let said = |key: &str| plate.children().find(|n| n.has_tag_name("metadata") && n.attribute("key") == Some(key))?.attribute("value");
    let filaments: Vec<_> = plate.children().filter(|n| n.has_tag_name("filament")).collect();
    let tool = |f: &roxmltree::Node| f.attribute("id").and_then(|id| id.parse::<usize>().ok()).filter(|id| (1..100).contains(id)).map(|id| id - 1);
    let mut tools: Vec<usize> = filaments.iter().filter_map(tool).collect();
    tools.sort_unstable();
    tools.dedup();
    // the grams of each tool, 0 for one the plate doesn't use, and none at all when one isn't known
    let mut weights = vec![0.0; tools.last().map_or(0, |t| t + 1)];
    let known = filaments.iter().filter_map(|f| Some((tool(f)?, number(f.attribute("used_g"))))).all(|(tool, grams)| {
        weights[tool] = grams.unwrap_or(0.0);
        grams.is_some()
    });
    let metres: f64 = filaments.iter().filter_map(|f| number(f.attribute("used_m"))).fold(0.0, |sum, m| sum + m);
    let mut plate = Map::new();
    plate.insert("index".into(), json!(said("index").and_then(|i| i.parse::<i64>().ok()).filter(|i| (1..10000).contains(i)).unwrap_or(position as i64)));
    plate.insert("estimated_time".into(), json!(number(said("prediction"))));
    plate.insert("filament_total".into(), json!(metres * 1000.0));
    plate.insert("filament_weight_total".into(), json!(number(said("weight"))));
    plate.insert("used_extruders".into(), json!(tools));
    plate.insert("filament_weights".into(), json!(Some(weights).filter(|w| known && w.iter().any(|g| *g > 0.0))));
    if let Some(nozzle) = number(said("nozzle_diameters").and_then(|n| n.split(',').next())) {
        plate.insert("nozzle_diameter".into(), json!(nozzle));
    }
    plate
}

/// A setting of each filament. One filament's can be without its list
fn per_filament(settings: &Value, name: &str) -> Option<Vec<Value>> {
    match settings.get(name)? {
        Value::Array(list) => Some(list.clone()),
        Value::Null => None,
        one => Some(vec![one.clone()]),
    }
}

/// Such a setting as text, as a G-code file has it
fn joined(settings: &Value, name: &str) -> Option<Value> {
    Some(json!(per_filament(settings, name)?.iter().map(crate::pycompat::pyfmt::py_str).collect::<Vec<_>>().join(";")))
}

pub(super) fn extract(path: &Path, filename: &str) -> Result<Map<String, Value>, String> {
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    let mut archive = zip::ZipArchive::new(std::io::BufReader::new(file)).map_err(|e| e.to_string())?;
    let mut m = Map::new();
    let slice_info = text(&mut archive, "Metadata/slice_info.config").unwrap_or_default();
    let mut index = 1;
    if let Ok(doc) = roxmltree::Document::parse(&slice_info) {
        let found: Vec<_> = doc.root_element().children().filter(|n| n.has_tag_name("plate")).collect();
        let mut plates: Vec<_> = found.into_iter().enumerate().map(|(i, plate)| plate_metadata(plate, i + 1)).collect();
        if let Some(first) = plates.first() {
            index = first["index"].as_i64().unwrap_or(1);
            m.extend(first.iter().filter(|(k, v)| *k != "index" && !v.is_null()).map(|(k, v)| (k.clone(), v.clone())));
        }
        if let Some(time) = m.get_mut("estimated_time") {
            *time = json!(time.as_f64().unwrap_or(0.0) as i64);
        }
        if plates.len() > 1 {
            plates.iter_mut().for_each(|p| drop(p.shift_remove("nozzle_diameter")));
            m.insert("vo_plates".into(), json!(plates));
        }
    }
    let settings = text(&mut archive, "Metadata/project_settings.config");
    if let Some(settings) = settings.and_then(|s| serde_json::from_str::<Value>(&s).ok()) {
        for (name, setting) in [("layer_height", "layer_height"), ("nozzle_temperature_initial_layer", "first_layer_extr_temp")] {
            m.insert(name.into(), settings.get(setting).cloned().unwrap_or(Value::Null));
        }
        m.insert("preset_colours".into(), json!(per_filament(&settings, "filament_colour")));
        m.extend([("filament_type", "filament_type"), ("filament_name", "filament_settings_id")].into_iter().filter_map(|(name, setting)| Some((name.into(), joined(&settings, setting)?))));
    }
    // the plate's own file can hold another plate's filaments, so it counts only without the slicer's word
    if m.get("used_extruders").and_then(Value::as_array).is_none_or(|tools| tools.is_empty()) {
        let plate = text(&mut archive, &format!("Metadata/plate_{}.json", index)).and_then(|p| serde_json::from_str::<Value>(&p).ok());
        if let Some(plate) = plate {
            m.insert("used_extruders".into(), plate.get("filament_ids").cloned().unwrap_or(Value::Null));
        }
    }
    if let Ok(gcode) = archive.by_name(&format!("Metadata/plate_{}.gcode", index)) {
        let slicer = Slicer::from_stream(gcode, path).map_err(|e| e.to_string())?;
        m.insert("slicer".into(), json!(slicer.slicer_name));
        m.insert("slicer_version".into(), json!(slicer.slicer_version));
        m.extend(slicer.parse_gcode_end_byte().map(|b| ("gcode_end_byte".into(), b)));
        m.extend(slicer.parse_gcode_start_byte().map(|b| ("gcode_start_byte".into(), b)));
    }
    m.insert("thumbnails".into(), json!([{"width": 512, "height": 512, "size": 0, "relative_path": picture(filename, index)}]));
    m.insert("vo_3mf_extractor".into(), json!(READER));
    m.extend(file_stamp(&meta));
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pictures_go_by_the_files_name() {
        assert_eq!(picture("part.gcode.3mf", 2), ".thumbs/part.gcode/plate_2.png");
        let mut md = json!({"thumbnails": [{"relative_path": picture("USB/a/part.3mf", 3)}]});
        assert_eq!(md["thumbnails"][0]["relative_path"], ".thumbs/USB/a/part/plate_3.png");
        rename_pictures(&mut md, "new.3mf");
        assert_eq!(md["thumbnails"][0]["relative_path"], ".thumbs/new/plate_3.png");
    }
}
