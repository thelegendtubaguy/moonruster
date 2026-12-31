// systemd's watchdog (WatchdogSec= or WATCHDOG_USEC=): systemd ends a server
// that stops reporting. It reports only while it answers its own requests, on
// its own loop, so one that hangs or never got its port is ended too

use crate::server::{spawn, Server};
use std::rc::Rc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Reports four times in each interval systemd asks for, when it asks
pub fn start(srv: &Rc<Server>) {
    let Some(socket) = std::env::var_os("NOTIFY_SOCKET") else { return };
    let Some(usec) = std::env::var("WATCHDOG_USEC").ok().and_then(|v| v.parse::<u64>().ok()).filter(|v| *v > 0) else { return };
    let every = Duration::from_micros(usec) / 4;
    let srv = Rc::downgrade(srv);
    spawn(async move {
        loop {
            tokio::time::sleep(every).await;
            let Some(address) = srv.upgrade().map(|s| (own_address(&s.host.borrow()), s.port.get() as u16)) else { return };
            if matches!(tokio::time::timeout(every, answers(address)).await, Ok(Ok(true))) {
                let report = std::os::unix::net::UnixDatagram::unbound().and_then(|s| s.send_to(b"WATCHDOG=1", &socket));
                if let Err(e) = report {
                    log::warn!("Unable to report to systemd's watchdog: {e}");
                }
            }
        }
    });
}

fn own_address(host: &str) -> String {
    match host.to_lowercase().as_str() {
        "" | "all" | "0.0.0.0" => "127.0.0.1".into(),
        "::" => "::1".into(),
        _ => host.into(),
    }
}

/// Any answer but a server error counts: a login may be needed
async fn answers(address: (String, u16)) -> std::io::Result<bool> {
    let mut s = tokio::net::TcpStream::connect((address.0.as_str(), address.1)).await?;
    s.write_all(b"GET /server/info HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").await?;
    let mut answer = Vec::new();
    s.read_to_end(&mut answer).await?;
    Ok(answer.starts_with(b"HTTP/1.1 ") && answer[9] != b'5')
}
