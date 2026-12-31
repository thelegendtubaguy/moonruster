// The built server on a temporary folder, with a stand-in Klipper socket
#![allow(dead_code)]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub type WebSocket = tokio_tungstenite::tungstenite::WebSocket<TcpStream>;
pub use tokio_tungstenite::tungstenite::Message;

static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// A folder of its own for one test, removed when it ends
pub struct Folder(pub PathBuf);

impl Folder {
    pub fn new() -> Self {
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("moonruster-test-{}-{}", std::process::id(), n));
        std::fs::create_dir_all(&path).unwrap();
        Folder(path)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

impl Response {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&self.body)))
    }
    pub fn result(&self) -> Value {
        assert_eq!(self.status, 200, "{}", String::from_utf8_lossy(&self.body));
        self.json()["result"].clone()
    }
}

/// What a server may use at most
#[derive(Clone, Copy)]
pub enum Limit {
    /// a file's size in bytes, which stands in for a full disk
    FileSize(u64),
    OpenFiles(u64),
    /// its own memory, as a service's soft limit
    Memory(u64),
    /// one processor
    OneCpu,
}

pub struct Server {
    pub folder: Folder,
    pub port: u16,
    child: Child,
}

/// Held while a port is picked and while a program starts. Between its fork and
/// its exec a program has a copy of every socket here, so it would keep the port
/// open and take the first connections to it
static STARTING: Mutex<()> = Mutex::new(());

pub fn spawn(cmd: &mut Command) -> Child {
    let _starting = STARTING.lock().unwrap_or_else(|e| e.into_inner());
    cmd.spawn().unwrap()
}

