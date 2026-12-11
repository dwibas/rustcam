//! End-to-end loopback tests: start the fake phone on an ephemeral port and
//! talk to it with raw sockets and with the real `dcam-proto` client.

mod common;

use std::io::{Read, Write};
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use common::{read_frame, Harness};
use mock_phone::{Config, Pattern};

#[test]
fn raw_wire_protocol_round_trip() {
    let harness = Harness::start(Config {
        max_width: 320,
        max_height: 240,
        fps: 120,
        quality: 50,
        max_frames: 24,
        pattern: Pattern::Counter,
        cache_frames: 8,
        battery: 87,
        ..Config::default()
    });

    // ---- battery on its own connection -----------------------------------
    {
        let mut stream = harness.connect();
        stream
            .write_all(b"GET /battery HTTP/1.0\r\n\r\n")
            .expect("write battery request");
        let mut response = Vec::new();
        stream
            .read_to_end(&mut response)
            .expect("read battery response");
        assert_eq!(
            dcam_proto::protocol::parse_battery(&response),
            Some(87),
            "unexpected battery response: {:?}",
            String::from_utf8_lossy(&response)
        );
    }

    // ---- video stream ----------------------------------------------------
    let mut stream = harness.connect();
    stream
        .write_all(b"CMD /v3/video/jpg/320x240")
        .expect("write video request");

    let mut handshake = [0u8; 9];
    stream
        .read_exact(&mut handshake)
        .expect("read video handshake");
    let handshake = dcam_proto::protocol::Handshake::parse(handshake);
    assert_eq!((handshake.width, handshake.height), (320, 240));
    assert_eq!(handshake.tail(), [0; 5], "trailer must be five zero bytes");

    // Interleave control commands with frames, like dcam-proto does.
    stream.write_all(b"CMD /v1/ctl?6").expect("write zoom-in");
    stream
        .write_all(b"CMD /v1/ctl?3=daylight")
        .expect("write white balance");

    let mut sizes = Vec::new();
    for index in 0..24 {
        let jpeg = read_frame(&mut stream);
        sizes.push(jpeg.len());
        assert!(
            jpeg.len() < 320 * 240 * 3,
            "frame {index} exceeds the protocol cap"
        );
    }
    assert!(
        sizes.iter().any(|&size| size != sizes[0]),
        "at least one frame should differ in size (animation should be visible), sizes: {sizes:?}"
    );

    // After --frames the server closes the connection.
    let mut tail = [0u8; 1];
    let read = stream.read(&mut tail).expect("read after frame limit");
    assert_eq!(read, 0, "stream should be closed after the frame limit");

    // The control commands must have been seen and logged (stats counter).
    let deadline = Instant::now() + Duration::from_secs(2);
    while harness.stats.ctl_requests.load(Ordering::Relaxed) < 2 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(harness.stats.ctl_requests.load(Ordering::Relaxed), 2);
    assert_eq!(harness.stats.battery_requests.load(Ordering::Relaxed), 1);
    assert_eq!(harness.stats.frames.load(Ordering::Relaxed), 24);
}

#[test]
fn real_client_sees_handshake_and_frames() {
    let harness = Harness::start(Config {
        max_width: 320,
        max_height: 240,
        fps: 120,
        quality: 50,
        max_frames: 0,
        pattern: Pattern::Bars,
        cache_frames: 8,
        ..Config::default()
    });

    let config = dcam_proto::StreamConfig {
        host: "127.0.0.1".to_string(),
        port: harness.addr.port(),
        width: 320,
        height: 240,
        connect_timeout: Duration::from_secs(2),
        handshake_timeout: Duration::from_secs(5),
        transport: dcam_proto::Transport::Tcp,
        read_timeout: Duration::from_millis(20),
        retry: false,
    };
    let client = dcam_proto::VideoClient::spawn(config);

    let mut handshake = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        match client.events().recv_timeout(Duration::from_millis(100)) {
            Ok(dcam_proto::Event::Connected(received)) => {
                handshake = Some(received);
                break;
            }
            Ok(dcam_proto::Event::Lost(reason)) => panic!("client lost connection: {reason}"),
            Ok(dcam_proto::Event::Stopped) => break,
            Ok(dcam_proto::Event::Connecting { .. }) => {}
            Err(_) => {}
        }
    }
    let handshake = handshake.expect("client should receive the handshake");
    assert_eq!((handshake.width, handshake.height), (320, 240));

    let frames = client.frames().clone();
    let mut seen = 0u64;
    let mut received = 0u64;
    let mut bytes = 0usize;
    let deadline = Instant::now() + Duration::from_secs(5);
    while received < 60 && Instant::now() < deadline {
        if let Some((version, frame)) = frames.take_newer(seen, Duration::from_millis(500)) {
            seen = version;
            received += 1;
            bytes += frame.len();
            assert_eq!(&frame.data[..2], [0xFF, 0xD8]);
        }
    }
    assert_eq!(received, 60, "client should receive 60 frames");
    assert!(bytes > 0);
    assert!(client.stats().frames.load(Ordering::Relaxed) >= 60);
    assert_eq!(client.stats().reconnects.load(Ordering::Relaxed), 0);
}

#[test]
fn server_shuts_down_cleanly_on_stop() {
    let mut harness = Harness::start(Config {
        max_width: 160,
        max_height: 120,
        fps: 240,
        quality: 50,
        cache_frames: 4,
        ..Config::default()
    });
    let mut stream = harness.connect();
    stream
        .write_all(b"CMD /v3/video/jpg/160x120")
        .expect("write video request");
    let mut handshake = [0u8; 9];
    stream
        .read_exact(&mut handshake)
        .expect("read video handshake");
    let _ = read_frame(&mut stream);
    drop(stream);

    let started = Instant::now();
    harness.stop.store(true, Ordering::Relaxed);
    let server = harness.server.take().expect("server handle");
    server.join().expect("server thread joins cleanly");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "server took too long to shut down: {:?}",
        started.elapsed()
    );
    assert_eq!(harness.stats.active.load(Ordering::Relaxed), 0);
}
