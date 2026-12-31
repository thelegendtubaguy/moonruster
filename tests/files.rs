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

