// The smaller things QIDI's clients and the printer's own programs count on
mod common;
use common::*;
use serde_json::{json, Value};

fn objects(outlines: bool) -> Value {
    let mut a = json!({"name": "A", "center": [1, 2]});
    if outlines {
        a["polygon"] = json!([[0, 0], [1, 1], [0, 1]]);
    }
    json!({"objects": [a], "excluded_objects": [], "current_object": null})
}

#[test]
fn a_status_has_no_outlines_until_a_client_asks_for_them() {
    let folder = Folder::new();
    let klippy = Klippy::listen(&folder.0, |method, params| {
        (method.starts_with("objects/") && params["objects"].get("exclude_object").is_some()).then(|| json!({"eventtime": 1.0, "status": {"exclude_object": objects(true)}}))
    });
    let srv = Server::start_in(folder, "", &[]);
    srv.until("Klipper is ready", 20, |s| s.get("/server/info").result()["klippy_state"] == "ready");
    let mut ws = srv.websocket();
    let answer = call(&mut ws, "printer.objects.subscribe", json!({"objects": {"exclude_object": null}}));
    assert_eq!(answer["result"]["status"]["exclude_object"], objects(false));
    let mut update = objects(true);
    update["excluded_objects"] = json!(["A"]);
    assert!(klippy.status(2.0, json!({"exclude_object": update})));
    let note = loop {
        let note: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        if note["method"] == "notify_status_update" && note["params"][0].get("exclude_object").is_some() {
            break note["params"][0]["exclude_object"].clone();
        }
    };
    assert_eq!((&note["objects"], &note["excluded_objects"]), (&objects(false)["objects"], &json!(["A"])));
    let asked = srv.get("/printer/objects/query?exclude_object").result();
    assert_eq!(asked["status"]["exclude_object"], objects(true));
}

#[test]
fn qidis_slicer_finds_a_qidi_printer() {
    let srv = Server::start("");
    for target in ["/machine/system_info", "/machine/system_info?dev_name=Printer"] {
        assert_eq!(srv.get(target).result()["system_info"]["machine_name"], "QIDI");
    }
}

// vo-services and the screen ask without a login. The web page of another computer comes from the printer's nginx
#[test]
fn a_login_is_for_other_computers() {
    let srv = Server::start("[authorization]\nforce_logins: True\ntrusted_clients:\n    127.0.0.0/8\n    192.168.0.0/16\n");
    srv.post("/access/user", &json!({"username": "operator", "password": "password"})).result();
    let ask = |headers: &[(&str, &str)]| srv.request("GET", "/server/files/roots", headers, b"").status;
    assert_eq!(ask(&[]), 200);
    assert_eq!(ask(&[("X-Real-IP", "192.168.1.50")]), 401);
    assert_eq!(ask(&[("X-Forwarded-For", "192.168.1.50")]), 401);
}

// Klipper's errors have several lines, and none of them fits in a status line
#[test]
fn an_error_keeps_its_text() {
    let folder = Folder::new();
    let error = "Must home axis first: 0.0 < 1.0\n[extruder at 20 °C]";
    let _klippy = Klippy::listen(&folder.0, move |method, params| (method == "gcode/script" && params["script"] == "G1 X1").then(|| json!({"refused": error})));
    let srv = Server::start_in(folder, "", &[]);
    srv.until("Klipper is ready", 20, |s| s.get("/server/info").result()["klippy_state"] == "ready");
    let r = srv.post("/printer/gcode/script", &json!({"script": "G1 X1"}));
    assert_eq!((r.status, &r.json()["error"]["message"]), (400, &json!(error)));
    assert_eq!(srv.get("/server/info").status, 200);
}