fn free_port() -> u16 {
    let _starting = STARTING.lock().unwrap_or_else(|e| e.into_inner());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

impl Server {
    /// Starts the server with extra configuration sections
    pub fn start(sections: &str) -> Self {
        Self::start_in(Folder::new(), sections, &[])
    }

    pub fn start_in(folder: Folder, sections: &str, env: &[(&str, &str)]) -> Self {
        Self::start_limited(folder, sections, env, None)
    }

    pub fn start_limited(folder: Folder, sections: &str, env: &[(&str, &str)], limit: Option<Limit>) -> Self {
        let port = free_port();
        for d in ["config", "gcodes", "logs", "comms", "database", "misc", "tmp"] {
            std::fs::create_dir_all(folder.0.join(d)).unwrap();
        }
        // there, so it isn't fetched
        std::fs::write(folder.0.join("misc/usb.ids"), "").unwrap();
        let provider = if sections.contains("[machine]") { "" } else { "[machine]\nprovider: none\n" };
        let auth = if sections.contains("[authorization]") { "" } else { "[authorization]\ntrusted_clients:\n    127.0.0.0/8\n" };
        let conf = format!(
            "[server]\nhost: 127.0.0.1\nport: {port}\nklippy_uds_address: {}\n{auth}{provider}{sections}\n",
            folder.0.join("comms/klippy.sock").display()
        );
        std::fs::write(folder.0.join("config/moonraker.conf"), conf).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_moonruster"));
        cmd.arg("-d").arg(&folder.0).stdout(Stdio::null()).stderr(std::fs::File::create(folder.0.join("stderr.txt")).unwrap()).env("TMPDIR", folder.0.join("tmp"));
        cmd.envs(env.iter().copied());
        // the Moonraker it runs in place of
        cmd.args(Some(folder.0.join("moonraker/moonraker.py")).filter(|p| p.is_file()));
        if let Some(Limit::OneCpu) = limit {
            use std::os::unix::process::CommandExt;
            // SAFETY: both calls only fill or read the set here
            unsafe {
                cmd.pre_exec(|| {
                    let mut one: libc::cpu_set_t = std::mem::zeroed();
                    libc::CPU_SET(0, &mut one);
                    match libc::sched_setaffinity(0, size_of::<libc::cpu_set_t>(), &one) {
                        0 => Ok(()),
                        _ => Err(std::io::Error::last_os_error()),
                    }
                });
            }
        } else if let Some(limit) = limit {
            let (resource, soft, hard) = match limit {
                Limit::FileSize(n) => (libc::RLIMIT_FSIZE, n, n),
                Limit::OpenFiles(n) => (libc::RLIMIT_NOFILE, n, n),
                Limit::Memory(n) => (libc::RLIMIT_DATA, n, libc::RLIM_INFINITY),
                Limit::OneCpu => unreachable!(),
            };
            use std::os::unix::process::CommandExt;
            // SAFETY: signal and setrlimit are async-signal-safe, and the limit outlives the call
            unsafe {
                cmd.pre_exec(move || {
                    let limit = libc::rlimit { rlim_cur: soft as libc::rlim_t, rlim_max: hard as libc::rlim_t };
                    libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
                    match libc::setrlimit(resource, &limit) {
                        0 => Ok(()),
                        _ => Err(std::io::Error::last_os_error()),
                    }
                });
            }
        }
        let child = spawn(&mut cmd);
        let mut srv = Server { folder, port, child };
        let limit = Instant::now() + Duration::from_secs(30);
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(srv.child.try_wait().unwrap().is_none(), "the server ended: {}", srv.log());
            assert!(Instant::now() < limit, "the server did not start: {}", srv.log());
            std::thread::sleep(Duration::from_millis(50));
        }
        srv
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.folder.0.join(rel)
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(self.path("logs/moonraker.log")).unwrap_or_default()
    }

    /// Every panic so far, in the server and in the programs it ran
    pub fn panics(&self) -> Vec<String> {
        let stderr = std::fs::read_to_string(self.path("stderr.txt")).unwrap_or_default();
        let log = self.log();
        stderr.lines().chain(log.lines()).filter(|l| l.contains("panicked at")).map(String::from).collect()
    }

    /// The longest time a request took while f ran
    pub fn slowest_answer_during(&self, f: impl FnOnce() + Send) -> Duration {
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            let t = s.spawn(|| {
                let mut slowest = Duration::ZERO;
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    let start = Instant::now();
                    assert_eq!(self.get("/server/info").status, 200);
                    slowest = slowest.max(start.elapsed());
                    std::thread::sleep(Duration::from_millis(5));
                }
                slowest
            });
            f();
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            t.join().unwrap()
        })
    }

    pub fn is_running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn memory(&self, field: &str) -> u64 {
        memory(self.pid(), field).unwrap()
    }

    pub fn request(&self, method: &str, target: &str, headers: &[(&str, &str)], body: &[u8]) -> Response {
        let mut head = format!("{method} {target} HTTP/1.1\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
        if !headers.iter().any(|(k, _)| *k == "Host") {
            head.push_str("Host: 127.0.0.1\r\n");
        }
        for (k, v) in headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
        s.write_all(head.as_bytes()).unwrap();
        // refused early, the server may stop reading: its answer still counts
        let _ = s.write_all(body);
        read_response(s)
    }

    pub fn get(&self, target: &str) -> Response {
        self.request("GET", target, &[], b"")
    }

    pub fn post(&self, target: &str, body: &Value) -> Response {
        self.request("POST", target, &[("Content-Type", "application/json")], body.to_string().as_bytes())
    }

    /// /server/files/upload of one file, with other form fields
    pub fn upload(&self, name: &str, data: &[u8], fields: &[(&str, &str)]) -> Response {
        let (ctype, body) = multipart(name, data, fields);
        self.request("POST", "/server/files/upload", &[("Content-Type", &ctype)], &body)
    }

    pub fn websocket(&self) -> WebSocket {
        let s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        let url = format!("ws://127.0.0.1:{}/websocket", self.port);
        tokio_tungstenite::tungstenite::client(url, s).unwrap().0
    }

    /// Waits until the condition holds
    pub fn until(&self, what: &str, seconds: u64, mut f: impl FnMut(&Self) -> bool) {
        let limit = Instant::now() + Duration::from_secs(seconds);
        while !f(self) {
            assert!(Instant::now() < limit, "timed out waiting: {what}\n{}", self.log());
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Ends the server as systemd does, and gives its folder back
    pub fn stop(mut self) -> Folder {
        // SAFETY: kill takes no pointers, and the child has not been waited for
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let _ = self.child.wait();
        std::mem::replace(&mut self.folder, Folder(PathBuf::from("/nonexistent/moonruster")))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let stderr = std::fs::read_to_string(self.path("stderr.txt")).unwrap_or_default();
            eprintln!("the server, port {}, ended: {:?}\n{stderr}\n{}", self.port, self.child.try_wait(), self.log());
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A field of /proc/<pid>/status in kB
pub fn memory(pid: u32, field: &str) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status.lines().find(|l| l.starts_with(field))?.split_whitespace().nth(1)?.parse().ok()
}

pub fn multipart(name: &str, data: &[u8], fields: &[(&str, &str)]) -> (String, Vec<u8>) {
    let mut body = Vec::new();
    for (k, v) in fields {
        body.extend_from_slice(format!("--XX\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").as_bytes());
    }
    body.extend_from_slice(
        format!("--XX\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\nContent-Type: application/octet-stream\r\n\r\n").as_bytes(),
    );
    body.extend_from_slice(data);
    body.extend_from_slice(b"\r\n--XX--\r\n");
    ("multipart/form-data; boundary=XX".into(), body)
}

fn read_response(s: TcpStream) -> Response {
    let mut r = BufReader::new(s);
    let mut line = String::new();
    r.read_line(&mut line).unwrap();
    let status = line.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or_else(|| panic!("no status in {line:?}"));
    let (mut length, mut chunked) = (None, false);
    loop {
        line.clear();
        r.read_line(&mut line).unwrap();
        let l = line.trim().to_lowercase();
        if l.is_empty() {
            break;
        }
        if let Some(v) = l.strip_prefix("content-length:") {
            length = v.trim().parse().ok();
        }
        chunked |= l.starts_with("transfer-encoding:") && l.contains("chunked");
    }
    let mut body = Vec::new();
    if chunked {
        loop {
            line.clear();
            r.read_line(&mut line).unwrap();
            let n = usize::from_str_radix(line.trim(), 16).unwrap();
            let mut chunk = vec![0; n + 2];
            r.read_exact(&mut chunk).unwrap();
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
    } else if let Some(n) = length {
        body = vec![0; n];
        r.read_exact(&mut body).unwrap();
    } else {
        r.read_to_end(&mut body).unwrap();
    }
    Response { status, body }
}

/// Sends a JSON-RPC request over a websocket and returns its answer
pub fn call(ws: &mut WebSocket, method: &str, params: Value) -> Value {
    ws.send(Message::text(json!({"jsonrpc": "2.0", "method": method, "params": params, "id": 7}).to_string())).unwrap();
    loop {
        if let Message::Text(t) = ws.read().unwrap() {
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["id"] == 7 {
                return v;
            }
        }
    }
}

/// Klipper's API socket, ready, answering every request
pub struct Klippy {
    clients: Arc<Mutex<Vec<UnixStream>>>,
    pub requests: Arc<Mutex<Vec<Value>>>,
}

impl Klippy {
    /// Listens in the server's folder. `answer` replaces the usual answer to a method, and {"refused": message} is an error
    pub fn listen(folder: &Path, answer: impl Fn(&str, &Value) -> Option<Value> + Send + Sync + 'static) -> Self {
        std::fs::create_dir_all(folder.join("comms")).unwrap();
        let sock = folder.join("comms/klippy.sock");
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(sock).unwrap();
        let clients: Arc<Mutex<Vec<UnixStream>>> = Default::default();
        let requests: Arc<Mutex<Vec<Value>>> = Default::default();
        let (c, r, answer) = (clients.clone(), requests.clone(), Arc::new(answer));
        std::thread::spawn(move || {
            for s in listener.incoming().flatten() {
                c.lock().unwrap().push(s.try_clone().unwrap());
                let (r, answer) = (r.clone(), answer.clone());
                std::thread::spawn(move || serve(s, r, &*answer));
            }
        });
        Klippy { clients, requests }
    }

    /// The G-code it was sent
    pub fn scripts(&self) -> Vec<String> {
        let requests = self.requests.lock().unwrap();
        requests.iter().filter(|r| r["method"] == "gcode/script").map(|r| r["params"]["script"].as_str().unwrap().to_string()).collect()
    }

    /// Sends a message to the server, as Klipper sends its updates
    pub fn send(&self, msg: &[u8]) -> bool {
        let mut data = msg.to_vec();
        data.push(3);
        let mut clients = self.clients.lock().unwrap();
        // without those of a server that ended
        clients.retain_mut(|s| s.write_all(&data).is_ok());
        !clients.is_empty()
    }

    pub fn status(&self, eventtime: f64, status: Value) -> bool {
        self.send(json!({"method": "process_status_update", "params": {"eventtime": eventtime, "status": status}}).to_string().as_bytes())
    }
}

fn serve(s: UnixStream, requests: Arc<Mutex<Vec<Value>>>, answer: &dyn Fn(&str, &Value) -> Option<Value>) {
    let mut out = s.try_clone().unwrap();
    let mut input = BufReader::new(s);
    loop {
        let mut buf = Vec::new();
        if !matches!(input.read_until(3, &mut buf), Ok(n) if n > 0) {
            return;
        }
        buf.pop();
        let req: Value = serde_json::from_slice(&buf).unwrap();
        requests.lock().unwrap().push(req.clone());
        let method = req["method"].as_str().unwrap_or("").to_string();
        let result = answer(&method, &req["params"]).unwrap_or_else(|| match method.as_str() {
            "info" => json!({"state": "ready", "state_message": "Printer is ready", "software_version": "test", "klipper_path": "/opt/klipper", "python_path": "/opt/klippy-env/bin/python"}),
            "list_endpoints" => json!({"endpoints": ["info", "gcode/script", "objects/list", "objects/query", "objects/subscribe"]}),
            "objects/list" => json!({"objects": ["webhooks", "virtual_sdcard", "print_stats", "toolhead", "display_status", "pause_resume"]}),
            "objects/query" | "objects/subscribe" => json!({"eventtime": 1.0, "status": {
                "webhooks": {"state": "ready", "state_message": "Printer is ready"},
                "print_stats": {"state": "standby", "filename": "", "total_duration": 0.0, "print_duration": 0.0, "filament_used": 0.0},
                "virtual_sdcard": {"is_active": false},
            }}),
            "gcode/script" => json!("ok"),
            _ => json!({}),
        });
        let answer = match result.get("refused") {
            Some(message) => json!({"id": req["id"], "error": {"error": "CommandError", "message": message}}),
            None => json!({"id": req["id"], "result": result}),
        };
        let mut data = answer.to_string().into_bytes();
        data.push(3);
        if out.write_all(&data).is_err() {
            return;
        }
    }
}
