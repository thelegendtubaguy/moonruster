// Uploads, archives and listings
mod common;
use common::*;
use serde_json::{json, Value};
use std::io::Read;
use std::time::Duration;

const MB: usize = 1024 * 1024;

// A 200 MB file is archived in pieces, and the server answers others meanwhile
#[test]
fn an_archive_is_not_held_in_memory() {
    let srv = Server::start("");
    std::fs::write(srv.path("gcodes/small.gcode"), "G28\n").unwrap();
    std::fs::File::create(srv.path("gcodes/big.gcode")).unwrap().set_len(200 * MB as u64).unwrap();
    let before = srv.memory("VmHWM:");
    let slowest = srv.slowest_answer_during(|| {
        let r = srv.post("/server/files/zip", &json!({"items": ["gcodes"], "dest": "config/all.zip"})).result();
        assert_eq!(r["destination"]["path"], "all.zip");
    });
    let grown = srv.memory("VmHWM:").saturating_sub(before) / 1024;
    assert!(grown < 60, "{grown} MB more memory");
    assert!(slowest < Duration::from_millis(500), "a request took {slowest:?}");
    let mut zip = zip::ZipArchive::new(std::fs::File::open(srv.path("config/all.zip")).unwrap()).unwrap();
    assert_eq!(zip.by_name("gcodes/big.gcode").unwrap().size(), 200 * MB as u64);
    let mut small = String::new();
    zip.by_name("gcodes/small.gcode").unwrap().read_to_string(&mut small).unwrap();
    assert_eq!(small, "G28\n");
    assert_eq!(std::fs::read_dir(srv.path("tmp")).unwrap().count(), 0);
}

#[test]
fn a_failed_archive_leaves_nothing() {
    let srv = Server::start("");
    let r = srv.post("/server/files/zip", &json!({"items": ["gcodes/none.gcode"], "dest": "config/all.zip"}));
    assert_eq!(r.status, 400);
    assert!(!srv.path("config/all.zip").exists());
    assert_eq!(std::fs::read_dir(srv.path("tmp")).unwrap().count(), 0);
}

// The last piece of an upload doesn't fit: it is refused, and what was there before stays
#[test]
fn an_upload_is_whole_or_refused() {
    let limit = 2 * MB;
    let srv = Server::start_limited(Folder::new(), "", &[], Some(Limit::FileSize(limit as u64)));
    assert_eq!(srv.upload("part.gcode", b"G28\n", &[]).status, 201);
    let data = vec![b';'; limit + 10];
    for name in ["part.gcode", "new.gcode"] {
        assert_eq!(srv.upload(name, &data, &[]).status, 500, "{name}");
    }
    assert_eq!(std::fs::read(srv.path("gcodes/part.gcode")).unwrap(), b"G28\n");
    assert!(!srv.path("gcodes/new.gcode").exists());
    assert_eq!(std::fs::read_dir(srv.path("tmp")).unwrap().count(), 0);
    // one that fits still arrives
    assert_eq!(srv.upload("new.gcode", &data[..limit], &[]).status, 201);
    assert_eq!(std::fs::metadata(srv.path("gcodes/new.gcode")).unwrap().len(), limit as u64);
}

// Uploads at the same moment each keep to their own temporary file
#[test]
fn uploads_at_once_do_not_mix() {
    let srv = Server::start("");
    std::thread::scope(|s| {
        for i in 0..8u8 {
            let srv = &srv;
            s.spawn(move || assert_eq!(srv.upload(&format!("{i}.txt"), &vec![b'0' + i; 3 * MB], &[("root", "config")]).status, 201));
        }
    });
    for i in 0..8u8 {
        let data = std::fs::read(srv.path(&format!("config/{i}.txt"))).unwrap();
        assert!(data.len() == 3 * MB && data.iter().all(|b| *b == b'0' + i), "{i}");
    }
}

