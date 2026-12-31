// The database runs beside the server, in the order it was asked
mod common;
use common::*;
use serde_json::json;
use std::time::Duration;

// Another program holds the database: who asks for it waits, and nobody else does
#[test]
fn a_busy_database_holds_up_only_who_asks_for_it() {
    let srv = Server::start("");
    let item = |key: &str| json!({"namespace": "test", "key": key, "value": key});
    assert_eq!(srv.post("/server/database/item", &item("before")).status, 200);
    let mut db = rusqlite::Connection::open(srv.path("database/moonraker-sql.db")).unwrap();
    let lock = db.transaction_with_behavior(rusqlite::TransactionBehavior::Exclusive).unwrap();
    let slowest = srv.slowest_answer_during(|| {
        srv.post("/server/database/item", &item("during"));
    });
    drop(lock);
    assert!(slowest < Duration::from_millis(500), "a request took {slowest:?}");
    // a write waits for the ones before it, and a read sees them
    assert_eq!(srv.post("/server/database/item", &item("after")).status, 200);
    let all = srv.get("/server/database/item?namespace=test").result()["value"].clone();
    assert_eq!(all, json!({"before": "before", "after": "after"}));
}

// A commit that fails takes its write with it: the next one doesn't bring it back
#[test]
fn a_failed_commit_is_undone() {
    let srv = Server::start("");
    let item = |key: &str| json!({"namespace": "test", "key": key, "value": key});
    let mut db = rusqlite::Connection::open(srv.path("database/moonraker-sql.db")).unwrap();
    {
        // a reader lets a write begin, and not commit
        let tx = db.transaction().unwrap();
        let _: i64 = tx.query_row("SELECT count(*) FROM namespace_store", [], |r| r.get(0)).unwrap();
        srv.post("/server/database/item", &item("failed"));
    }
    assert_eq!(srv.post("/server/database/item", &item("saved")).status, 200);
    let all = srv.get("/server/database/item?namespace=test").result()["value"].clone();
    assert_eq!(all, json!({"saved": "saved"}));
}

// What was asked for before the server stops is in the database afterwards
#[test]
fn the_last_writes_are_kept() {
    let srv = Server::start("");
    let cam = json!({"name": "last", "service": "mjpegstreamer", "stream_url": "/webcam"});
    assert_eq!(srv.post("/server/webcams/item", &cam).status, 200);
    let folder = srv.stop();
    let srv = Server::start_in(folder, "", &[]);
    let cams = srv.get("/server/webcams/list").result();
    assert_eq!(cams["webcams"][0]["name"], "last");
}
