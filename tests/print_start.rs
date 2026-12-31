// A print's file goes to .cache, where Klipper opens it, and nothing is touched for a start that can't go on
mod common;
use common::*;
use serde_json::{json, Value};
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct Printer {
    srv: Server,
    klippy: Klippy,
    status: Arc<Mutex<Value>>,
}

impl Printer {
    fn start() -> Self {
        let folder = Folder::new();
        let status = Arc::new(Mutex::new(json!({
            "webhooks": {"state": "ready", "state_message": "Printer is ready"},
            "print_stats": {"state": "standby", "filename": ""},
            "virtual_sdcard": {"is_active": false},
        })));
        let now = status.clone();
        let klippy = Klippy::listen(&folder.0, move |method, params| {
            if method == "gcode/script" && params["script"].as_str().unwrap().starts_with("SDCARD_PRINT_FILE") {
                std::thread::sleep(Duration::from_millis(300));
                now.lock().unwrap()["print_stats"]["state"] = json!("printing");
            }
            method.starts_with("objects/").then(|| json!({"eventtime": 1.0, "status": now.lock().unwrap().clone()})).filter(|_| method != "objects/list")
        });
        let srv = Server::start_in(folder, "[history]\n", &[]);
        srv.until("Klipper is ready", 20, |s| s.get("/server/info").result()["klippy_state"] == "ready");
        std::fs::create_dir_all(srv.path("gcodes/sub")).unwrap();
        std::fs::write(srv.path("gcodes/sub/new.gcode"), "new").unwrap();
        let p = Printer { srv, klippy, status };
        p.earlier_print();
        p
    }

    /// The file and the record of a print that a power cut ended
    fn earlier_print(&self) {
        std::fs::create_dir_all(self.srv.path(".cache/folder")).unwrap();
        std::fs::write(self.srv.path(".cache/old.gcode"), "old").unwrap();
        std::fs::write(self.srv.path(".cache/folder/x"), "old").unwrap();
        let items = json!([{"section": "print_state", "key": "file_position", "value": "9"}]);
        self.srv.post("/server/database/config/update_batch", &json!({"items": items})).result();
    }

    fn set(&self, object: &str, field: &str, value: Value) {
        self.status.lock().unwrap()[object][field] = value;
    }

    fn cached(&self) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(self.srv.path(".cache")).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    fn has_record(&self) -> bool {
        let r = self.srv.post("/server/database/config/select", &json!({"section": "print_state", "key": "file_position"})).result();
        r["status"] == "success"
    }

    fn print(&self, body: Value) -> Response {
        self.srv.post("/printer/print/start", &body)
    }

    fn starts(&self) -> Vec<String> {
        self.klippy.scripts().into_iter().filter(|s| s.starts_with("SDCARD_PRINT_FILE")).collect()
    }
}

#[test]
fn a_start_replaces_the_earlier_print() {
    let p = Printer::start();
    p.print(json!({"filename": "sub/new.gcode", "plateindex": 2, "uid": "u"})).result();
    assert_eq!(p.starts(), ["SDCARD_PRINT_FILE FILENAME=\"sub/new.gcode\" PLATEINDEX=\"2\" UID=\"u\""]);
    assert_eq!(p.cached(), ["new.gcode"]);
    assert_eq!(std::fs::read(p.srv.path(".cache/new.gcode")).unwrap(), b"new");
    assert!(!p.has_record());
}

#[test]
fn a_start_that_cant_go_on_touches_nothing() {
    let p = Printer::start();
    let untouched = |body: Value, status: u16| {
        assert_eq!(p.print(body.clone()).status, status, "{body}");
        assert_eq!((p.cached(), p.has_record()), (vec!["folder".into(), "old.gcode".into()], true), "{body}");
        assert_eq!(p.starts(), Vec::<String>::new());
    };
    for state in ["printing", "paused", "extracting"] {
        p.set("print_stats", "state", json!(state));
        untouched(json!({"filename": "sub/new.gcode"}), 409);
    }
    p.set("print_stats", "state", json!("complete"));
    p.set("virtual_sdcard", "is_active", json!(true));
    untouched(json!({"filename": "sub/new.gcode"}), 409);
    p.set("virtual_sdcard", "is_active", json!(false));
    p.set("webhooks", "state", json!("shutdown"));
    untouched(json!({"filename": "sub/new.gcode"}), 400);
    p.set("webhooks", "state", json!("ready"));
    untouched(json!({"filename": "none.gcode"}), 404);
    untouched(json!({"filename": "sub"}), 404);
    untouched(json!({"filename": "../config/moonraker.conf"}), 400);
    untouched(json!({"filename": "sub/new.gcode", "fileurl": "http://example.com/a.gcode"}), 400);
}

