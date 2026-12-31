// More clients than there are file handles
mod common;
use common::*;
use std::time::Duration;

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
