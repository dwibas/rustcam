//! Connect to an iPhone over USB (through Apple's usbmux service) and report
//! what the stream looks like — the USB counterpart of `tools/probe`.
//!
//! ```text
//! cargo run -p dcam-proto --example ios_usb -- 4747
//! ```
//!
//! Requires: iPhone plugged in, unlocked, DroidCam running on it, and the Apple
//! Mobile Device Service installed (usbmux listening on 127.0.0.1:27015).

use std::time::{Duration, Instant};

use dcam_proto::{Event, StreamConfig, Transport, VideoClient};

fn main() {
    let port: u16 = std::env::args()
        .nth(1)
        .and_then(|v| v.parse().ok())
        .unwrap_or(dcam_proto::DEFAULT_PORT);
    let frames_wanted: u64 = std::env::args()
        .nth(2)
        .and_then(|v| v.parse().ok())
        .unwrap_or(60);

    if !dcam_proto::usb::available() {
        eprintln!("usbmux is not running on 127.0.0.1:27015 - is the iPhone plugged in");
        eprintln!("and the Apple Mobile Device Service installed?");
        std::process::exit(2);
    }

    let cfg = StreamConfig {
        host: "usb".into(),
        port,
        width: 1280,
        height: 720,
        transport: Transport::IosUsb,
        ..Default::default()
    };
    println!("ios_usb: tunnelling to phone:{port} via usbmux");

    let mut client = VideoClient::spawn(cfg);
    let events = client.take_events();
    let stream_frames = client.frames().clone();

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut seen: u64 = 0;
    let mut got = 0u64;
    let mut bytes = 0u64;
    let start = Instant::now();
    let mut connected = false;

    while got < frames_wanted && Instant::now() < deadline {
        while let Ok(ev) = events.try_recv() {
            match ev {
                Event::Connecting { attempt, target } => {
                    println!("connecting to {target} (attempt {})", attempt + 1)
                }
                Event::Connected(hs) => {
                    connected = true;
                    println!(
                        "connected: {}x{} (handshake tail {:02x?})",
                        hs.width,
                        hs.height,
                        hs.tail()
                    );
                }
                Event::Lost(e) => println!("lost: {e}"),
                Event::Stopped => break,
            }
        }
        if let Some((version, frame)) = stream_frames.take_newer(seen, Duration::from_millis(200)) {
            seen = version;
            if frame.data.len() >= 2 && frame.data[0] == 0xFF && frame.data[1] == 0xD8 {
                got += 1;
                bytes += frame.data.len() as u64;
            }
        }
    }
    client.stop();

    let elapsed = start.elapsed().as_secs_f32();
    if !connected || got == 0 {
        eprintln!("ios_usb: no frames received over USB");
        std::process::exit(1);
    }
    println!(
        "frames: {got}, {:.2} fps, {:.2} Mbit/s over USB",
        got as f32 / elapsed,
        (bytes as f32 * 8.0 / 1_000_000.0) / elapsed
    );
}
