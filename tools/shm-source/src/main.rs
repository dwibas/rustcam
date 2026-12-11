//! Publish a synthetic BGRA test pattern into the RustCam shared-memory channel.
//!
//! Lets the DirectShow filter be verified end-to-end without the GUI (and
//! without a phone):
//!
//! ```text
//! cargo run -p shm-source -- --width 1280 --height 720 --fps 30
//! ffmpeg -f dshow -i video="RustCam Virtual Camera" -frames:v 60 -y out.avi
//! ```
//!
//! The pattern is a moving diagonal gradient with animated colour bars and a
//! rolling frame counter strip, so a decoder can prove both liveness and that
//! pixels are not stale. Stop it with Ctrl-C or let `--frames`/`--seconds` end it.

use std::time::{Duration, Instant};

use dcam_shm::Producer;

struct Args {
    width: u32,
    height: u32,
    fps: u32,
    frames: u64,
    seconds: Option<f32>,
}

fn parse_args() -> Args {
    let mut args = Args {
        width: 1280,
        height: 720,
        fps: 30,
        frames: 0,
        seconds: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--width" | "-w" => {
                args.width = it.next().and_then(|v| v.parse().ok()).unwrap_or(1280).max(64)
            }
            "--height" | "-h" => {
                args.height = it.next().and_then(|v| v.parse().ok()).unwrap_or(720).max(64)
            }
            "--fps" => args.fps = it.next().and_then(|v| v.parse().ok()).unwrap_or(30).clamp(1, 240),
            "--frames" => args.frames = it.next().and_then(|v| v.parse().ok()).unwrap_or(0),
            "--seconds" => args.seconds = it.next().and_then(|v| v.parse().ok()),
            "--help" => {
                println!(
                    "usage: shm-source [--width W] [--height H] [--fps N] [--frames N] [--seconds S]"
                );
                std::process::exit(0);
            }
            other => eprintln!("ignoring unknown argument {other}"),
        }
    }
    args
}

fn main() {
    let args = parse_args();
    let producer = match Producer::create(args.width, args.height, args.fps) {
        Ok(p) => p,
        Err(e) => {
            eprintln!(
                "could not create shared memory ({e}). Is another RustCam already publishing?"
            );
            std::process::exit(1);
        }
    };

    println!(
        "publishing {}x{} BGRA at {} fps to {:?}",
        args.width,
        args.height,
        args.fps,
        dcam_shm::MAP_NAME
    );

    let stride = args.width as usize * 4;
    let mut frame = vec![0u8; stride * args.height as usize];
    let period = Duration::from_secs_f32(1.0 / args.fps as f32);
    let start = Instant::now();
    let mut next = start;
    let mut published: u64 = 0;

    loop {
        let tick = start.elapsed().as_secs_f32();
        render(&mut frame, args.width, args.height, tick, published);

        if let Err(e) = producer.publish(&frame) {
            eprintln!("publish failed: {e}");
            break;
        }
        published += 1;

        if args.frames > 0 && published >= args.frames {
            break;
        }
        if let Some(secs) = args.seconds {
            if start.elapsed().as_secs_f32() >= secs {
                break;
            }
        }

        next += period;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else {
            next = now;
        }
    }

    println!(
        "published {published} frames in {:.1}s",
        start.elapsed().as_secs_f32()
    );
}

/// Diagonal gradient + animated bars + a frame sweeper bar.
fn render(buf: &mut [u8], w: u32, h: u32, t: f32, frame_no: u64) {
    let stride = w as usize * 4;
    let hh = h as f32;
    let ww = w as f32;

    for y in 0..h as usize {
        let row = &mut buf[y * stride..y * stride + stride];
        let fy = y as f32;
        for x in 0..w as usize {
            let fx = x as f32;
            let px = &mut row[x * 4..x * 4 + 4];

            let bar = {
                let band = (fx / ww * 8.0 + t * 0.7) as i32;
                match band.rem_euclid(8) {
                    0 => [255, 255, 255],
                    1 => [255, 255, 0],
                    2 => [0, 255, 255],
                    3 => [0, 255, 0],
                    4 => [255, 0, 255],
                    5 => [255, 0, 0],
                    6 => [0, 0, 255],
                    _ => [16, 16, 16],
                }
            };

            let gx = (fx / ww * 255.0) as i32;
            let gy = (fy / hh * 255.0) as i32;
            let wave = (((fx + fy) / 40.0 + t * 2.0).sin() * 40.0) as i32;

            let sweeper_x = ((t * ww).rem_euclid(ww)).round() as i32;
            let is_sweeper = (fx as i32 - sweeper_x).abs() < 8;
            let is_bottom = fy > hh - 24.0;
            let counter_block = ((frame_no % 16) as i32) * 24;
            let is_counter = is_bottom && (fx as i32 - counter_block).abs() < 20;

            let (r, g, b) = if is_sweeper {
                (255, 255, 255)
            } else if is_counter {
                (255, 220, 0)
            } else if is_bottom {
                (30, 30, 30)
            } else {
                (
                    (bar[0] as i32 + gx + wave).clamp(0, 255),
                    (bar[1] as i32 + gy + wave).clamp(0, 255),
                    (bar[2] as i32 + (gx + gy) / 2).clamp(0, 255),
                )
            };

            px[0] = b as u8; // BGRA in memory
            px[1] = g as u8;
            px[2] = r as u8;
            px[3] = 255;
        }
    }
}
