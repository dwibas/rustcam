//! Attaches to the RustCam shared-memory frame channel (in another process is
//! the point) and validates every frame it receives.
//!
//! Usage:
//!
//! ```text
//! cargo run -p dcam-shm --example consumer -- [frames] [timeout_ms]
//! ```
//!
//! It retries `Consumer::open()` until a producer appears (so it can be started
//! before or after the producer), waits on the frame-ready event, and checks
//! each frame against the pattern written by `example producer`: sequence
//! number in the first eight bytes, `seq as u8` elsewhere. Producer restarts
//! (sequence number regression) are detected and reported. Exit codes:
//! `0` = all frames valid, `1` = validation mismatch, `2` = no producer.

use std::thread;
use std::time::{Duration, Instant};

use dcam_shm::Consumer;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let want_frames: u64 = args.first().and_then(|arg| arg.parse().ok()).unwrap_or(120);
    let timeout_ms: u64 = args
        .get(1)
        .and_then(|arg| arg.parse().ok())
        .unwrap_or(20_000);

    let attach_deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut consumer = loop {
        match Consumer::open() {
            Ok(consumer) => break consumer,
            Err(err) => {
                if Instant::now() >= attach_deadline {
                    println!("consumer: no producer appeared within {timeout_ms} ms ({err})");
                    std::process::exit(2);
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
    };

    let header = consumer.header();
    println!(
        "consumer: attached {}x{} stride={} frame_bytes={}",
        header.width,
        header.height,
        header.stride,
        consumer.frame_bytes()
    );

    let mut frame = vec![0u8; consumer.frame_bytes()];
    let mut delivered = 0u64;
    let mut last_seq = 0u64;
    let mut last_ts = 0u64;
    let mut restarts = 0u32;
    let mut mismatches = 0u64;
    let mut current_width = header.width;
    let mut current_height = header.height;

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let started = Instant::now();

    while delivered < want_frames && Instant::now() < deadline {
        if !consumer.wait(100) {
            continue;
        }
        let Some(info) = consumer.read_latest(&mut frame) else {
            continue;
        };

        // A restarted producer carries the frame counter forward, but its
        // producer clock starts over: a timestamp regression is a restart, and a
        // sequence regression is the fallback for a restart that lost the
        // counter (crash during initialisation).
        let restarted = info.seq <= last_seq || info.ts_ms < last_ts;
        if restarted {
            restarts += 1;
            println!(
                "consumer: producer restart detected (seq {last_seq} -> {}, ts {} -> {})",
                info.seq, last_ts, info.ts_ms
            );
        }

        if info.width != current_width || info.height != current_height {
            println!(
                "consumer: geometry changed {}x{} -> {}x{}",
                current_width, current_height, info.width, info.height
            );
            current_width = info.width;
            current_height = info.height;
        }

        // Validate the frame pattern and metadata.
        let expected_fill = (info.seq & 0xFF) as u8;
        let frame_len = info.frame_bytes();
        let metadata_ok = info.width > 0
            && info.height > 0
            && info.stride == info.width * 4
            && (info.height as usize)
                .checked_mul(info.stride as usize)
                .is_some_and(|bytes| bytes == frame_len)
            && frame.len() >= frame_len
            && frame_len > 8;

        if !metadata_ok {
            mismatches += 1;
            println!("consumer: invalid metadata {info:?}");
        } else if frame[..8] != info.seq.to_le_bytes()[..]
            || frame[8] != expected_fill
            || frame[frame_len - 1] != expected_fill
        {
            mismatches += 1;
            println!(
                "consumer: torn/mismatched frame seq={} first8={:?} expected={:?}",
                info.seq,
                &frame[..8],
                info.seq.to_le_bytes()
            );
        }

        last_seq = info.seq;
        last_ts = info.ts_ms;
        delivered += 1;

        if delivered <= 3 || delivered.is_multiple_of(50) {
            println!(
                "consumer: frame {delivered} {}x{} seq={} ts={}ms",
                info.width, info.height, info.seq, info.ts_ms
            );
        }
    }

    let elapsed = started.elapsed();
    println!(
        "consumer: summary frames={delivered} restarts={restarts} mismatches={mismatches} \
         last_seq={last_seq} elapsed={elapsed:?}"
    );

    if mismatches > 0 {
        std::process::exit(1);
    }
    if delivered == 0 {
        println!("consumer: no frames received");
        std::process::exit(2);
    }
}
