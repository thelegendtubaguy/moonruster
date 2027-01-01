// Who may ask: this server's own pages and programs by every name the printer
// goes by, and no page of another website
mod common;
use common::*;
use serde_json::json;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

/// The printers' own settings
const AUTH: &str = "[authorization]
trusted_clients:
    10.0.0.0/8
    127.0.0.0/8
    169.254.0.0/16
    172.16.0.0/12
    192.168.0.0/16
    FE80::/10
    ::1/128
cors_domains:
    *.lan
    *.local
    *://localhost
    *://localhost:*
    *://my.mainsail.xyz
    *://app.fluidd.xyz
[octoprint_compat]
";

/// What the printer's nginx adds for a computer on the network
const NGINX: [(&str, &str); 2] = [("X-Real-IP", "192.168.1.50"), ("X-Forwarded-For", "192.168.1.50")];

fn status(srv: &Server, method: &str, target: &str, headers: &[(&str, &str)]) -> u16 {
    srv.request(method, target, headers, b"").status
}

fn websocket(srv: &Server, headers: &[(&'static str, &str)]) -> Result<WebSocket, u16> {
    let mut req = format!("ws://127.0.0.1:{}/websocket", srv.port).into_client_request().unwrap();
    for (k, v) in headers {
        req.headers_mut().insert(*k, v.parse().unwrap());
    }
    let s = std::net::TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
    s.set_read_timeout(Some(std::time::Duration::from_secs(20))).unwrap();
    match tokio_tungstenite::tungstenite::client(req, s) {
        Ok((ws, _)) => Ok(ws),
        Err(tokio_tungstenite::tungstenite::HandshakeError::Failure(tokio_tungstenite::tungstenite::Error::Http(r))) => Err(r.status().as_u16()),
        Err(e) => panic!("{e}"),
    }
}

// The web page through nginx, by each name and port it is opened with
#[test]
fn the_printers_own_page_works_by_every_name() {
    let srv = Server::start(AUTH);
    let hosts = ["192.168.1.5", "192.168.1.5:10088", "[fe80::12]:10088", "printer", "printer:10088", "printer.local", "Printer.local:10088", "printer.lan", "printer.lan:10088"];
    for host in hosts {
        let origin = format!("http://{host}").to_lowercase();
        let mut headers = vec![("Host", host)];
        headers.extend(NGINX);
        assert_eq!(status(&srv, "GET", "/server/info", &headers), 200, "{host}");
        headers.push(("Origin", &origin));
        assert_eq!(status(&srv, "POST", "/server/database/item?namespace=ui&key=a&value=1", &headers), 200, "{host}");
        assert_eq!(status(&srv, "GET", "/access/oneshot_token", &headers), 200, "{host}");
        let mut ws = websocket(&srv, &headers).unwrap_or_else(|s| panic!("{host}: {s}"));
        let info = call(&mut ws, "server.info", json!({}));
        assert!(info["result"]["components"].is_array(), "{host}: {info}");
    }
    assert_eq!(srv.panics(), Vec::<String>::new());
}

// vo-services, the VO screen and slicers send no Origin. A slicer's upload goes to
// the port or through nginx, by address or by name
#[test]
fn programs_and_slicers_work() {
    let srv = Server::start(AUTH);
    let local = format!("127.0.0.1:{}", srv.port);
    for host in [&local, "localhost:7125", "localhost"] {
        assert_eq!(status(&srv, "GET", "/server/info", &[("Host", host)]), 200, "{host}");
        assert_eq!(status(&srv, "POST", "/server/files/directory?path=gcodes/made", &[("Host", host)]), if host == local { 200 } else { 400 }, "{host}");
        assert!(websocket(&srv, &[("Host", host)]).is_ok(), "{host}");
    }
    for host in ["192.168.1.5:7125", "192.168.1.5", "printer.local", "printer.lan:10088", "printer"] {
        for headers in [vec![], NGINX.to_vec()] {
            let (ctype, body) = multipart("part.gcode", b"G28\n", &[("print", "false")]);
            let mut headers = headers;
            headers.extend([("Host", host), ("Content-Type", &ctype)]);
            assert_eq!(status(&srv, "GET", "/api/version", &headers), 200, "{host}");
            assert_eq!(srv.request("POST", "/api/files/local", &headers, &body).status, 201, "{host}");
        }
    }
    // HTTP/1.0 programs may name no host
    assert_eq!(status(&srv, "GET", "/server/info", &[("Host", "")]), 200);
}

// A slicer keeps sending a key that was replaced. It gets what it would without one
#[test]
fn a_wrong_api_key_counts_as_none() {
    let srv = Server::start(AUTH);
    let wrong = ("X-Api-Key", "0123456789abcdef0123456789abcdef");
    let far = [("X-Real-IP", "203.0.113.9"), ("X-Forwarded-For", "203.0.113.9")];
    let right = srv.get("/access/api_key").result();
    let right = ("X-Api-Key", right.as_str().unwrap());
    for target in ["/server/info", "/api/version", "/access/user?token="] {
        for (from, key, expected) in [(NGINX, wrong, 200), (NGINX, right, 200), (far, wrong, 401), (far, right, 200)] {
            let headers = [("Host", "192.168.1.5"), from[0], from[1], key];
            assert_eq!(status(&srv, "GET", target, &headers), expected, "{target} {headers:?}");
        }
        assert_eq!(status(&srv, "GET", target, &[("Host", "example.com"), NGINX[0], NGINX[1], wrong]), 401, "{target}");
    }
    let (ctype, body) = multipart("part.gcode", b"G28\n", &[("print", "false")]);
    let headers = [("Host", "192.168.1.5"), NGINX[0], NGINX[1], wrong, ("Content-Type", ctype.as_str())];
    assert_eq!(srv.request("POST", "/api/files/local", &headers, &body).status, 201);
    // and where everyone needs a login, a wrong key isn't one
    let srv = Server::start(&AUTH.replace("cors_domains:", "force_logins: True\ncors_domains:"));
    let body = json!({"username": "a", "password": "password"}).to_string();
    assert_eq!(srv.request("POST", "/access/user", &[("Content-Type", "application/json")], body.as_bytes()).status, 200);
    assert_eq!(status(&srv, "GET", "/server/info", &[("Host", "192.168.1.5"), NGINX[0], NGINX[1], wrong]), 401);
}

// Another printer's page reads this one's state, as the paired printers' overview does
#[test]
fn allowed_websites_are_answered() {
    let srv = Server::start(AUTH);
    for origin in ["http://192.168.1.9", "http://192.168.1.9:10088", "http://other.local", "http://app.fluidd.xyz", "https://my.mainsail.xyz"] {
        let mut headers = vec![("Host", "192.168.1.5"), ("Origin", origin), ("Sec-Fetch-Site", "cross-site")];
        headers.extend(NGINX);
        assert_eq!(status(&srv, "GET", "/server/info", &headers), 200, "{origin}");
        assert_eq!(status(&srv, "OPTIONS", "/server/info", &headers), 204, "{origin}");
        assert!(websocket(&srv, &headers).is_ok(), "{origin}");
    }
}

#[test]
fn other_websites_are_refused() {
    let srv = Server::start(AUTH);
    std::fs::write(srv.path("gcodes/a.png"), "x").unwrap();
    for site in [("Origin", "https://example.com"), ("Origin", "null"), ("Origin", "http://192.168.1.5.example.com"), ("Sec-Fetch-Site", "cross-site")] {
        let mut headers = vec![("Host", "192.168.1.5"), site];
        headers.extend(NGINX);
        for (method, target) in [("GET", "/server/info"), ("POST", "/printer/print/start?filename=a.gcode"), ("POST", "/server/files/directory?path=gcodes/b"), ("POST", "/server/jsonrpc"), ("DELETE", "/server/files/gcodes/a.png"), ("POST", "/server/files/upload"), ("OPTIONS", "/server/info")] {
            assert_eq!(status(&srv, method, target, &headers), 403, "{site:?} {method} {target}");
        }
        assert_eq!(websocket(&srv, &headers).err(), Some(403), "{site:?}");
    }
    assert!(srv.path("gcodes/a.png").exists() && !srv.path("gcodes/b").exists());
    // a picture or a link to a file still works
    assert_eq!(status(&srv, "GET", "/server/files/gcodes/a.png", &[("Host", "192.168.1.5"), ("Sec-Fetch-Site", "cross-site")]), 200);
    // a link to a site is followed only to one that is allowed
    assert_eq!(status(&srv, "GET", "/server/redirect?url=http://other.local/page?a=b", &[]), 302);
    assert_eq!(status(&srv, "GET", "/server/redirect?url=http://other.local@example.com/", &[]), 400);
}

// A website's own name that leads to the printer: the client isn't trusted for its address
#[test]
fn a_websites_name_for_the_printer_is_refused() {
    let srv = Server::start(AUTH);
    for host in ["example.com", "example.com:7125", "192.168.1.5.example.com", "192.168.1.5x.example.com"] {
        let origin = format!("http://{host}");
        let mut headers = vec![("Host", host), ("Origin", &origin), ("Sec-Fetch-Site", "same-origin")];
        headers.extend(NGINX);
        assert_eq!(status(&srv, "GET", "/server/info", &headers), 401, "{host}");
        assert_eq!(status(&srv, "POST", "/server/files/directory?path=gcodes/b", &headers), 401, "{host}");
        let mut ws = websocket(&srv, &headers).unwrap();
        assert_eq!(call(&mut ws, "server.files.list", json!({}))["error"]["message"], "Unauthorized", "{host}");
    }
    assert!(!srv.path("gcodes/b").exists());
    // an API key is asked for by name of the key, not of the host
    let key = srv.get("/access/api_key").result();
    assert_eq!(status(&srv, "GET", "/server/info", &[("Host", "example.com"), ("X-Api-Key", key.as_str().unwrap())]), 200);
    // and the operator can allow the name
    let srv = Server::start(&AUTH.replace("    *.lan\n", "    *.lan\n    *://printer.example.com\n"));
    assert_eq!(status(&srv, "GET", "/server/info", &[("Host", "printer.example.com:10088")]), 200);
}

#[test]
fn allowed_hosts_are_the_only_ones() {
    let srv = Server::start(&AUTH.replace("cors_domains:", "allowed_hosts:\n    printer.local\n    127.0.0.1:*\ncors_domains:"));
    for (host, expected) in [("printer.local", 200), ("PRINTER.LOCAL", 200), ("127.0.0.1:7125", 200), ("192.168.1.5", 403), ("", 403), ("printer.local:1", 403)] {
        assert_eq!(status(&srv, "GET", "/server/info", &[("Host", host)]), expected, "{host:?}");
    }
    assert_eq!(websocket(&srv, &[("Host", "192.168.1.5")]).err(), Some(403));
}

// A link or a picture on any website sends a GET, so G-code needs a POST
#[test]
fn only_what_reads_klipper_answers_a_get() {
    let folder = Folder::new();
    let klippy = Klippy::listen(&folder.0, |_, _| None);
    let srv = Server::start_in(folder, AUTH, &[]);
    srv.until("Klipper is ready", 20, |s| s.get("/server/info").result()["klippy_state"] == "ready");
    assert_eq!(status(&srv, "GET", "/printer/gcode/script?script=M112", &[]), 405);
    assert_eq!(status(&srv, "POST", "/printer/gcode/script?script=M117", &[]), 200);
    assert_eq!(status(&srv, "GET", "/printer/info", &[]), 200);
    assert_eq!(status(&srv, "GET", "/printer/objects/query?print_stats", &[]), 200);
    let scripts = klippy.scripts();
    assert!(scripts.contains(&"M117".into()) && !scripts.contains(&"M112".into()), "{scripts:?}");
}