// Between file systems the file arrives under a name nobody sees, then takes its own
#[test]
fn an_upload_from_another_file_system_appears_at_once() {
    let other = std::path::Path::new("/dev/shm");
    if !other.is_dir() {
        return;
    }
    let srv = Server::start_in(Folder::new(), "", &[("TMPDIR", "/dev/shm")]);
    let mut ws = srv.websocket();
    call(&mut ws, "server.info", json!({}));
    for data in [&b"G28\n"[..], b"G28\nG1 X1\n"] {
        assert_eq!(srv.upload("a.gcode", data, &[]).status, 201);
        assert_eq!(std::fs::read(srv.path("gcodes/a.gcode")).unwrap(), data);
    }
    std::thread::sleep(Duration::from_millis(1500));
    ws.send(Message::text(json!({"jsonrpc": "2.0", "method": "server.info", "id": 9}).to_string())).unwrap();
    let mut changes = 0;
    while let Message::Text(t) = ws.read().unwrap() {
        let v: Value = serde_json::from_str(&t).unwrap();
        if v["id"] == 9 {
            break;
        }
        if v["method"] == "notify_filelist_changed" {
            let change = &v["params"][0];
            // the start's own backup of the configuration can still be announced
            if change["item"]["root"] != "gcodes" || change["item"]["path"] == ".thumbs" {
                continue;
            }
            assert_eq!((&change["action"], &change["item"]["path"]), (&json!("create_file"), &json!("a.gcode")), "{change}");
            changes += 1;
        }
    }
    assert_eq!(changes, 2);
}

#[test]
fn a_library_of_thousands_lists_whole() {
    let folder = Folder::new();
    for i in 0..3000 {
        let dir = folder.0.join(format!("gcodes/{}", i % 7));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("File {i:04}.gcode")), "").unwrap();
    }
    std::fs::write(folder.0.join("gcodes/notes.txt"), "").unwrap();
    let srv = Server::start_in(folder, "", &[]);
    let lists: Vec<Value> = std::thread::scope(|s| {
        let gets: Vec<_> = (0..6).map(|_| s.spawn(|| srv.get("/server/files/list").result())).collect();
        gets.into_iter().map(|t| t.join().unwrap()).collect()
    });
    for list in lists {
        let paths: Vec<&str> = list.as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap()).collect();
        assert_eq!(paths.len(), 3000);
        assert_eq!(paths[0], "0/File 0000.gcode");
        assert!(paths.is_sorted());
    }
    let dir = srv.get("/server/files/directory?path=gcodes&extended=true").result();
    assert_eq!(dir["dirs"].as_array().unwrap().len(), 7);
    assert_eq!(dir["files"][0]["filename"], "notes.txt");
    assert_eq!(dir["root_info"], json!({"name": "gcodes", "permissions": "rw"}));
}

// The objects of a 120 MB file are marked with little memory, and the file is whole
#[test]
fn objects_are_marked_in_a_file_larger_than_the_memory() {
    let folder = Folder::new();
    let gcode = folder.0.join("big.gcode");
    let mut data = String::from("; generated by PrusaSlicer 2.7.1 on 2026-01-01 at 10:00:00 UTC\n\nG28\n");
    let moves = "G1 X10 Y10 E1\nG1 X20.5 Y12 E1\n".repeat(40_000);
    for i in 0..100 {
        data.push_str(&format!("; printing object cube id:{i} copy 0\n{moves}; stop printing object cube id:{i} copy 0\n"));
    }
    std::fs::write(&gcode, &data).unwrap();
    let config = json!({"filename": "big.gcode", "gcode_dir": folder.0, "check_objects": true, "processors": []});
    std::fs::write(folder.0.join("cfg.json"), config.to_string()).unwrap();
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_moonruster"));
    cmd.args(["--metadata", "-c"]).arg(folder.0.join("cfg.json")).env("TMPDIR", &folder.0);
    let mut child = spawn(cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()));
    let (mut peak, mut nice) = (0, 0);
    while child.try_wait().unwrap().is_none() {
        peak = peak.max(memory(child.id(), "VmHWM:").unwrap_or(0) / 1024);
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", child.id())).unwrap_or_default();
        nice = nice.max(stat.rsplit(')').next().unwrap().split_whitespace().nth(16).map_or(0, |n| n.parse().unwrap()));
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut out = String::new();
    child.stdout.take().unwrap().read_to_string(&mut out).unwrap();
    let result: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(result["metadata"]["file_processors"], json!(["preprocess_cancellation"]));
    assert!(peak > 0 && peak < 40, "{peak} MB");
    assert!(nice >= 5, "it runs at nice {nice}, before Klipper's own work");
    let marked = std::fs::read_to_string(&gcode).unwrap();
    assert_eq!(marked.matches("EXCLUDE_OBJECT_DEFINE NAME=cube_id_").count(), 100);
    assert_eq!(marked.matches("EXCLUDE_OBJECT_START NAME=cube_id_").count(), 100);
    let unmarked: String = marked.split_inclusive('\n').filter(|l| !l.starts_with("EXCLUDE_OBJECT")).collect();
    let added = "\n\n; Pre-Processed for Cancel-Object support by preprocess_cancellation v0.2.0\n; 100 known objects\n";
    assert!(unmarked.replacen(added, "", 1) == data);
}
