//! Client-robustness experiments against controlled byte streams.
//!
//! These tests probe `dcam-proto`'s reader loop from the outside (the crate is
//! read-only for this task): partial length prefixes, a corrupt length prefix
//! forcing a reconnect, the recycle-buffer handoff, and stop responsiveness
//! while a connection is stalled. They are audit evidence, not tests of
//! `mock-phone` itself.

mod common;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use common::Harness;
use mock_phone::pattern::{Pattern, Renderer};
use mock_phone::{encode_jpeg, frame_message, handshake_bytes, FaultSpec};

fn small_jpeg(width: u32, height: u32) -> Vec<u8> {
    let renderer = Renderer::new(width, height, Pattern::Bars, 4);
    encode_jpeg(&renderer.render(0, 1), 50).expect("encode test JPEG")
}

fn read_request(stream: &mut std::net::TcpStream) {
    // The client writes one small request; a short read is enough, we only need
    // to consume it so the socket doesn't back up.
    let mut request = [0u8; 64];
    let _ = stream.read(&mut request);
}

fn wait_for_handshake(
    events: &std::sync::mpsc::Receiver<dcam_proto::Event>,
    reason: &str,
) -> dcam_proto::Handshake {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        match events.recv_timeout(Duration::from_millis(100)) {
            Ok(dcam_proto::Event::Connected(handshake)) => return handshake,
            Ok(dcam_proto::Event::Lost(reason)) => panic!("{reason}: client lost: {reason}"),
            Ok(dcam_proto::Event::Stopped) => panic!("{reason}: client stopped"),
            Ok(dcam_proto::Event::Connecting { .. }) => {}
            Err(_) => {}
        }
    }
    panic!("{reason}: no handshake within 5 s");
}

fn take_frame(
    frames: &dcam_proto::Latest<dcam_proto::Frame>,
    seen: &mut u64,
    timeout: Duration,
) -> Option<dcam_proto::Frame> {
    if let Some((version, frame)) = frames.take_newer(*seen, timeout) {
        *seen = version;
        Some(frame)
    } else {
        None
    }
}

#[test]
fn fragmented_length_prefix_is_reassembled() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let jpeg = small_jpeg(64, 48);
    let message = frame_message(&jpeg).expect("frame message");

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");
        read_request(&mut stream);
        stream
            .write_all(&handshake_bytes(64, 48))
            .expect("handshake");
        // Split the 4-byte length prefix across two writes, then send the JPEG
        // separately. Every gap is well below the client's 100 ms read timeout,
        // so the accumulator has to reassemble a partial prefix.
        stream.write_all(&message[..2]).expect("prefix part 1");
        stream.flush().expect("flush");
        thread::sleep(Duration::from_millis(30));
        stream.write_all(&message[2..4]).expect("prefix part 2");
        stream.flush().expect("flush");
        thread::sleep(Duration::from_millis(30));
        stream.write_all(&message[4..]).expect("payload");
        stream.flush().expect("flush");
        thread::sleep(Duration::from_millis(300));
    });

    let config = dcam_proto::StreamConfig {
        host: "127.0.0.1".to_string(),
        port: addr.port(),
        width: 64,
        height: 48,
        connect_timeout: Duration::from_secs(2),
        handshake_timeout: Duration::from_secs(5),
        transport: dcam_proto::Transport::Tcp,
        read_timeout: Duration::from_millis(100),
        retry: false,
    };
    let mut client = dcam_proto::VideoClient::spawn(config);
    let events = client.take_events();
    let frames = client.frames().clone();
    let _handshake = wait_for_handshake(&events, "fragmented prefix");
    let mut seen = 0u64;
    let frame = take_frame(&frames, &mut seen, Duration::from_secs(2))
        .expect("client should reassemble the fragmented frame");
    assert_eq!(frame.data, jpeg, "reassembled payload must match exactly");
    assert_eq!(frame.seq, 1);
    client.stop();
    server.join().expect("server thread");
}

