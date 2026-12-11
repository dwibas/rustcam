//! Integration tests for the fault-injection modes used by the reconnect
//! stress test: RST drops, mid-stream stalls, slow handshakes, garbage JPEGs
//! and the per-connection `--fault-plan` sequence.

mod common;

use std::io::{self, Read, Write};
use std::thread;
use std::time::{Duration, Instant};

use common::{decodable, open_video, read_frame, try_read_frame, Harness};
use mock_phone::{FaultSpec, GARBAGE_EVERY};

fn fast_config(fault: FaultSpec) -> mock_phone::Config {
    mock_phone::Config {
        max_width: 160,
        max_height: 120,
        fps: 240,
        quality: 50,
        cache_frames: 6,
        fault,
        ..mock_phone::Config::default()
    }
}

#[test]
fn drop_after_closes_with_rst_and_server_keeps_listening() {
    let harness = Harness::start(fast_config(FaultSpec {
        drop_after: Some(5),
        ..FaultSpec::default()
    }));

    // First connection: handshake, exactly 5 frames, then a hard reset.
    let (mut stream, handshake) = open_video(&harness, 160, 120);
    assert_eq!(&handshake[0..2], &160u16.to_be_bytes());
    for _ in 0..5 {
        read_frame(&mut stream);
    }
    let mut byte = [0u8; 1];
    match stream.read(&mut byte) {
        Ok(0) => panic!("server closed with FIN, expected an RST (SO_LINGER=0)"),
        Ok(n) => panic!("unexpected {n} bytes after the injected drop"),
        Err(e) => assert!(
            matches!(
                e.kind(),
                io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
            ),
            "expected a connection reset, got {e:?}"
        ),
    }

    // The server must still accept new connections after the RST.
    let (mut stream, _) = open_video(&harness, 160, 120);
    read_frame(&mut stream);
    assert_eq!(
        harness
            .stats
            .connections
            .load(std::sync::atomic::Ordering::Relaxed),
        2
    );
}

#[test]
fn stall_after_pauses_the_stream_then_resumes() {
    let stall_ms = 400;
    let harness = Harness::start(fast_config(FaultSpec {
        stall_after: Some(5),
        stall_ms,
        ..FaultSpec::default()
    }));

    let (mut stream, _) = open_video(&harness, 160, 120);
    for _ in 0..5 {
        read_frame(&mut stream);
    }

    let started = Instant::now();
    read_frame(&mut stream);
    let paused = started.elapsed();
    assert!(
        paused >= Duration::from_millis(stall_ms - 100),
        "expected a ~{stall_ms} ms stall, only {paused:?} passed"
    );

    // And the stream continues normally afterwards.
    for _ in 0..3 {
        read_frame(&mut stream);
    }
}

#[test]
fn slow_start_delays_the_handshake() {
    let delay = 300;
    let harness = Harness::start(fast_config(FaultSpec {
        slow_start_ms: delay,
        ..FaultSpec::default()
    }));

    let mut stream = harness.connect();
    stream
        .write_all(b"CMD /v3/video/jpg/160x120")
        .expect("write video request");
    let started = Instant::now();
    let mut handshake = [0u8; 9];
    stream.read_exact(&mut handshake).expect("read handshake");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(delay - 100),
        "expected a ~{delay} ms slow start, got {elapsed:?}"
    );
    read_frame(&mut stream);
}

#[test]
fn garbage_frames_are_interleaved_and_stream_continues() {
    let harness = Harness::start(fast_config(FaultSpec {
        garbage_frames: 3,
        ..FaultSpec::default()
    }));

    let (mut stream, _) = open_video(&harness, 160, 120);
    let mut undecodable = 0usize;
    let mut decodable_count = 0usize;
    // Garbage is injected on wire frames GARBAGE_EVERY, 2*GARBAGE_EVERY and
    // 3*GARBAGE_EVERY, so 20 frames cover all three injections.
    for _ in 0..20 {
        let frame = read_frame(&mut stream);
        if decodable(&frame) {
            decodable_count += 1;
        } else {
            undecodable += 1;
        }
    }
    assert_eq!(undecodable, 3, "expected 3 corrupt frames in 20");
    assert!(
        decodable_count >= 17,
        "stream should keep sending real frames around garbage (got {decodable_count})"
    );
    // The stream is still healthy after the garbage.
    read_frame(&mut stream);
}

