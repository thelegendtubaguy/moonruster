// Starting a print (from QIDI's changes to moonraker/components/klippy_apis.py,
// and Valve Oil's to those, moonraker_klippy_apis.py)
//
// QIDI's virtual_sdcard opens each print from printer_data/.cache by its bare
// name. So a start empties that folder, copies the file there, and names a
// 3MF's plate. The folder holds the file of a print that runs, and of one a
// power cut ended, so nothing is touched before the start is sure to go on.

use super::klippy_apis::KlippyApi;
use crate::common::{ApiResult, ServerError, UserInfo, WebRequest};
use crate::components::file_manager::{abspath, disk_usage, is_inside, path_join, FileManager};
use crate::pycompat::posixpath::basename;
use crate::server::server;
use serde_json::{json, Map, Value};
use std::io::Read;
use std::path::{Path, PathBuf};

const CACHE: &str = ".cache";
/// The most of a 3MF's slice_info.config that is read
const MAX_SLICE_INFO: u64 = 16 * 1024 * 1024;
const NO_SPACE: &str = "Insufficient disk space, unable to read the file.";

/// What a client may say about a print besides its file
#[derive(Clone)]
pub struct StartOptions {
    /// the plate of a 3MF, by default the one it was sliced from
    pub plateindex: Option<String>,
    pub uid: String,
    /// false for a file that is in .cache already
    pub need_extract: bool,
    pub wait_klippy_started: bool,
}

impl Default for StartOptions {
    fn default() -> Self {
        StartOptions { plateindex: None, uid: "native".into(), need_extract: true, wait_klippy_started: false }
    }
}

impl StartOptions {
    pub fn from_request(req: &WebRequest) -> Result<Self, ServerError> {
        Ok(StartOptions {
            plateindex: req.get_str_opt("plateindex"),
            uid: req.get_str_or("uid", "native"),
            need_extract: req.get_boolean_or("need_extract", true)?,
            wait_klippy_started: false,
        })
    }
}

fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The plate a 3MF was sliced from, "1" when it doesn't say. Reads the archive
fn sliced_plate(path: &Path) -> String {
    let plate = || -> Option<i64> {
        let mut archive = zip::ZipArchive::new(std::io::BufReader::new(std::fs::File::open(path).ok()?)).ok()?;
        let mut text = String::new();
        archive.by_name("Metadata/slice_info.config").ok()?.take(MAX_SLICE_INFO).read_to_string(&mut text).ok()?;
        let doc = roxmltree::Document::parse(&text).ok()?;
        let index = doc.descendants().find(|n| n.has_tag_name("metadata") && n.attribute("key") == Some("index"))?;
        index.attribute("value").unwrap_or("1").trim().parse().ok().filter(|i| *i > 0)
    };
    plate().unwrap_or_else(|| {
        log::warn!("Unable to read the sliced plate of {}", path.display());
        1
    })
    .to_string()
}

/// The bytes a file may still take, with what a folder already holds
fn room_with(folder: &Path) -> u64 {
    fn held(folder: &Path) -> u64 {
        let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
        entries.filter_map(|e| Some(if e.file_type().ok()?.is_dir() { held(&e.path()) } else { e.metadata().ok()?.len() })).sum()
    }
    disk_usage(&folder.to_string_lossy())["free"].as_u64().unwrap_or(0).saturating_add(held(folder))
}

/// Empties a folder and copies a file into it. Nothing is left of a copy that fails
fn fill(cache: &Path, source: &Path, name: &str) -> std::io::Result<()> {
    for entry in std::fs::read_dir(cache)? {
        let entry = entry?;
        match entry.file_type()?.is_dir() {
            true => std::fs::remove_dir_all(entry.path())?,
            false => std::fs::remove_file(entry.path())?,
        }
    }
    let target = cache.join(name);
    std::fs::copy(source, &target).map(|_| ()).inspect_err(|_| {
        let _ = std::fs::remove_file(&target);
    })
}

async fn on_a_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, ServerError> {
    tokio::task::spawn_blocking(f).await.map_err(|e| ServerError::exc(e.to_string()))
}

impl KlippyApi {
    pub(super) async fn handle_start(&self, req: WebRequest) -> ApiResult {
        // QIDI's cloud has the printer fetch the file. Printing one of that name instead would be the wrong one
        if req.get_str_opt("fileurl").is_some_and(|u| !u.is_empty()) {
            return Err(ServerError::bad("A print can't be started from a URL"));
        }
        let options = StartOptions::from_request(&req)?;
        self.start_print(&req.get_str("filename")?, options, req.get_current_user().cloned()).await
    }

