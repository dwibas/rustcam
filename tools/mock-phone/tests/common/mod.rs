//! Shared integration-test harness: runs a real `mock_phone::serve` on an
//! ephemeral port and offers minimal raw-socket helpers.
//!
//! `tests/common/mod.rs` is compiled into each integration test binary
//! (`loopback.rs`, `faults.rs`, `client_robustness.rs`).

#![allow(dead_code)]

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use mock_phone::{Config, Stats};

pub struct Harness {
    pub addr: SocketAddr,
    pub stats: Arc<Stats>,
    pub stop: Arc<AtomicBool>,
    pub server: Option<JoinHandle<()>>,
}

impl Harness {
    pub fn start(config: Config) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local_addr");
        let stats = Arc::new(Stats::new());
        let stop = Arc::new(AtomicBool::new(false));

        let server = {
            let stats = stats.clone();
            let stop = stop.clone();
            let config = Arc::new(config);
            thread::spawn(move || mock_phone::serve(listener, config, stats, stop).expect("serve"))
        };

        Self {
            addr,
            stats,
            stop,
            server: Some(server),
        }
    }

    pub fn connect(&self) -> TcpStream {
        let stream = TcpStream::connect_timeout(&self.addr, Duration::from_secs(3))
            .expect("connect to mock phone");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .expect("write timeout");
        stream
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(server) = self.server.take() {
            server.join().expect("mock phone server thread");
        }
    }
}

/// Open a video stream and return the connected socket + parsed handshake.
pub fn open_video(harness: &Harness, width: u32, height: u32) -> (TcpStream, [u8; 9]) {
    let mut stream = harness.connect();
    stream
        .write_all(format!("CMD /v3/video/jpg/{width}x{height}").as_bytes())
        .expect("write video request");
    let mut handshake = [0u8; 9];
    stream.read_exact(&mut handshake).expect("read handshake");
    (stream, handshake)
}

/// Read exactly one `<u32le len><jpeg>` frame.
pub fn read_frame(stream: &mut TcpStream) -> Vec<u8> {
    let mut header = [0u8; 4];
    stream.read_exact(&mut header).expect("read frame header");
    let len = u32::from_le_bytes(header) as usize;
    assert!(len > 2, "empty frame (len {len})");
    let mut jpeg = vec![0u8; len];
    stream.read_exact(&mut jpeg).expect("read frame payload");
    jpeg
}

/// Read one frame, returning the io error instead of panicking.
pub fn try_read_frame(stream: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut header = [0u8; 4];
    stream.read_exact(&mut header)?;
    let len = u32::from_le_bytes(header) as usize;
    let mut jpeg = vec![0u8; len];
    stream.read_exact(&mut jpeg)?;
    Ok(jpeg)
}

/// Is the JPEG decodable by a reference decoder? Garbage injection must make
/// this return false.
pub fn decodable(jpeg: &[u8]) -> bool {
    image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg).is_ok()
}
