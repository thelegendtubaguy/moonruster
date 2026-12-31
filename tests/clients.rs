// Clients that stop reading, and more of them than there are file handles
mod common;
use common::*;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::time::Duration;

const SUBSCRIBE: &str = r#"{"jsonrpc":"2.0","method":"printer.objects.subscribe","params":{"objects":{"toolhead":null}},"id":1}"#;

fn clients(srv: &Server) -> u64 {
    srv.get("/server/info").result()["websocket_count"].as_u64().unwrap()
}

/// 60 MB of status updates
fn flood(klippy: &Klippy) {
    let text = "x".repeat(200_000);
    for i in 0..300 {
        assert!(klippy.status(i as f64, json!({"toolhead": {"text": text, "n": i}})));
    }
}

// Two clients stop reading without leaving, on the websocket and on the socket
// file. Both are dropped, and the one that reads misses nothing
#[test]
fn clients_that_stop_reading_are_dropped() {
    let folder = Folder::new();
    let klippy = Klippy::listen(&folder.0, |_, _| None);
    let srv = Server::start_in(folder, "", &[]);
    srv.until("Klipper is ready", 20, |s| s.get("/server/info").result()["klippy_state"] == "ready");
    let mut reading = srv.websocket();
    let mut stalled = srv.websocket();
    for ws in [&mut reading, &mut stalled] {
        let r = call(ws, "printer.objects.subscribe", json!({"objects": {"toolhead": null}}));
        assert!(r["result"]["eventtime"].is_number(), "{r}");
    }
    let mut unix = std::os::unix::net::UnixStream::connect(srv.path("comms/moonraker.sock")).unwrap();
    unix.write_all(format!("{SUBSCRIBE}\x03").as_bytes()).unwrap();
    let mut first = Vec::new();
    BufReader::with_capacity(1, unix.try_clone().unwrap()).read_until(3, &mut first).unwrap();
    assert_eq!(clients(&srv), 3);
    let before = srv.memory("VmHWM:");
    let reader = std::thread::spawn(move || {
        let mut next = 0;
        while next < 300 {
            if let Message::Text(t) = reading.read().unwrap() {
                let v: Value = serde_json::from_str(&t).unwrap();
                if let Some(n) = v["params"][0]["toolhead"]["n"].as_u64() {
                    assert_eq!(n, next);
                    next += 1;
                }
            }
        }
        reading
    });
    flood(&klippy);
    let reading = reader.join().unwrap();
    srv.until("the stalled clients are dropped", 10, |s| clients(s) == 1);
    let grown = srv.memory("VmHWM:").saturating_sub(before) / 1024;
    assert!(grown < 40, "{grown} MB more memory");
    drop((reading, stalled, unix));
    srv.until("no client is left", 10, |s| clients(s) == 0);
}

/// The processor time a server has used
fn processor_time(srv: &Server) -> Duration {
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", srv.pid())).unwrap();
    let ticks: u64 = stat.rsplit(')').next().unwrap().split_whitespace().skip(11).take(2).map(|n| n.parse::<u64>().unwrap()).sum();
    // USER_HZ is 100 on every Linux
    Duration::from_millis(ticks * 10)
}

// Out of file handles the server waits for one rather than trying without a
// pause, and it answers again once clients have left
#[test]
fn clients_beyond_the_file_handles_wait() {
    let srv = Server::start_limited(Folder::new(), "", &[], Some(Limit::OpenFiles(100)));
    let idle: Vec<_> = (0..150).map(|_| std::net::TcpStream::connect(("127.0.0.1", srv.port)).unwrap()).collect();
    std::thread::sleep(Duration::from_millis(500));
    let before = processor_time(&srv);
    std::thread::sleep(Duration::from_secs(2));
    let used = processor_time(&srv) - before;
    assert!(used < Duration::from_millis(200), "{used:?} of processor time in 2 s");
    drop(idle);
    assert_eq!(srv.get("/server/info").status, 200);
}
