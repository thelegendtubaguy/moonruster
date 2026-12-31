// What a printer's service relies on: the watchdog's reports and the check of a configuration
mod common;
use common::*;
use std::os::unix::net::UnixDatagram;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const INTERVAL: &str = "800000";

fn watchdog(folder: &Folder) -> (UnixDatagram, String) {
    let path = folder.0.join("notify");
    let socket = UnixDatagram::bind(&path).unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    (socket, path.to_string_lossy().into_owned())
}

#[test]
fn the_watchdog_hears_from_a_server_that_answers() {
    let folder = Folder::new();
    let (socket, path) = watchdog(&folder);
    let _srv = Server::start_in(folder, "", &[("NOTIFY_SOCKET", &path), ("WATCHDOG_USEC", INTERVAL)]);
    let mut report = [0; 64];
    for _ in 0..3 {
        let n = socket.recv(&mut report).unwrap();
        assert_eq!(&report[..n], b"WATCHDOG=1");
    }
}

// Its loop runs, but something else has the port, so no client reaches it
#[test]
fn the_watchdog_hears_nothing_from_a_server_without_its_port() {
    let folder = Folder::new();
    let (socket, path) = watchdog(&folder);
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let conf = folder.0.join("moonraker.conf");
    std::fs::write(&conf, format!("[server]\nhost: 127.0.0.1\nport: {}\n[machine]\nprovider: none\n", taken.local_addr().unwrap().port())).unwrap();
    let mut child = spawn(
        Command::new(env!("CARGO_BIN_EXE_moonruster"))
            .arg("-d").arg(&folder.0).arg("-c").arg(&conf)
            .envs([("NOTIFY_SOCKET", path.as_str()), ("WATCHDOG_USEC", INTERVAL)])
            .stdout(Stdio::null()).stderr(Stdio::null()),
    );
    let log = folder.0.join("logs/moonraker.log");
    std::fs::create_dir_all(folder.0.join("logs")).unwrap();
    let limit = Instant::now() + Duration::from_secs(20);
    while !std::fs::read_to_string(&log).unwrap_or_default().contains("Failed to start HTTP server") {
        assert!(Instant::now() < limit, "{}", std::fs::read_to_string(&log).unwrap_or_default());
        std::thread::sleep(Duration::from_millis(50));
    }
    socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let heard = socket.recv(&mut [0; 64]);
    assert!(child.try_wait().unwrap().is_none(), "the server ended");
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(heard.is_err(), "it reported");
}

fn unsupported(folder: &Folder, conf: &str) -> std::process::Output {
    let path = folder.0.join("moonraker.conf");
    std::fs::write(&path, conf).unwrap();
    Command::new(env!("CARGO_BIN_EXE_moonruster")).arg("--unsupported").arg(&path).output().unwrap()
}

#[test]
fn unsupported_sections_are_named_before_a_start() {
    let folder = Folder::new();
    std::fs::write(folder.0.join("more.cfg"), "[update_manager someones_plugin]\ntype: git_repo\n").unwrap();
    let found = unsupported(&folder, "[server]\n[history]\n[power lamp]\ntype: tasmota\n[notifier phone]\nurl: tgram://1/2\n[their_component]\n[include more.cfg]\n");
    assert!(found.status.success());
    assert_eq!(String::from_utf8(found.stdout).unwrap(), "notifier phone\ntheir_component\nupdate_manager someones_plugin\n");
    // nothing was started or written
    assert_eq!(std::fs::read_dir(&folder.0).unwrap().count(), 2);
    let broken = unsupported(&folder, "[server]\n[include none.cfg]\n");
    assert!(!broken.status.success());
    assert!(!broken.stderr.is_empty());
}

// ffmpeg needs far more memory than the server may have
#[test]
fn a_limit_on_the_servers_memory_is_not_for_what_it_runs() {
    use std::os::unix::fs::PermissionsExt;
    let folder = Folder::new();
    let (bin, seen) = (folder.0.join("bin"), folder.0.join("limit"));
    std::fs::create_dir_all(&bin).unwrap();
    // stands in for the program that lists the services
    std::fs::write(bin.join("systemctl"), format!("#!/bin/sh\nulimit -S -d > {0}.new\nmv {0}.new {0}\n", seen.display())).unwrap();
    std::fs::set_permissions(bin.join("systemctl"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let srv = Server::start_limited(folder, "[machine]\nprovider: systemd_cli\n", &[("PATH", &path)], Some(Limit::Memory(256 << 20)));
    srv.until("the program ran", 10, |_| seen.is_file());
    assert_eq!(std::fs::read_to_string(&seen).unwrap().trim(), "unlimited");
    let own = std::fs::read_to_string(format!("/proc/{}/limits", srv.pid())).unwrap();
    assert!(own.lines().any(|l| l.starts_with("Max data size") && l.contains("268435456")), "{own}");
}

// A service's CPUAffinity= leaves it some of the machine's processors
#[test]
fn the_machine_has_the_processors_the_server_may_not_use() {
    let online = std::fs::read_to_string("/proc/cpuinfo").unwrap().lines().filter(|l| l.starts_with("processor")).count();
    let srv = Server::start_limited(Folder::new(), "", &[], Some(Limit::OneCpu));
    let own = std::fs::read_to_string(format!("/proc/{}/status", srv.pid())).unwrap();
    assert!(own.lines().any(|l| l.split_whitespace().eq(["Cpus_allowed_list:", "0"])), "{own}");
    assert_eq!(srv.get("/machine/system_info").result()["system_info"]["cpu_info"]["cpu_count"], online);
}