#[test]
fn corrupt_length_prefix_reports_lost_and_reconnects() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let jpeg = small_jpeg(64, 48);
    let message = frame_message(&jpeg).expect("frame message");

    let server = thread::spawn(move || {
        // Connection #1: valid handshake, then a zero length prefix (the client
        // treats this as a corrupt stream and drops the session).
        let (mut first, _) = listener.accept().expect("accept #1");
        first
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");
        read_request(&mut first);
        first
            .write_all(&handshake_bytes(64, 48))
            .expect("handshake #1");
        first.write_all(&0u32.to_le_bytes()).expect("bad length");
        thread::sleep(Duration::from_millis(150));

        // Connection #2 (the client's retry): valid stream again.
        let (mut second, _) = listener.accept().expect("accept #2");
        second
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");
        read_request(&mut second);
        second
            .write_all(&handshake_bytes(64, 48))
            .expect("handshake #2");
        for _ in 0..30 {
            if second.write_all(&message).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
    });

    let config = dcam_proto::StreamConfig {
        host: "127.0.0.1".to_string(),
        port: addr.port(),
        width: 64,
        height: 48,
        connect_timeout: Duration::from_secs(2),
        handshake_timeout: Duration::from_secs(5),
        transport: dcam_proto::Transport::Tcp,
        read_timeout: Duration::from_millis(100),
        retry: true,
    };
    let mut client = dcam_proto::VideoClient::spawn(config);
    let events = client.take_events();
    let frames = client.frames().clone();

    let _first = wait_for_handshake(&events, "first connection");
    // Expect Lost (corrupt framing) followed by a second Connected.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut lost_reason = None;
    let mut reconnected = false;
    while Instant::now() < deadline {
        match events.recv_timeout(Duration::from_millis(100)) {
            Ok(dcam_proto::Event::Lost(reason)) => lost_reason = Some(reason),
            Ok(dcam_proto::Event::Connected(_)) => {
                reconnected = true;
                break;
            }
            Ok(dcam_proto::Event::Connecting { .. }) => {}
            Ok(dcam_proto::Event::Stopped) => break,
            Err(_) => {}
        }
    }
    assert!(
        lost_reason.is_some(),
        "client must report the corrupt stream as Lost"
    );
    assert!(
        reconnected,
        "client must reconnect after the corrupt stream"
    );
    assert!(
        client.stats().bad_frames.load(Ordering::Relaxed) >= 1,
        "the corrupt length prefix should be counted in bad_frames"
    );

    let mut seen = 0u64;
    let frame = take_frame(&frames, &mut seen, Duration::from_secs(2))
        .expect("client should receive frames after reconnecting");
    assert_eq!(&frame.data[..2], [0xFF, 0xD8]);
    client.stop();
    server.join().expect("server thread");
}

#[test]
fn recycle_buffer_handoff_is_safe() {
    let harness = Harness::start(mock_phone::Config {
        max_width: 160,
        max_height: 120,
        fps: 240,
        quality: 50,
        cache_frames: 6,
        ..mock_phone::Config::default()
    });
    let config = dcam_proto::StreamConfig {
        host: "127.0.0.1".to_string(),
        port: harness.addr.port(),
        width: 160,
        height: 120,
        connect_timeout: Duration::from_secs(2),
        handshake_timeout: Duration::from_secs(5),
        transport: dcam_proto::Transport::Tcp,
        read_timeout: Duration::from_millis(20),
        retry: false,
    };
    let mut client = dcam_proto::VideoClient::spawn(config);
    let events = client.take_events();
    let frames = client.frames().clone();
    let _handshake = wait_for_handshake(&events, "recycle");
    let recycle = client.recycle();

    let mut seen = 0u64;
    let mut received = 0u64;
    let deadline = Instant::now() + Duration::from_secs(5);
    while received < 80 && Instant::now() < deadline {
        if let Some((version, frame)) = frames.take_newer(seen, Duration::from_millis(500)) {
            seen = version;
            received += 1;
            assert_eq!(&frame.data[..2], [0xFF, 0xD8]);
            // Hand the compressed buffer back, as the documented API expects.
            let data = frame.data;
            let _ = recycle.send(data);
        }
    }
    assert_eq!(
        received, 80,
        "stream should continue while recycling buffers"
    );
    assert!(
        client.stats().frames.load(Ordering::Relaxed) >= 80,
        "reader must keep publishing after buffer recycling"
    );
    client.stop();
}

#[test]
fn client_stop_is_prompt_while_the_stream_stalls() {
    let harness = Harness::start(mock_phone::Config {
        max_width: 160,
        max_height: 120,
        fps: 240,
        quality: 50,
        cache_frames: 6,
        fault: FaultSpec {
            stall_after: Some(3),
            stall_ms: 5_000,
            ..FaultSpec::default()
        },
        ..mock_phone::Config::default()
    });
    let config = dcam_proto::StreamConfig {
        host: "127.0.0.1".to_string(),
        port: harness.addr.port(),
        width: 160,
        height: 120,
        connect_timeout: Duration::from_secs(2),
        handshake_timeout: Duration::from_secs(5),
        transport: dcam_proto::Transport::Tcp,
        read_timeout: Duration::from_millis(100),
        retry: false,
    };
    let mut client = dcam_proto::VideoClient::spawn(config);
    let events = client.take_events();
    let frames = client.frames().clone();
    let _handshake = wait_for_handshake(&events, "stop-latency");

    let mut seen = 0u64;
    let mut received = 0u64;
    let deadline = Instant::now() + Duration::from_secs(3);
    while received < 2 && Instant::now() < deadline {
        if let Some((version, _frame)) = frames.take_newer(seen, Duration::from_millis(100)) {
            seen = version;
            received += 1;
        }
    }
    assert!(
        received >= 1,
        "expected a couple of frames before the stall"
    );
    // Now the server is sleeping in its 5 s stall; stop() must not wait for it.
    thread::sleep(Duration::from_millis(100));
    let started = Instant::now();
    client.stop();
    let stop_latency = started.elapsed();
    assert!(
        stop_latency < Duration::from_secs(1),
        "stop() took {stop_latency:?} while blocked in a read (should be ~read_timeout)"
    );
}
