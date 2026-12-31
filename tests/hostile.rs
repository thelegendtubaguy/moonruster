// Nothing a client, a file or Klipper sends may end the server or a part of it.
// A panic is contained where it happens and logged, and none is wanted
mod common;
use common::*;
use serde_json::{json, Value};

// (path, methods). Never /machine/reboot and /machine/shutdown
const ENDPOINTS: &[(&str, &[&str])] = &[
    ("/access/api_key", &["GET"]),
    ("/access/info", &["GET"]),
    ("/access/login", &["POST"]),
    ("/access/logout", &["POST"]),
    ("/access/oneshot_token", &["GET"]),
    ("/access/refresh_jwt", &["POST"]),
    ("/access/user", &["GET", "POST", "DELETE"]),
    ("/access/user/password", &["POST"]),
    ("/api/files/local", &["POST"]),
    ("/api/job", &["GET"]),
    ("/api/printer/command", &["POST"]),
    ("/api/version", &["GET"]),
    ("/machine/peripherals/canbus", &["GET"]),
    ("/machine/peripherals/usb", &["GET"]),
    ("/machine/proc_stats", &["GET"]),
    ("/machine/services/restart", &["POST"]),
    ("/machine/sudo/info", &["GET"]),
    ("/machine/system_info", &["GET"]),
    ("/printer/gcode/script", &["POST"]),
    ("/printer/objects/query", &["GET", "POST"]),
    ("/printer/objects/subscribe", &["POST"]),
    ("/printer/print/start", &["POST"]),
    ("/server/announcements/dismiss", &["POST"]),
    ("/server/announcements/feed", &["DELETE"]),
    ("/server/announcements/list", &["GET"]),
    ("/server/connection/identify", &["POST"]),
    ("/server/database/backup", &["POST", "DELETE"]),
    ("/server/database/item", &["GET", "POST", "DELETE"]),
    ("/server/database/list", &["GET"]),
    ("/server/database/restore", &["POST"]),
    ("/server/extensions/request", &["POST"]),
    ("/server/files/copy", &["POST"]),
    ("/server/files/delete_file", &["DELETE"]),
    ("/server/files/directory", &["GET", "POST", "DELETE"]),
    ("/server/files/list", &["GET"]),
    ("/server/files/metadata", &["GET"]),
    ("/server/files/metascan", &["POST"]),
    ("/server/files/move", &["POST"]),
    ("/server/files/thumbnails", &["GET"]),
    ("/server/files/zip", &["POST"]),
    ("/server/gcode_store", &["GET"]),
    ("/server/history/job", &["GET", "DELETE"]),
    ("/server/history/list", &["GET"]),
    ("/server/job_queue/job", &["POST", "DELETE"]),
    ("/server/job_queue/jump", &["POST"]),
    ("/server/spoolman/proxy", &["POST"]),
    ("/server/spoolman/spool_id", &["GET", "POST"]),
    ("/server/temperature_store", &["GET"]),
    ("/server/webcams/item", &["GET", "POST", "DELETE"]),
    ("/server/webcams/test", &["POST"]),
];
const ARGS: &[&str] = &[
    "access_token", "agent", "all", "arguments", "body", "client_name", "command", "count", "dest", "entry_id", "extended",
    "filename", "filenames", "force", "interface", "items", "job_id", "job_ids", "key", "limit", "method", "name", "namespace",
    "new_password", "objects", "order", "password", "path", "refresh_token", "request_method", "root", "script", "service", "since",
    "source", "spool_id", "start", "stream_url", "type", "uid", "url", "username", "value", "version", "wake_time",
];

fn junk() -> Vec<Value> {
    let deep = (0..60).fold(json!(1), |v, _| json!([v]));
    vec![
        Value::Null,
        json!(true),
        json!(-1),
        json!(i64::MAX),
        json!(u64::MAX),
        json!(1e308),
        json!(""),
        json!("/"),
        json!("/v1\u{20ac}"),
        json!("gcodes/\u{20ac}\u{0}\n"),
        json!("../../../../etc"),
        json!("gcodes/a.gcode"),
        json!("a.b..c."),
        json!("GET"),
        json!("x".repeat(70_000)),
        json!([]),
        json!([null, 1, "", []]),
        json!({}),
        json!({"": null, "a": {"b": 1}}),
        deep,
    ]
}

