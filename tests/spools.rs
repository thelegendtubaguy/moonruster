// Spools of a Spoolman server or the printer's own library: their tags, places and slots
mod common;
use common::*;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const READ: &str = "aaaaaaaaaaaaaaaa";
const UID: &str = "60F20C3B";

/// Spoolman's API: what it was asked, and the spools it has
#[derive(Clone, Default)]
struct Spoolman {
    asked: Arc<Mutex<Vec<(String, Value)>>>,
    spools: Arc<Mutex<Vec<Value>>>,
    /// the filament of the spool a slot is given
    filament: Arc<Mutex<Value>>,
    /// a new spool is made, and the answer lost
    loses_answers: Arc<Mutex<bool>>,
}

impl Spoolman {
    fn listen(address: &str) -> (Self, u16) {
        let listener = TcpListener::bind(address).unwrap();
        let (port, spoolman) = (listener.local_addr().unwrap().port(), Self::default());
        let s = spoolman.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let s = s.clone();
                std::thread::spawn(move || s.serve(stream));
            }
        });
        (spoolman, port)
    }

    fn serve(&self, mut stream: TcpStream) -> Option<()> {
        let mut start = [0; 2048];
        let n = stream.peek(&mut start).ok()?;
        if String::from_utf8_lossy(&start[..n]).to_lowercase().contains("upgrade: websocket") {
            let mut ws = tokio_tungstenite::tungstenite::accept(stream).ok()?;
            while ws.read().is_ok() {}
            return None;
        }
        let mut input = BufReader::new(stream.try_clone().ok()?);
        let (mut line, mut length) = (String::new(), 0);
        input.read_line(&mut line).ok()?;
        let target = line.rsplit_once(' ')?.0.replacen("/spools", "", 1).replacen("/api/v1/", "", 1);
        loop {
            line.clear();
            input.read_line(&mut line).ok()?;
            match line.trim().to_lowercase().strip_prefix("content-length:") {
                Some(n) => length = n.trim().parse().ok()?,
                None if line.trim().is_empty() => break,
                None => {}
            }
        }
        let mut body = vec![0; length];
        input.read_exact(&mut body).ok()?;
        let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
        self.asked.lock().unwrap().push((target.clone(), body.clone()));
        let answer = self.answer(&target, &body)?.to_string();
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}", answer.len()).ok()
    }

    fn answer(&self, target: &str, body: &Value) -> Option<Value> {
        let mut spools = self.spools.lock().unwrap();
        let (method, path) = target.split_once(' ')?;
        let id = path.split('/').nth(1).and_then(|id| id.parse::<usize>().ok());
        Some(match (method, path.split(['/', '?']).next()?, id) {
            ("POST", "tag", _) => json!({"uid": body["uid"], "reader_id": body["reader_id"], "matched_spool_id": null, "matched_filament_id": null}),
            ("POST", "spool", None) if path == "spool/slot" => json!({"spool": {"id": 12, "filament": *self.filament.lock().unwrap()}}),
            ("POST", "spool", None) => {
                let spool = json!({"id": spools.len() + 1, "archived": false, "tags": [], "initial_weight": body["initial_weight"], "location": null});
                spools.push(spool.clone());
                if *self.loses_answers.lock().unwrap() {
                    return None;
                }
                spool
            }
            ("POST", "spool", Some(id)) => {
                spools[id - 1]["tags"].as_array_mut()?.push(body.clone());
                spools[id - 1].clone()
            }
            ("PATCH", _, Some(id)) => {
                spools[id - 1]["location"] = body["location"].clone();
                spools[id - 1].clone()
            }
            ("GET", "spool", Some(id)) => spools[id - 1].clone(),
            ("GET", "spool", None) if path.contains("tag=") => json!([]),
            ("GET", "spool", None) => json!(*spools),
            ("GET", ..) => json!([]),
            ("POST", ..) => json!({"id": 3}),
            _ => json!({}),
        })
    }

    fn times_asked(&self, target: &str) -> usize {
        self.asked.lock().unwrap().iter().filter(|(t, _)| t == target).count()
    }
}

