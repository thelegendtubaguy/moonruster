// Uploads, archives and listings
mod common;
use common::*;
use serde_json::{json, Value};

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

