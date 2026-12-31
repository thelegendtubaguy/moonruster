// Pictures of a print and the video of them, and above all that a print never waits for a picture that doesn't come
mod common;
use common::*;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const HEAD: &str = "SET_GCODE_VARIABLE MACRO=TIMELAPSE_TAKE_FRAME VARIABLE=takingframe VALUE=False";
const VIDEO: &str = "SET_GCODE_VARIABLE MACRO=TIMELAPSE_RENDER VARIABLE=render VALUE=False";
/// Says how far it is, copies the first picture as the video and keeps its arguments.
/// With a file "slow" beside it, it only runs
const FFMPEG: &str = r#"#!/bin/sh
here=$(dirname "$0"); printf '%s\n' "$@" > "$here/args"
[ -e "$here/slow" ] && exec sleep 60
printf 'frame=1\nfps=1\nprogress=continue\nframe=7\nprogress=end\n'
while [ $# -gt 2 ]; do [ "$1" = -i ] && in=$2; shift; done
ls "$(dirname "$in")" > "$here/pictures"; echo video > "$1"
"#;

/// A camera that answers, or takes requests and never does
struct Camera {
    port: u16,
    silent: Arc<AtomicBool>,
}

impl Camera {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let (port, silent) = (listener.local_addr().unwrap().port(), Arc::new(AtomicBool::new(false)));
        let quiet = silent.clone();
        std::thread::spawn(move || {
            let mut kept = Vec::new();
            for mut s in listener.incoming().flatten() {
                let _ = s.read(&mut [0; 4096]);
                match quiet.load(Ordering::Relaxed) {
                    true => kept.push(s),
                    false => s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\npicture").unwrap(),
                }
            }
        });
        Camera { port, silent }
    }
}

struct Printer {
    srv: Server,
    klippy: Klippy,
    camera: Camera,
    waits: Arc<Mutex<Value>>,
    refused: Arc<Mutex<usize>>,
}

impl Printer {
    fn start(settings: &str) -> Self {
        let folder = Folder::new();
        let camera = Camera::start();
        let ffmpeg = folder.0.join("ffmpeg");
        std::fs::write(&ffmpeg, FFMPEG).unwrap();
        std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();
        let waits = Arc::new(Mutex::new(json!({})));
        let refused = Arc::new(Mutex::new(0));
        let (w, r) = (waits.clone(), refused.clone());
        let klippy = Klippy::listen(&folder.0, move |method, params| {
            let mut refused = r.lock().unwrap();
            if method == "gcode/script" && params["script"] == HEAD && *refused > 0 {
                *refused -= 1;
                return Some(json!({"refused": "Klipper is busy"}));
            }
            (method == "objects/query" && !params["objects"]["gcode_macro TIMELAPSE_RENDER"].is_null()).then(|| json!({"status": w.lock().unwrap().clone()}))
        });
        let srv = Self::serve(folder, camera.port, settings);
        Printer { srv, klippy, camera, waits, refused }
    }

    fn serve(folder: Folder, camera: u16, settings: &str) -> Server {
        let at = folder.0.display().to_string();
        let conf = format!("[history]\n[timelapse]\noutput_path: {at}/videos\nframe_path: {at}/frames\nffmpeg_binary_path: {at}/ffmpeg\nsnapshoturl: http://127.0.0.1:{camera}/picture\n{settings}");
        let srv = Server::start_in(folder, &conf, &[]);
        srv.until("Klipper is ready", 20, |s| s.get("/server/info").result()["klippy_state"] == "ready");
        std::thread::sleep(Duration::from_millis(300));
        srv
    }

    fn restart(self) -> Self {
        let srv = Self::serve(self.srv.stop(), self.camera.port, "");
        Printer { srv, ..self }
    }

    fn call(&self, method: &str, params: Value) {
        assert!(self.klippy.send(json!({"method": method, "params": params}).to_string().as_bytes()));
    }

    fn picture(&self) {
        self.call("timelapse_newframe", json!({"macropark": {"enable": true}, "hyperlapse": "False"}));
    }

