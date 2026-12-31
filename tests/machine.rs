// What the server may do to the machine it runs on
mod common;
use common::*;
use serde_json::json;

// [update_manager] is refused, as an unknown component is, and everything else runs
#[test]
fn an_update_manager_section_updates_nothing() {
    if cfg!(feature = "update-manager") {
        return;
    }
    let srv = Server::start("[update_manager]\nenable_auto_refresh: True\n");
    let info = srv.get("/server/info").result();
    assert!(info["failed_components"].as_array().unwrap().contains(&json!("update_manager")), "{info}");
    for target in ["/machine/update/moonraker", "/machine/update/system", "/machine/update/full"] {
        assert_eq!(srv.request("POST", target, &[], b"").status, 404, "{target}");
    }
}

// The unit file and the configuration belong to what installed the program: no option makes the
// server check them, and a failed check used to turn write access off
#[test]
fn the_installation_is_left_alone() {
    let srv = Server::start("[machine]\nprovider: none\nforce_validation: True\n");
    let info = srv.get("/server/info").result();
    assert_eq!(info["warnings"], json!([]), "{info}");
    let roots = srv.get("/server/files/roots").result();
    let config = roots.as_array().unwrap().iter().find(|r| r["name"] == "config").unwrap();
    assert_eq!(config["permissions"], "rw");
}
