//! Publishes a self-describing test pattern into the RustCam shared-memory
//! frame channel. Useful for cross-process smoke tests without the real app.
//!
//! Usage:
//!
//! ```text
//! cargo run -p dcam-shm --example producer -- [width] [height] [fps] [frames]
//! ```
//!
//! `frames = 0` publishes until the process is killed. Each frame carries its
//! 1-based sequence number in the first eight bytes (little endian) and
//! `seq as u8` in every other byte, which is exactly what `example consumer`
//! validates. The example exits after the requested number of frames.

use std::thread;
use std::time::{Duration, Instant};

use dcam_shm::Producer;

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let width: u32 = args.first().and_then(|arg| arg.parse().ok()).unwrap_or(640);
    let height: u32 = args.get(1).and_then(|arg| arg.parse().ok()).unwrap_or(360);
    let fps: u32 = args.get(2).and_then(|arg| arg.parse().ok()).unwrap_or(30);
    let frames: u64 = args.get(3).and_then(|arg| arg.parse().ok()).unwrap_or(90);

    let producer = Producer::create(width, height, fps)?;
    let mut bgra = vec![0u8; producer.frame_bytes()];
    let period = Duration::from_secs_f64(1.0 / f64::from(fps.max(1)));

    println!(
        "producer: attached {:?} {}x{} frame_bytes={} fps={} frames={}",
        dcam_shm::MAP_NAME,
        producer.header().width,
        producer.header().height,
        producer.frame_bytes(),
        fps,
        frames
    );

    let start = Instant::now();
    let mut next_wakeup = Instant::now();
    let mut published = 0u64;

    loop {
        if frames != 0 && published >= frames {
            break;
        }
        published += 1;

        // Encode the *channel* frame sequence (which survives producer
        // restarts), not the local loop counter, so a consumer can validate the
        // seqlock copy across restarts.
        let channel_seq = producer
            .header()
            .seq
            .load(std::sync::atomic::Ordering::Relaxed)
            + 1;
        bgra.fill((channel_seq & 0xFF) as u8);
        bgra[..8].copy_from_slice(&channel_seq.to_le_bytes());
        producer.publish(&bgra)?;

        if published.is_multiple_of(30) || published == frames {
            println!(
                "producer: published={published} channel_seq={channel_seq} elapsed={:?}",
                start.elapsed()
            );
        }

        next_wakeup += period;
        let now = Instant::now();
        if next_wakeup > now {
            thread::sleep(next_wakeup - now);
        } else {
            next_wakeup = now;
        }
    }

    println!(
        "producer: done, published {published} frames in {:?}",
        start.elapsed()
    );
    Ok(())
}
