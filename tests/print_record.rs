// QIDI's config table, and in it the record a print goes on from after a power cut
mod common;
use common::*;
use serde_json::{json, Value};
use std::time::Duration;

const CONFIG: &str = "/server/database/config";

struct Printer {
    srv: Server,
    klippy: Klippy,
}

impl Printer {
    fn start() -> Self {
        let folder = Folder::new();
        let klippy = Klippy::listen(&folder.0, |_, _| None);
        let srv = Server::start_in(folder, "[history]\n", &[]);
        srv.until("Klipper is ready", 20, |s| s.get("/server/info").result()["klippy_state"] == "ready");
        Printer { srv, klippy }
    }

    fn job(&self, state: &str, stats: Value) {
        let mut stats = stats;
        stats["state"] = json!(state);
        assert!(self.klippy.status(1.0, json!({"print_stats": stats})));
        std::thread::sleep(Duration::from_millis(400));
    }

    fn write_record(&self) {
        let items = json!([
            {"section": "print_state", "key": "file_position", "value": "9000"},
            {"section": "print_state", "key": "current_layer", "value": "5"},
            {"section": "print_state", "key": "gcode_position", "value": "[1,2,3,4]"},
        ]);
        let r = self.srv.post(&format!("{CONFIG}/update_batch"), &json!({"items": items})).result();
        assert_eq!((&r["status"], &r["count"]), (&json!("success"), &json!(3)));
    }

    fn layer(&self) -> Value {
        self.srv.post(&format!("{CONFIG}/select"), &json!({"section": "print_state", "key": "current_layer"})).result()
    }

    fn has_record(&self) -> bool {
        self.layer() == json!({"status": "success", "result": {"print_state.current_layer": "5"}})
    }

    fn scripts(&self) -> Vec<String> {
        self.klippy.scripts()
    }

    fn resumes(&self) -> usize {
        self.scripts().iter().filter(|s| s.contains("SDCARD_POWER_OFF_CONTINUES_PINT_FILE")).count()
    }
}

// The record stays while a print can still need it: as the print starts or goes on, and
// after an error. It goes once the print is over
#[test]
fn the_record_lasts_as_long_as_its_print() {
    let p = Printer::start();
    p.write_record();
    p.job("printing", json!({"filename": "a.gcode", "total_duration": 1.0}));
    assert!(p.has_record());
    p.job("paused", json!({"total_duration": 2.0}));
    p.job("printing", json!({"total_duration": 3.0}));
    assert!(p.has_record());
    p.job("error", json!({"message": "boom", "total_duration": 5.0}));
    assert!(p.has_record());
    assert!(!p.scripts().contains(&"SDCARD_RESET_FILE".to_string()));
    for end in ["complete", "cancelled", "standby"] {
        p.write_record();
        p.job("printing", json!({"filename": "b.gcode", "total_duration": 1.0}));
        p.job(end, json!({"total_duration": 2.0}));
        assert_eq!(p.layer()["status"], "error", "{end}");
    }
    assert_eq!(p.scripts().iter().filter(|s| *s == "SDCARD_RESET_FILE").count(), 2);
    assert_eq!(p.resumes(), 0, "a print went on without anybody asking");
}

#[test]
fn a_resume_needs_a_record() {
    let p = Printer::start();
    let r = p.srv.post("/printer/print/power_off_print", &json!({}));
    assert_eq!((r.status, p.resumes()), (400, 0));
    p.write_record();
    assert_eq!(p.srv.post("/printer/print/power_off_print", &json!({})).result(), json!("ok"));
    assert_eq!(p.resumes(), 1);
    assert!(p.has_record());
}

// Klipper deletes the record itself as a print starts, and other programs read it.
// Nothing here keeps the file locked between two writes
#[test]
fn others_can_write_the_record_between_two_writes() {
    let p = Printer::start();
    let path = p.srv.path("database/moonraker-sql.db");
    for i in 0..50 {
        p.write_record();
        let other = rusqlite::Connection::open(&path).unwrap();
        other.busy_timeout(Duration::ZERO).unwrap();
        assert_eq!(other.execute("DELETE FROM config WHERE section = 'print_state'", []).unwrap(), 3, "{i}");
        assert_eq!(p.layer()["status"], "error");
    }
    // and a write waits for another program's
    let other = rusqlite::Connection::open(&path).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    std::thread::scope(|s| {
        let write = s.spawn(|| p.write_record());
        std::thread::sleep(Duration::from_millis(400));
        other.execute_batch("COMMIT").unwrap();
        write.join().unwrap();
    });
    assert!(p.has_record());
}

#[test]
fn settings_are_kept_and_some_stay() {
    let p = Printer::start();
    let update = |section: &str, key: &str, value: Value| p.srv.post(&format!("{CONFIG}/update"), &json!({"section": section, "key": key, "value": value})).result();
    assert_eq!(update("general", "language", json!("de_DE")), json!({"status": "success", "result": {"general.language": "de_DE"}}));
    assert_eq!(update("general", "lan_mode", json!("0")), json!({"status": "success", "result": {"general.lan_mode": "1"}}));
    assert_eq!(update("general", "chamber_light", json!("0"))["status"], "success");
    assert_eq!(p.scripts().last().unwrap(), "SMART_STATUS MODE=0 SCREEN=1");
    let items = json!([{"section": "ai", "key": "bed_detection", "value": "1"}]);
    p.srv.post(&format!("{CONFIG}/update_batch"), &json!({"items": items})).result();
    let srv = Server::start_in(p.srv.stop(), "[history]\n", &[]);
    let all = srv.post(&format!("{CONFIG}/select_all"), &json!({})).result();
    for (name, value) in [("general.language", "de_DE"), ("general.lan_mode", "1"), ("general.chamber_light", "0"), ("ai.bed_detection", "0")] {
        assert_eq!(all[name], value, "{name}");
    }
    let r = srv.request("DELETE", &format!("{CONFIG}/delete?section=general"), &[], b"").result();
    assert_eq!(r["status"], "success");
    let all = srv.post(&format!("{CONFIG}/select_all"), &json!({})).result();
    assert_eq!((&all["general.language"], &all["general.lan_mode"]), (&json!("en_US"), &json!("1")));
}

#[test]
fn a_past_job_is_marked() {
    let p = Printer::start();
    p.job("printing", json!({"filename": "a.gcode", "total_duration": 1.0}));
    p.job("error", json!({"total_duration": 5.0}));
    let edit = |body: Value| p.srv.post("/server/history/update/one_job_id", &body);
    let job = || p.srv.get("/server/history/list").result()["jobs"][0].clone();
    let id = job()["job_id"].clone();
    assert_eq!(edit(json!({"job_id": id, "update_fields": "status", "update_value": "it's"})).result(), json!({"result": "success"}));
    assert_eq!(job()["status"], "it's");
    let r = edit(json!({"job_id": id, "update_fields": "status = 'x', filename", "update_value": "y"})).result();
    assert!(r["error"].as_str().unwrap().contains("not allowed"));
    assert_eq!(job()["filename"], "a.gcode");
}