fn start(section: &str, slots: Arc<Mutex<Value>>) -> (Server, Klippy) {
    let folder = Folder::new();
    let klippy = Klippy::listen(&folder.0, move |method, params| {
        (method == "objects/query" && !params["objects"]["vo_spool_library"].is_null()).then(|| json!({"status": {"vo_spool_library": *slots.lock().unwrap()}}))
    });
    let srv = Server::start_in(folder, &format!("[history]\n{section}"), &[]);
    srv.until("the spools are there", 20, |s| {
        s.get("/server/info").result()["klippy_state"] == "ready" && s.get("/server/spoolman/status").result()["spoolman_connected"] == true
    });
    (srv, klippy)
}

fn ask(klippy: &Klippy, method: &str, params: Value) {
    assert!(klippy.send(json!({"method": method, "params": params}).to_string().as_bytes()));
}

fn answers(klippy: &Klippy) -> Vec<String> {
    klippy.scripts().into_iter().filter(|s| s.contains("SPOOL_LIBRARY")).collect()
}

// A slot is given every color of its spool, as the tag may not know them all
fn a_slot_is_told_all_its_spools_colors(library: &Spoolman, srv: &Server, klippy: &Klippy) {
    let mut told = answers(klippy).len();
    for (filament, colors) in [
        (json!({"multi_color_hexes": "12ab34,FFFFFF", "multi_color_direction": "longitudinal"}), " COLORS=12ab34,FFFFFF GRADIENT=1"),
        (json!({"multi_color_hexes": "12ab34,FFFFFF,000000", "multi_color_direction": "coaxial"}), " COLORS=12ab34,FFFFFF,000000 GRADIENT=0"),
        (json!({"multi_color_hexes": "12ab34,FFFFFF"}), " COLORS=12ab34,FFFFFF GRADIENT=0"),
        (json!({"color_hex": "12ab34", "multi_color_hexes": null}), ""),
        (json!({"multi_color_hexes": "12ab34", "multi_color_direction": "longitudinal"}), ""),
        (json!({"multi_color_hexes": "12ab34,M112"}), ""),
        (Value::Null, ""),
    ] {
        *library.filament.lock().unwrap() = filament;
        ask(klippy, "vo_spool_library_slot", json!({"slot": 3, "read": READ, "action": "find", "tag": UID}));
        told += 1;
        srv.until("Klipper has its answer", 5, |_| answers(klippy).len() == told);
        assert_eq!(answers(klippy)[told - 1], format!("_VO_SPOOL_LIBRARY_TAG SLOT=3 READ={READ} SPOOL=12{colors}"));
    }
    // a new filament says whether its colors blend, and one that says it oddly is ignored
    let give = |gradient: Value| {
        let filament = json!({"library": null, "vendor": "V", "name": "N", "material": "PLA", "colors": ["12ab34", "ffffff"], "gradient": gradient});
        ask(klippy, "vo_spool_library_slot", json!({"slot": 3, "read": READ, "action": "new", "filament": filament}));
    };
    give(json!("yes"));
    give(Value::Null);
    give(json!(true));
    srv.until("Klipper has its answer", 5, |_| answers(klippy).len() == told + 1);
    let asked: Vec<Value> = library.asked.lock().unwrap().iter().filter(|(_, b)| b["action"] == "new").map(|(_, b)| b["filament"]["gradient"].clone()).collect();
    assert_eq!(asked, [json!(true)]);
}

fn register(klippy: &Klippy) {
    let profile = json!({"vendor": "Elegoo", "name": "Elegoo PLA", "material": "PLA", "colors": ["12ab34"], "format": "qidi"});
    ask(klippy, "vo_spoolman_find_tag", json!({"slot": 5, "tag": "1a2b3c4d", "uid": UID, "request": READ, "profile": profile, "weight": 750}));
}