fn spoolman() -> &'static str {
    "[octoprint_compat]\n[history]\n[spoolman]\nserver: http://127.0.0.1:9\n[announcements]\nenable_moonlight: False"
}

#[test]
fn requests_of_junk() {
    let folder = Folder::new();
    let _klippy = Klippy::listen(&folder.0, |_, _| None);
    let mut srv = Server::start_in(folder, spoolman(), &[]);
    srv.until("Klipper is ready", 20, |s| s.get("/server/info").result()["klippy_state"] == "ready");
    let mut ws = srv.websocket();
    for value in junk() {
        let args: Value = ARGS.iter().map(|a| (a.to_string(), value.clone())).collect::<serde_json::Map<_, _>>().into();
        for (path, methods) in ENDPOINTS {
            for method in *methods {
                let r = srv.request(method, path, &[("Content-Type", "application/json")], args.to_string().as_bytes());
                assert!(r.status >= 200, "{method} {path}");
            }
        }
        for name in ["server.files.get_directory", "server.database.get_item", "server.history.list", "printer.objects.subscribe", "server.jsonrpc", ""] {
            call(&mut ws, name, args.clone());
        }
    }
    for text in ["", "[", "[]", "1", "null", "{}", "[[]]", "{\"jsonrpc\":\"2.0\"}", "{\"jsonrpc\":\"2.0\",\"method\":[],\"id\":{}}"] {
        ws.send(Message::text(text)).unwrap();
    }
    ws.send(Message::binary(vec![0xff, 0, 3])).unwrap();
    assert!(call(&mut ws, "server.info", json!({}))["result"].is_object());
    assert_eq!(srv.panics(), Vec::<String>::new());
    assert!(srv.is_running());
}

#[test]
fn http_of_junk() {
    let mut srv = Server::start("");
    std::fs::write(srv.path("gcodes/a.gcode"), "G28\n").unwrap();
    for range in ["bytes=0-9223372036854775807", "bytes=-9223372036854775808", "bytes=9-1", "bytes=-0", "bytes=--1", "x", "bytes=1-2,3-4"] {
        srv.request("GET", "/server/files/gcodes/a.gcode", &[("Range", range)], b"");
    }
    for target in ["/server/files/gcodes/%", "/server/files/gcodes/%ff%zz", "/server/files//", "/%e2%82", "/server/database/item?namespace=%&key=%zz&&=="] {
        srv.request("GET", target, &[("If-None-Match", "W/"), ("Authorization", "Bearer .."), ("X-Api-Key", "\u{e9}")], b"");
    }
    for ctype in ["multipart/form-data", "multipart/form-data; boundary=", "multipart/form-data; boundary=XX", "application/json"] {
        for body in [&b""[..], b"--XX", b"--XX\r\n\r\n", b"--XX\r\nContent-Disposition: form-data; name=\"file\"\r\n\r\n\r\n--XX--", b"{\"a\":"] {
            let r = srv.request("POST", "/server/files/upload", &[("Content-Type", ctype)], body);
            assert!(r.status >= 400, "{ctype}: {}", r.status);
            srv.request("POST", "/server/jsonrpc", &[("Content-Type", ctype)], body);
        }
    }
    for name in ["\u{20ac}.gcode", "..", "/", "a/../../../x.gcode", ".thumbs/x.gcode", &"n".repeat(300)] {
        srv.upload(name, b"G28\n", &[("path", "\u{20ac}/x"), ("print", "yes")]);
    }
    assert_eq!(srv.upload("long.gcode", b"G28\n", &[("path", &"x".repeat(100_000))]).status, 500);
    assert_eq!(srv.panics(), Vec::<String>::new());
    assert!(srv.is_running());
    assert_eq!(std::fs::read_dir(srv.path("tmp")).unwrap().count(), 0);
}