#[test]
fn fault_plan_advances_per_video_connection_but_not_on_battery() {
    let slow_ms = 300;
    let harness = Harness::start(mock_phone::Config {
        fault_plan: vec![
            FaultSpec {
                drop_after: Some(3),
                ..FaultSpec::default()
            },
            FaultSpec {
                slow_start_ms: slow_ms,
                ..FaultSpec::default()
            },
            FaultSpec::default(),
        ],
        max_width: 160,
        max_height: 120,
        fps: 240,
        quality: 50,
        cache_frames: 6,
        ..mock_phone::Config::default()
    });

    // Video connection #1: plan entry [drop:3] -> RST after 3 frames.
    let (mut stream, _) = open_video(&harness, 160, 120);
    for _ in 0..3 {
        read_frame(&mut stream);
    }
    let mut byte = [0u8; 1];
    assert!(stream.read(&mut byte).is_err(), "entry #1 should RST");

    // A battery probe in between must NOT consume a plan entry.
    {
        let mut battery = harness.connect();
        battery
            .write_all(b"GET /battery HTTP/1.0\r\n\r\n")
            .expect("battery request");
        let mut response = Vec::new();
        battery
            .read_to_end(&mut response)
            .expect("battery response");
        assert_eq!(dcam_proto::protocol::parse_battery(&response), Some(87));
    }

    // Video connection #2: plan entry [slow:300] -> slow handshake.
    let mut stream = harness.connect();
    stream
        .write_all(b"CMD /v3/video/jpg/160x120")
        .expect("write video request");
    let started = Instant::now();
    let mut handshake = [0u8; 9];
    stream.read_exact(&mut handshake).expect("read handshake");
    assert!(
        started.elapsed() >= Duration::from_millis(slow_ms - 100),
        "battery probe shifted the fault plan: handshake took {:?}",
        started.elapsed()
    );
    read_frame(&mut stream);

    // Video connection #3: plan entry [none] -> fast handshake.
    let (mut stream, _) = open_video(&harness, 160, 120);
    read_frame(&mut stream);
    let _ = try_read_frame(&mut stream);
}

#[test]
fn fault_spec_parse_and_config_validation() {
    let spec = FaultSpec::parse("stall:20:900+drop:80").expect("parse");
    assert_eq!(spec.stall_after, Some(20));
    assert_eq!(spec.stall_ms, 900);
    assert_eq!(spec.drop_after, Some(80));
    assert_eq!(FaultSpec::parse("none").unwrap(), FaultSpec::default());

    let plan = mock_phone::parse_fault_plan("drop:40,none").expect("plan");
    assert_eq!(plan.len(), 2);
    assert_eq!(plan[0].drop_after, Some(40));

    assert!(FaultSpec::parse("drop:notanumber").is_err());
    assert!(FaultSpec::parse("stall:5:0").is_err());
    assert!(FaultSpec::parse("nonsense").is_err());
    assert!(mock_phone::parse_fault_plan("drop:1,,none").is_err());

    // A stall trigger without a duration must be rejected.
    let cfg = mock_phone::Config {
        fault: FaultSpec {
            stall_after: Some(10),
            stall_ms: 0,
            ..FaultSpec::default()
        },
        ..mock_phone::Config::default()
    };
    assert!(cfg.validate().is_err());

    // GARBAGE_EVERY is exposed for tests/tools that reason about injection points.
    assert!(GARBAGE_EVERY >= 2);
}

#[test]
fn concurrent_streams_with_faults_do_not_interfere() {
    // Two clients on a plan-less "drop every connection" server: both get
    // exactly the injected number of frames and then a reset.
    let harness = Harness::start(fast_config(FaultSpec {
        drop_after: Some(4),
        ..FaultSpec::default()
    }));
    let addr = harness.addr;
    let mut threads = Vec::new();
    for _ in 0..2 {
        threads.push(thread::spawn(move || {
            let mut stream = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(3))
                .expect("connect");
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .expect("timeout");
            stream
                .write_all(b"CMD /v3/video/jpg/160x120")
                .expect("request");
            let mut handshake = [0u8; 9];
            stream.read_exact(&mut handshake).expect("handshake");
            let mut frames = 0;
            let mut header = [0u8; 4];
            loop {
                if stream.read_exact(&mut header).is_err() {
                    break;
                }
                let len = u32::from_le_bytes(header) as usize;
                let mut payload = vec![0u8; len];
                if stream.read_exact(&mut payload).is_err() {
                    break;
                }
                frames += 1;
            }
            assert_eq!(frames, 4, "each connection gets exactly drop_after frames");
        }));
    }
    for handle in threads {
        handle.join().expect("client thread");
    }
}