    fn sent(&self, script: &str) -> usize {
        self.klippy.scripts().iter().filter(|s| *s == script).count()
    }

    fn set(&self, settings: Value) {
        self.srv.post("/machine/timelapse/settings", &settings).result();
    }

    fn files(&self, folder: &str) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(self.srv.path(folder)).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    fn print(&self, state: &str, name: &str) {
        let stats = json!({"state": state, "filename": name, "message": "", "print_duration": 1.0, "total_duration": 1.0, "filament_used": 0.0});
        assert!(self.klippy.status(1.0, json!({"print_stats": stats})));
        std::thread::sleep(Duration::from_millis(400));
    }

    /// What Klipper heard of the video, in order
    fn told(&self) -> Vec<Value> {
        let requests = self.klippy.requests.lock().unwrap();
        requests.iter().filter(|r| r["method"] == "vo_print_queue/timelapse").map(|r| r["params"]["progress"].clone()).collect()
    }
}

// Klipper keeps the print waiting with the nozzle hot until it is told of every one of these
#[test]
fn the_head_is_let_go_whatever_becomes_of_the_picture() {
    let p = Printer::start("");
    let mut taken = 0;
    let mut let_go = |what: &str| {
        let asked = Instant::now();
        p.picture();
        taken += 1;
        while p.sent(HEAD) < taken {
            assert!(asked.elapsed() < Duration::from_millis(1500), "{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let_go("a picture");
    p.srv.until("the picture is there", 5, |_| p.files("frames") == ["frame000001.jpg"]);
    p.camera.silent.store(true, Ordering::Relaxed);
    let_go("a camera that never answers");
    let_go("another while it is waited for");
    p.set(json!({"enabled": false}));
    let_go("the time-lapse is off");
    p.set(json!({"enabled": true, "mode": "hyperlapse"}));
    let_go("a layer's picture in hyperlapse mode");
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(p.files("frames"), ["frame000001.jpg"]);
    p.camera.silent.store(false, Ordering::Relaxed);
    p.set(json!({"mode": "layermacro"}));
    p.picture();
    p.srv.until("the next picture is there", 5, |_| p.files("frames") == ["frame000001.jpg", "frame000002.jpg"]);
    assert_eq!(p.srv.get("/machine/timelapse/lastframeinfo").result(), json!({"framecount": 2, "lastframefile": "frame000002.jpg"}));
}

#[test]
fn klipper_is_asked_again_to_let_the_head_go() {
    let p = Printer::start("");
    *p.refused.lock().unwrap() = 2;
    p.picture();
    p.srv.until("Klipper took it", 5, |_| p.sent(HEAD) == 3);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(p.sent(HEAD), 3);
}

// A server that ended while the head was parked, or a video was made, never told Klipper
#[test]
fn a_print_waiting_for_an_earlier_server_goes_on() {
    let p = Printer::start("");
    p.picture();
    p.srv.until("the picture is there", 5, |_| p.files("frames") == ["frame000001.jpg"]);
    p.srv.until("the head is let go", 5, |_| p.sent(HEAD) == 1);
    *p.waits.lock().unwrap() = json!({"gcode_macro TIMELAPSE_TAKE_FRAME": {"takingframe": true}, "gcode_macro TIMELAPSE_RENDER": {"render": true}});
    let p = p.restart();
    p.srv.until("both are let go", 5, |_| (p.sent(HEAD), p.sent(VIDEO)) == (2, 1));
    // and the pictures go on from where they were
    p.picture();
    p.srv.until("the next picture is there", 5, |_| p.files("frames") == ["frame000001.jpg", "frame000002.jpg"]);
}

#[test]
fn a_print_ends_with_its_video() {
    let p = Printer::start("saveframes: True\nrotation: 90\n");
    let mut ws = p.srv.websocket();
    p.print("printing", "sub/it's 50%.gcode");
    p.picture();
    p.srv.until("the picture is there", 5, |_| p.files("frames") == ["frame000001.jpg"]);
    p.print("complete", "sub/it's 50%.gcode");
    p.srv.until("Klipper is told", 3, |_| p.told() == [json!(0)]);
    p.srv.until("the video is there", 15, |_| p.told().last() == Some(&Value::Null));
    let made = p.files("videos");
    assert_eq!(made.len(), 3, "{made:?}");
    assert!(made.iter().all(|f| f.starts_with("timelapse_it's 50%.gcode_")), "{made:?}");
    // the last picture five times more, and none of it left
    assert_eq!(std::fs::read_to_string(p.srv.path("pictures")).unwrap().lines().count(), 6);
    assert_eq!(p.files("frames"), ["frame000001.jpg"]);
    assert!(std::fs::read_to_string(p.srv.path("args")).unwrap().contains("-vf\ntranspose=1\n"));
    let video = made.iter().find(|f| f.ends_with(".mp4")).unwrap();
    let mut said = Vec::new();
    while said.last() != Some(&json!("success")) {
        let note: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        if note["method"] == "notify_timelapse_event" && note["params"][0]["action"] == "render" {
            let event = &note["params"][0];
            said.push(event["status"].clone());
            assert!(event["status"] != "success" || (event["filename"] == **video && event["printfile"] == "it's 50%.gcode"), "{event}");
        }
    }
    assert_eq!(said[0], json!("started"));
    assert!(said.contains(&json!("running")), "{said:?}");
}

// The next print's first pictures aren't a video of the one before
#[test]
fn the_next_print_ends_the_wait_for_a_video() {
    let p = Printer::start("");
    p.print("printing", "one.gcode");
    p.picture();
    p.srv.until("the picture is there", 5, |_| p.files("frames") == ["frame000001.jpg"]);
    p.print("complete", "one.gcode");
    p.print("printing", "two.gcode");
    p.picture();
    p.srv.until("its picture is there", 5, |_| p.files("frames") == ["frame000001.jpg"]);
    std::thread::sleep(Duration::from_secs(6));
    assert!(p.files("videos").is_empty());
    assert_eq!(p.told().last(), Some(&Value::Null));
}

#[test]
fn klipper_ends_a_video_for_the_next_print() {
    let p = Printer::start("");
    std::fs::write(p.srv.path("slow"), "").unwrap();
    p.picture();
    p.srv.until("the picture is there", 5, |_| p.files("frames") == ["frame000001.jpg"]);
    p.call("timelapse_render", json!({"byrendermacro": "True"}));
    p.srv.until("ffmpeg runs", 5, |s| s.path("args").exists());
    p.call("vo_timelapse_stop", json!({}));
    p.srv.until("the video is given up", 5, |_| p.told().last() == Some(&Value::Null));
    p.srv.until("the macro goes on", 5, |_| p.sent(VIDEO) == 1);
    assert_eq!((p.files("frames"), p.files("videos").len()), (vec!["frame000001.jpg".into()], 0));
}

#[test]
fn settings_last_and_reach_klipper() {
    let p = Printer::start("");
    let settings = json!({"park_time": 1, "parkhead": "true", "output_framerate": 24, "snapshoturl": "http://other/", "unknown": 1});
    let r = p.srv.post("/machine/timelapse/settings", &settings).result();
    assert_eq!((&r["park_time"], &r["parkhead"], &r["output_framerate"]), (&json!(1.0), &json!(true), &json!(24)));
    assert!(r["snapshoturl"].as_str().unwrap().ends_with("/picture"));
    assert_eq!(r["blockedsettings"], json!(["snapshoturl"]));
    p.srv.until("Klipper is told", 5, |_| p.klippy.scripts().iter().any(|s| s.starts_with("_SET_TIMELAPSE_SETUP ") && s.contains(" PARK_ENABLE=True PARK_POS=back_left") && s.contains(" PARK_TIME=1.0 ")));
    assert_eq!(p.srv.post("/machine/timelapse/settings", &json!({"park_time": 3, "output_framerate": "x"})).status, 400);
    let p = p.restart();
    let r = p.srv.get("/machine/timelapse/settings").result();
    assert_eq!((&r["park_time"], &r["parkhead"], &r["output_framerate"]), (&json!(1.0), &json!(true), &json!(24)));
}