// The second one is looked at once Klipper has the first, so it can't empty .cache under it
#[test]
fn one_start_at_a_time() {
    let p = Printer::start();
    std::fs::write(p.srv.path("gcodes/other.gcode"), "other").unwrap();
    let mut statuses = std::thread::scope(|s| {
        let first = s.spawn(|| p.print(json!({"filename": "sub/new.gcode"})).status);
        std::thread::sleep(Duration::from_millis(100));
        let second = s.spawn(|| p.print(json!({"filename": "other.gcode"})).status);
        [first.join().unwrap(), second.join().unwrap()]
    });
    statuses.sort();
    assert_eq!(statuses, [200, 409]);
    assert_eq!((p.starts().len(), p.cached()), (1, vec!["new.gcode".to_string()]));
}

// Another program holds the database, so the record can't be deleted: the print starts all the same
#[test]
fn a_record_that_stays_doesnt_stop_a_start() {
    let p = Printer::start();
    let other = rusqlite::Connection::open(p.srv.path("database/moonraker-sql.db")).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    p.print(json!({"filename": "sub/new.gcode"})).result();
    other.execute_batch("COMMIT").unwrap();
    assert_eq!(p.cached(), ["new.gcode"]);
    assert!(p.has_record() && p.srv.log().contains("Unable to delete the last print's power-loss record"));
}

#[test]
fn others_are_answered_while_a_large_file_is_copied() {
    let p = Printer::start();
    std::fs::File::create(p.srv.path("gcodes/large.gcode")).unwrap().set_len(1024 * 1024 * 1024).unwrap();
    let start = Instant::now();
    let slowest = p.srv.slowest_answer_during(|| {
        p.print(json!({"filename": "large.gcode"})).result();
    });
    // Klipper's answer takes 300 ms of it
    let copying = start.elapsed().saturating_sub(Duration::from_millis(300));
    assert!(slowest < copying / 2, "a request took {slowest:?} of the {copying:?} a copy took");
    assert_eq!(std::fs::metadata(p.srv.path(".cache/large.gcode")).unwrap().len(), 1024 * 1024 * 1024);
}

#[test]
fn a_3mf_prints_the_plate_it_was_sliced_from() {
    let p = Printer::start();
    let mut zip = zip::ZipWriter::new(std::fs::File::create(p.srv.path("gcodes/a.gcode.3mf")).unwrap());
    zip.start_file("Metadata/slice_info.config", zip::write::SimpleFileOptions::default()).unwrap();
    zip.write_all(b"<config><plate><metadata key=\"index\" value=\"3\"/></plate></config>").unwrap();
    zip.finish().unwrap();
    p.print(json!({"filename": "a.gcode.3mf"})).result();
    p.set("print_stats", "state", json!("standby"));
    p.print(json!({"filename": "a.gcode.3mf", "plateindex": "1"})).result();
    let plates: Vec<_> = p.starts().iter().map(|s| s.split("PLATEINDEX=").nth(1).unwrap().to_string()).collect();
    assert_eq!(plates, ["\"3\" UID=\"native\"", "\"1\" UID=\"native\""]);
}

// Slicers send the file and start it in one request, to either address
#[test]
fn an_upload_starts_its_print() {
    for path in ["/server/files/upload", "/api/files/local"] {
        let p = {
            let p = Printer::start();
            let srv = Server::start_in(p.srv.stop(), "[history]\n[octoprint_compat]\n", &[]);
            srv.until("Klipper is ready", 20, |s| s.get("/server/info").result()["klippy_state"] == "ready");
            Printer { srv, ..p }
        };
        let (ctype, body) = multipart("sent.gcode", b"G28\n", &[("print", "true"), ("plateindex", "4")]);
        let r = p.srv.request("POST", path, &[("Content-Type", &ctype)], &body);
        assert_eq!((r.status, r.json()["print_started"].clone()), (201, json!(true)), "{path}");
        assert_eq!(p.starts(), ["SDCARD_PRINT_FILE FILENAME=\"sent.gcode\" PLATEINDEX=\"4\" UID=\"native\""]);
        assert_eq!(p.cached(), ["sent.gcode"]);
    }
}
