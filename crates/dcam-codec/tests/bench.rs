//! Release-mode performance benchmark for the decode + conversion pipeline.
//!
//! Run with:
//!
//! ```text
//! cargo test -p dcam-codec --release --test bench -- --ignored --nocapture
//! ```
//!
//! Fixtures are real 4:2:0 baseline JPEGs (what DroidCam's Android encoder
//! produces), encoded by ffmpeg's MJPEG encoder from a detailed test pattern.
//! Each number is the best of several timed rounds of 30 frames.

use std::time::Instant;

use dcam_codec::{rgb_to_bgra, rgb_to_rgba, rgba_to_bgra_in_place, JpegDecoder};

const JPEG_720P: &[u8] = include_bytes!("fixtures/pattern_1280x720.jpg");
const JPEG_1080P: &[u8] = include_bytes!("fixtures/pattern_1920x1080.jpg");

const FRAMES_PER_ROUND: usize = 30;
const ROUNDS: usize = 5;
const WARMUP: usize = 3;

/// Run `op` `FRAMES_PER_ROUND` times per round and return the best (lowest)
/// average milliseconds per call. Best-of-rounds is used because the machine is
/// shared with other builds and short wall-clock noise is one-sided.
fn bench_best_ms(mut op: impl FnMut()) -> f64 {
    for _ in 0..WARMUP {
        op();
    }
    let mut best = f64::INFINITY;
    for _ in 0..ROUNDS {
        let start = Instant::now();
        for _ in 0..FRAMES_PER_ROUND {
            op();
        }
        let ms = start.elapsed().as_secs_f64() * 1000.0 / FRAMES_PER_ROUND as f64;
        best = best.min(ms);
    }
    best
}

fn report(label: &str, pixels: usize, ms_per_frame: f64) {
    let mpix_per_second = pixels as f64 / (ms_per_frame / 1000.0) / 1.0e6;
    let max_fps = 1000.0 / ms_per_frame;
    println!(
        "{label:<28} {ms_per_frame:8.3} ms/frame   {mpix_per_second:8.1} MPix/s   {max_fps:8.1} fps max   ({:.1}% of a 33.3 ms frame)",
        ms_per_frame / 33.3 * 100.0
    );
}

#[test]
#[ignore = "release-mode benchmark: cargo test -p dcam-codec --release --test bench -- --ignored --nocapture"]
fn bench_decode() {
    println!(
        "\n=== dcam-codec decode benchmark (best of {ROUNDS} rounds x {FRAMES_PER_ROUND} frames) ==="
    );
    for (label, jpeg, width, height) in [
        ("1280x720", JPEG_720P, 1280usize, 720usize),
        ("1920x1080", JPEG_1080P, 1920, 1080),
    ] {
        let pixels = width * height;
        println!(
            "-- {label} ({:.1} MPix, {} byte JPEG)",
            pixels as f64 / 1.0e6,
            jpeg.len()
        );

        let mut decoder = JpegDecoder::new();
        let dimensions = decoder.decode(jpeg).unwrap();
        assert_eq!(dimensions, (width as u32, height as u32));
        let ms = bench_best_ms(|| {
            decoder.decode(jpeg).unwrap();
        });
        report("decode() -> RGB + RGBA", pixels, ms);

        let mut decoder = JpegDecoder::new();
        let mut out = vec![0u8; pixels * 4];
        decoder.decode_into(jpeg, &mut out).unwrap();
        let ms = bench_best_ms(|| {
            decoder.decode_into(jpeg, &mut out).unwrap();
        });
        report("decode_into() -> caller RGBA", pixels, ms);
    }
}

#[test]
#[ignore = "release-mode benchmark: cargo test -p dcam-codec --release --test bench -- --ignored --nocapture"]
fn bench_conversions() {
    println!("\n=== dcam-codec pixel conversion benchmark (1920x1080) ===");
    let (width, height) = (1920usize, 1080usize);
    let pixels = width * height;
    // Varied input so the compiler cannot optimise for a constant pattern.
    let rgb: Vec<u8> = (0..pixels * 3)
        .map(|i| (i.wrapping_mul(31).wrapping_add(7)) as u8)
        .collect();
    let mut rgba = vec![0u8; pixels * 4];

    let ms = bench_best_ms(|| rgb_to_rgba(&rgb, &mut rgba));
    report("rgb_to_rgba", pixels, ms);

    let ms = bench_best_ms(|| rgb_to_bgra(&rgb, &mut rgba));
    report("rgb_to_bgra", pixels, ms);

    let mut bgra = vec![0u8; pixels * 4];
    let ms = bench_best_ms(|| {
        bgra.copy_from_slice(&rgba);
        rgba_to_bgra_in_place(&mut bgra);
    });
    println!(
        "{:<28} {:8.3} ms/frame (+ copy)  ",
        "rgba_to_bgra_in_place", ms
    );
    let ms = bench_best_ms(|| rgba_to_bgra_in_place(&mut bgra));
    report("rgba_to_bgra_in_place", pixels, ms);

    // End-to-end shm producer path: decode directly to RGBA, then swizzle in
    // place to the BGRA byte order the shared-memory channel expects.
    for (label, jpeg) in [("1280x720", JPEG_720P), ("1920x1080", JPEG_1080P)] {
        let (width, height) = if label == "1280x720" {
            (1280usize, 720usize)
        } else {
            (1920usize, 1080usize)
        };
        let pixels = width * height;
        let mut decoder = JpegDecoder::new();
        let mut out = vec![0u8; pixels * 4];
        decoder.decode_into(jpeg, &mut out).unwrap();
        let ms = bench_best_ms(|| {
            decoder.decode_into(jpeg, &mut out).unwrap();
            rgba_to_bgra_in_place(&mut out);
        });
        report(&format!("decode_into + swizzle {label}"), pixels, ms);
    }
}