// Without a [spoolman] section the printer counts its spools itself
#[test]
fn the_printer_has_a_spool_library_of_its_own() {
    let (library, _) = Spoolman::listen("127.0.0.1:7135");
    let (srv, klippy) = start("", Default::default());
    let components = srv.get("/server/info").result()["components"].clone();
    let named = |name: &str| components.as_array().unwrap().contains(&json!(name));
    assert!(named("vo_spool_library") && !named("spoolman"));
    ask(&klippy, "vo_spool_library_slot", json!({"slot": 3, "read": READ, "action": "find", "tag": UID}));
    ask(&klippy, "vo_spool_library_slot", json!({"slot": 3, "read": "x", "action": "find"}));
    srv.until("Klipper has its answer", 5, |_| !answers(&klippy).is_empty());
    assert_eq!(answers(&klippy), [format!("_VO_SPOOL_LIBRARY_TAG SLOT=3 READ={READ} SPOOL=12")]);
    let asked = library.asked.lock().unwrap().iter().find(|(t, _)| t == "POST spool/slot").unwrap().1.clone();
    assert_eq!(asked, json!({"slot": 3, "action": "find", "spool": null, "tag": UID, "filament": null}));
    ask(&klippy, "vo_spool_library_set_active", json!({"spool_id": 12}));
    srv.until("the spool is the active one", 5, |s| s.get("/server/spoolman/spool_id").result()["spool_id"] == 12);
    a_slot_is_told_all_its_spools_colors(&library, &srv, &klippy);
}

// A spool made twice would count the same filament twice
#[test]
fn a_tag_makes_one_spool() {
    let (spoolman, port) = Spoolman::listen("127.0.0.1:0");
    let slots = Arc::new(Mutex::new(json!({"tag_reads": {"slot5": READ}})));
    let (srv, klippy) = start(&format!("[spoolman]\nserver: http://127.0.0.1:{port}\n"), slots.clone());
    *spoolman.loses_answers.lock().unwrap() = true;
    register(&klippy);
    srv.until("somebody has to look", 10, |_| answers(&klippy).len() == 1);
    *spoolman.loses_answers.lock().unwrap() = false;
    register(&klippy);
    srv.until("and still has to", 10, |_| answers(&klippy).len() == 2);
    let check = format!("_VO_SPOOL_LIBRARY_TAG SLOT=5 TAG=1a2b3c4d SPOOL=0 READ={READ} CHECK=1");
    assert_eq!(answers(&klippy), [check.clone(), check]);
    assert_eq!((spoolman.times_asked("POST spool"), spoolman.spools.lock().unwrap().len()), (1, 1));

    // another tag, of which every answer arrives
    let profile = json!({"vendor": "V", "name": "N", "material": "PLA", "colors": ["12ab34"]});
    ask(&klippy, "vo_spoolman_find_tag", json!({"slot": 5, "tag": "1a2b3c4d", "uid": "AABBCCDD", "request": READ, "profile": profile, "weight": 750}));
    srv.until("the spool is there", 10, |_| answers(&klippy).len() == 3);
    assert_eq!(answers(&klippy)[2], format!("_VO_SPOOL_LIBRARY_TAG SLOT=5 TAG=1a2b3c4d SPOOL=2 READ={READ}"));
    assert_eq!(spoolman.spools.lock().unwrap()[1]["tags"], json!([{"uid": "AABBCCDD"}]));

    // nothing is made for a read that Klipper has replaced
    slots.lock().unwrap()["tag_reads"]["slot5"] = json!("bbbbbbbbbbbbbbbb");
    register(&klippy);
    srv.until("it is answered", 10, |_| answers(&klippy).len() == 4);
    assert_eq!(spoolman.spools.lock().unwrap().len(), 2);
}

#[test]
fn a_spool_goes_back_to_its_place() {
    let (spoolman, port) = Spoolman::listen("127.0.0.1:0");
    spoolman.spools.lock().unwrap().push(json!({"id": 1, "location": "Shelf"}));
    let slots = Arc::new(Mutex::new(json!({"locations": true, "spools": {"slot5": 1}})));
    let (srv, klippy) = start(&format!("[spoolman]\nserver: http://127.0.0.1:{port}\n"), slots.clone());
    let place = || spoolman.spools.lock().unwrap()[0]["location"].clone();
    srv.until("it is in the slot", 10, |_| place().as_str().is_some_and(|p| p.ends_with(" \u{b7} 2B")));
    slots.lock().unwrap()["spools"] = json!({});
    ask(&klippy, "vo_spoolman_locations", json!({}));
    srv.until("it is back", 10, |_| place() == "Shelf");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(place(), "Shelf");
}