    /// Refuses a start while a print runs or is paused, or that Klipper can't take
    async fn check_can_start(&self) -> Result<(), ServerError> {
        let objects = json!({"print_stats": ["state"], "virtual_sdcard": ["is_active"], "webhooks": ["state", "state_message"]});
        let status = self.query_objects(objects.as_object().unwrap_or(&Map::new())).await?;
        let field = |object: &str, name: &str| status.get(object).and_then(|o| o.get(name)).cloned().unwrap_or(Value::Null);
        let printing = matches!(field("print_stats", "state").as_str(), Some("printing" | "paused" | "extracting"));
        if printing || field("virtual_sdcard", "is_active") == json!(true) {
            return Err(ServerError::new("SDCARD_PRINT_FILE can't run while a print is running or paused. Cancel the print first.", 409));
        }
        match field("webhooks", "state").as_str() {
            Some(state) if state != "ready" => {
                let message = field("webhooks", "state_message");
                Err(ServerError::bad(message.as_str().filter(|m| !m.is_empty()).unwrap_or("Klipper is not ready")))
            }
            _ => Ok(()),
        }
    }

    /// Starts a print of a file in gcodes. One start at a time, from the look
    /// at the printer's state to Klipper's answer
    pub async fn start_print(&self, filename: &str, options: StartOptions, user: Option<UserInfo>) -> ApiResult {
        let fm = server().get::<FileManager>().ok_or_else(|| ServerError::exc("No file manager"))?;
        let gcodes = fm.get_directory("gcodes");
        // a file by its whole path is one of gcodes too
        let filename = filename.strip_prefix(gcodes.as_str()).filter(|rest| rest.starts_with('/')).unwrap_or(filename);
        let filename = filename.strip_prefix('/').unwrap_or(filename);
        let _one_at_a_time = self.start_lock.lock().await;
        if options.wait_klippy_started {
            server().klippy().wait_started(20.0).await;
        }
        self.check_can_start().await?;
        let source = abspath(&path_join(&gcodes, filename));
        let in_cache = filename.split_once('/').is_some_and(|(first, _)| first == CACHE);
        if !in_cache && !is_inside(&source, &gcodes) {
            return Err(ServerError::bad(format!("File '{}' is outside of the gcodes folder", filename)));
        }
        let plate = match options.plateindex {
            Some(plate) => plate,
            None if filename.to_lowercase().ends_with(".3mf") => {
                let path = PathBuf::from(&source);
                on_a_thread(move || sliced_plate(&path)).await?
            }
            None => "1".into(),
        };
        if options.need_extract && !in_cache {
            self.fill_cache(PathBuf::from(source), filename, PathBuf::from(server().data_path()).join(CACHE)).await?;
        }
        let script = format!("SDCARD_PRINT_FILE FILENAME={} PLATEINDEX={} UID={}", quoted(filename), quoted(&plate), quoted(&options.uid));
        log::info!("Requesting Job Start, filename = {}", filename);
        let ret = self.run_gcode(&script).await?;
        server().emit::<crate::events::JobStartComplete>(user);
        Ok(ret)
    }

    /// Puts the file where Klipper prints it from, off the server's thread
    async fn fill_cache(&self, source: PathBuf, filename: &str, cache: PathBuf) -> Result<(), ServerError> {
        let (from, folder) = (source.clone(), cache.clone());
        let fits = on_a_thread(move || {
            let size = std::fs::metadata(&from).ok().filter(|m| m.is_file()).map(|m| m.len());
            let _ = std::fs::create_dir_all(&folder);
            size.map(|size| size < room_with(&folder))
        });
        match fits.await? {
            None => return Err(ServerError::new(format!("File '{}' does not exist", filename), 404)),
            Some(false) => {
                server().emit::<crate::events::GcodeResponse>(json!(format!("!! {}", NO_SPACE)));
                return Err(ServerError::new(NO_SPACE, 500));
            }
            Some(true) => {}
        }
        // the record of the last print names its file in .cache, and would print the new one from its own place in it
        server().database().forget_print_record().await;
        let name = basename(filename).to_string();
        let filled = on_a_thread(move || fill(&cache, &source, &name)).await?;
        filled.map_err(|e| ServerError::new(format!("Unable to copy '{}' for printing: {}", filename, e), 500))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn the_plate_a_3mf_was_sliced_from() {
        let path = std::env::temp_dir().join(format!("plate-{}.3mf", uuid::Uuid::new_v4()));
        for (config, plate) in [
            (Some("<config><header/><plate><metadata key=\"index\" value=\"3\"/></plate><plate><metadata key=\"index\" value=\"4\"/></plate></config>"), "3"),
            (Some("<config><plate><metadata key=\"index\" value=\"0\"/></plate></config>"), "1"),
            (Some("<config><plate><metadata key=\"other\" value=\"2\"/></plate></config>"), "1"),
            (Some("not xml"), "1"),
            (None, "1"),
        ] {
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
            zip.start_file(if config.is_some() { "Metadata/slice_info.config" } else { "x" }, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(config.unwrap_or("").as_bytes()).unwrap();
            zip.finish().unwrap();
            assert_eq!(sliced_plate(&path), plate, "{config:?}");
        }
        std::fs::write(&path, "no archive").unwrap();
        assert_eq!(sliced_plate(&path), "1");
        std::fs::remove_file(&path).unwrap();
        assert_eq!(sliced_plate(&path), "1");
    }
}