#[test]
fn files_of_junk() {
    let mut srv = Server::start("[file_manager]\nenable_object_processing: True\n");
    let mut files: Vec<Vec<u8>> = vec![b"".to_vec(), vec![0xff; 3000], vec![b'x'; 5_000_000], b"M486 T99999999999\n".to_vec(), b"M486 T2\nM486 S5\nG1 X Y E\n".to_vec()];
    for slicer in ["generated by PrusaSlicer 2.7.1 on 2026-01-01 at 10:00:00 UTC", "generated by OrcaSlicer 2.1 on 2026-01-01 at 10:00:00 UTC", "Generated with Cura_SteamEngine 5.0", "Sliced by ideaMaker 4.3", "KISSlicer - PRO", "generated by Slic3r \u{20ac}"] {
        for junk in [
            "; printing object \n; printing object \u{20ac}\nG1 X1 Y1 E1\n; stop printing object x\n",
            "; thumbnail begin 99999999999999x1 4\n; AAAA\n; thumbnail end\n; thumbnail begin 32x32 4\n; iVBORw0KGgo=\n; thumbnail end\n",
            ";MESH:\n;MESH:NONMESH\nG1 X1e999 Y- E1\n;TIME_ELAPSED:x\n;PRINTING:\n;PRINTING_ID:\n;TOTAL_NUM:9\n",
            "; estimated printing time (normal mode) = 99999999999999999999d 1h\n; filament_colour = ;;;#zz\n; nozzle_temperature = \"\n; layer_height = .\n;Layer height: 1.1.1\n",
        ] {
            files.push(format!(";{slicer}\n{junk}").into_bytes());
            files.push(format!(";{slicer}\r{junk}\u{20ac}").replace('\n', "\r\n").into_bytes());
        }
    }
    for (i, data) in files.iter().enumerate() {
        assert_eq!(srv.upload(&format!("{i}.gcode"), data, &[]).status, 201, "{i}");
        assert_eq!(srv.get(&format!("/server/files/metadata?filename={i}.gcode")).status, 200, "{i}");
    }
    assert_eq!(srv.panics(), Vec::<String>::new());
    assert!(srv.is_running());
}

#[test]
fn a_klipper_of_junk() {
    let folder = Folder::new();
    let klippy = Klippy::listen(&folder.0, |_, _| None);
    let mut srv = Server::start_in(folder, spoolman(), &[]);
    srv.until("Klipper is ready", 20, |s| s.get("/server/info").result()["klippy_state"] == "ready");
    let mut ws = srv.websocket();
    call(&mut ws, "printer.objects.subscribe", json!({"objects": {"toolhead": null, "print_stats": ["state"]}}));
    for text in ["", "x", "null", "[]", "1", "{\"id\":{}}", "{\"id\":99,\"result\":1}", "{\"method\":1}", "{\"method\":\"nobody\"}", "\u{20ac}"] {
        assert!(klippy.send(text.as_bytes()));
    }
    assert!(klippy.send(&[0xff, 0xfe, 0]));
    for value in junk() {
        for method in ["process_status_update", "process_gcode_response", "shutdown_machine_", "spoolman_set_active_spool", "status_update"] {
            klippy.send(json!({"method": method, "params": value}).to_string().as_bytes());
            klippy.send(json!({"method": method, "params": {"eventtime": value, "status": value, "response": value, "spool_id": value}}).to_string().as_bytes());
        }
        for object in ["print_stats", "webhooks", "toolhead", "virtual_sdcard", "display_status", "idle_timeout", "extruder", "heaters"] {
            klippy.status(1.0, json!({object: value}));
            let fields = ["state", "state_message", "filename", "position", "extruder", "total_duration", "print_duration", "filament_used", "message", "temperature", "target"];
            let all: Value = fields.iter().map(|f| (f.to_string(), value.clone())).collect::<serde_json::Map<_, _>>().into();
            klippy.status(1.0, json!({object: all}));
        }
    }
    // after all that a print is followed as any other
    klippy.status(2.0, json!({"webhooks": {"state": "ready"}, "print_stats": {"state": "standby", "filename": "", "total_duration": 0.0, "print_duration": 0.0, "filament_used": 0.0}}));
    klippy.status(3.0, json!({"print_stats": {"state": "printing", "filename": "a.gcode", "total_duration": 1.0, "print_duration": 1.0}}));
    klippy.status(9.0, json!({"print_stats": {"state": "complete", "total_duration": 9.0, "print_duration": 8.0}}));
    srv.until("the print is in the history", 10, |s| {
        let jobs = s.get("/server/history/list?limit=1").result();
        jobs["jobs"][0]["filename"] == "a.gcode" && jobs["jobs"][0]["status"] == "completed"
    });
    assert_eq!(srv.panics(), Vec::<String>::new());
    assert!(srv.is_running());
}
