//! Battery poller.
//!
//! The phone answers `GET /battery HTTP/1.0\r\n\r\n` on the stream port with a
//! plain HTTP response whose body is the percentage. The official client keeps
//! a dedicated socket and polls every 30 seconds; so do we.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::protocol::{battery_request, parse_battery};

pub struct BatteryPoller {
    rx: Receiver<Option<u8>>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl BatteryPoller {
    pub fn spawn(host: String, port: u16, interval: Duration) -> Self {
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let join = {
            let stop = stop.clone();
            thread::Builder::new()
                .name("dcam-battery".into())
                .spawn(move || run(host, port, interval, tx, stop))
                .expect("spawn battery thread")
        };
        Self {
            rx,
            stop,
            join: Some(join),
        }
    }

    pub fn poll(&self) -> Option<u8> {
        let mut last = None;
        while let Ok(v) = self.rx.try_recv() {
            last = v;
        }
        last
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.join.take() {
            let _ = h.join();
        }
    }
}

impl Drop for BatteryPoller {
    fn drop(&mut self) {
        self.stop();
    }
}

fn query(host: &str, port: u16) -> Option<u8> {
    let target = if host.contains(':') && !host.starts_with('[') {
        host.to_string()
    } else {
        format!("{host}:{port}")
    };
    let addr = target.to_socket_addrs().ok()?.next()?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .ok()?;
    stream.write_all(battery_request().as_bytes()).ok()?;
    let mut buf = [0u8; 512];
    let mut total = 0usize;
    loop {
        match stream.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => {
                total += n;
                if parse_battery(&buf[..total]).is_some() || total == buf.len() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    parse_battery(&buf[..total])
}

fn run(host: String, port: u16, interval: Duration, tx: Sender<Option<u8>>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Relaxed) {
        let value = query(&host, port);
        if tx.send(value).is_err() {
            return;
        }
        let mut slept = Duration::ZERO;
        while slept < interval && !stop.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(100));
            slept += Duration::from_millis(100);
        }
    }
}
