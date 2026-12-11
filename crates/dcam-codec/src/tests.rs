//! Unit tests: private helpers (dimension scanner, pre-flight validation),
//! buffer stability, and the pixel conversions checked against naive reference
//! implementations.

use super::*;

use image::codecs::jpeg::JpegEncoder;
use image::{ExtendedColorType, ImageEncoder};

// ---------------------------------------------------------------------------
// Test fixture helpers
// ---------------------------------------------------------------------------

/// Distinct colours for a block pattern; the palette is deliberately far apart
/// so a channel-order bug shows up as a large error.
const PALETTE: [[u8; 3]; 8] = [
    [230, 20, 20],
    [20, 200, 30],
    [25, 40, 220],
    [235, 220, 25],
    [20, 205, 215],
    [220, 30, 210],
    [240, 240, 240],
    [15, 15, 15],
];

/// Deterministic pseudo-random byte generator (xorshift/LCG, no rand dep).
fn random_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 32) as u8
        })
        .collect()
}

/// RGB8 image made of solid `block`-sized colour tiles.
fn pattern_rgb(width: u32, height: u32, block: u32) -> Vec<u8> {
    assert!(block > 0 && width.is_multiple_of(block) && height.is_multiple_of(block));
    let blocks_per_row = width / block;
    let mut rgb = Vec::with_capacity((width * height * 3) as usize);
    for y in 0..height {
        for x in 0..width {
            let index = ((y / block) * blocks_per_row + (x / block)) as usize;
            rgb.extend_from_slice(&PALETTE[index % PALETTE.len()]);
        }
    }
    rgb
}

/// Encode an RGB8 buffer as a JPEG with `image` (test fixture generation only).
fn encode_jpeg(rgb: &[u8], width: u32, height: u32, quality: u8) -> Vec<u8> {
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, quality)
        .write_image(rgb, width, height, ExtendedColorType::Rgb8)
        .expect("test fixture JPEG encoding failed");
    out
}

/// A small, valid block-pattern JPEG plus the RGB8 source it was encoded from.
fn small_jpeg() -> (Vec<u8>, Vec<u8>, u32, u32) {
    let (width, height, block) = (128u32, 64u32, 32u32);
    let rgb = pattern_rgb(width, height, block);
    let jpeg = encode_jpeg(&rgb, width, height, 92);
    (jpeg, rgb, width, height)
}

/// Build a JPEG skeleton with a synthetic SOF marker: SOI + SOF + EOI.
///
/// Only the marker structure matters for the pre-flight checks; there is no
/// entropy-coded data, so this frame is never decodable — it exists to test
/// dimension parsing and rejection.
fn synthetic_frame(marker: u8, width: u16, height: u16) -> Vec<u8> {
    let mut out = vec![0xFF, 0xD8];
    out.extend_from_slice(&[0xFF, marker]);
    // length: 2 (length) + 1 (precision) + 2 (height) + 2 (width)
    //       + 1 (components) + 3 * 3 (component specs) = 17
    out.extend_from_slice(&17u16.to_be_bytes());
    out.push(8); // precision
    out.extend_from_slice(&height.to_be_bytes());
    out.extend_from_slice(&width.to_be_bytes());
    out.push(3); // components
    out.extend_from_slice(&[1, 0x22, 0]); // Y, 2x2, qt 0
    out.extend_from_slice(&[2, 0x11, 1]); // Cb, 1x1, qt 1
    out.extend_from_slice(&[3, 0x11, 1]); // Cr, 1x1, qt 1
    out.extend_from_slice(&[0xFF, 0xD9]); // EOI
    out
}

/// Read the RGB8 bytes of one pixel out of a tightly packed buffer.
fn pixel(rgb: &[u8], width: u32, x: u32, y: u32) -> [u8; 3] {
    let offset = ((y * width + x) * 3) as usize;
    [rgb[offset], rgb[offset + 1], rgb[offset + 2]]
}

// ---------------------------------------------------------------------------
// Naive reference implementations for the pixel conversions
// ---------------------------------------------------------------------------

fn naive_rgb_to_rgba(src: &[u8], dst: &mut [u8]) {
    let pixels = core::cmp::min(src.len() / 3, dst.len() / 4);
    for i in 0..pixels {
        dst[i * 4] = src[i * 3];
        dst[i * 4 + 1] = src[i * 3 + 1];
        dst[i * 4 + 2] = src[i * 3 + 2];
        dst[i * 4 + 3] = 255;
    }
}

fn naive_rgb_to_bgra(src: &[u8], dst: &mut [u8]) {
    let pixels = core::cmp::min(src.len() / 3, dst.len() / 4);
    for i in 0..pixels {
        dst[i * 4] = src[i * 3 + 2];
        dst[i * 4 + 1] = src[i * 3 + 1];
        dst[i * 4 + 2] = src[i * 3];
        dst[i * 4 + 3] = 255;
    }
}

fn naive_rgba_to_bgra_in_place(buf: &mut [u8]) {
    let pixels = buf.len() / 4;
    for i in 0..pixels {
        buf.swap(i * 4, i * 4 + 2);
    }
}

// ---------------------------------------------------------------------------
// Pixel conversions
// ---------------------------------------------------------------------------

#[test]
fn rgb_to_rgba_matches_naive_reference() {
    // Sizes around the internal block size (8 pixels) and odd tails.
    for src_len in [
        0usize, 1, 2, 3, 4, 5, 6, 7, 8, 9, 23, 24, 25, 47, 48, 49, 3072,
    ] {
        let src = random_bytes(src_len as u64 + 7, src_len);
        let pixels = src_len / 3;
        for extra in [0usize, 1, 4, 7] {
            let dst_len = pixels * 4 + extra;
            let mut expected = random_bytes(99, dst_len);
            let mut actual = expected.clone();
            naive_rgb_to_rgba(&src, &mut expected);
            rgb_to_rgba(&src, &mut actual);
            assert_eq!(actual, expected, "src_len={src_len} dst_len={dst_len}");
        }
    }
}

#[test]
fn rgb_to_bgra_matches_naive_reference() {
    for src_len in [
        0usize, 1, 2, 3, 4, 5, 6, 7, 8, 9, 23, 24, 25, 47, 48, 49, 3072,
    ] {
        let src = random_bytes(src_len as u64 + 13, src_len);
        let pixels = src_len / 3;
        for extra in [0usize, 1, 4, 7] {
            let dst_len = pixels * 4 + extra;
            let mut expected = random_bytes(42, dst_len);
            let mut actual = expected.clone();
            naive_rgb_to_bgra(&src, &mut expected);
            rgb_to_bgra(&src, &mut actual);
            assert_eq!(actual, expected, "src_len={src_len} dst_len={dst_len}");
        }
    }
}

#[test]
fn rgba_to_bgra_in_place_matches_naive_reference() {
    for len in [0usize, 1, 2, 3, 4, 5, 7, 8, 9, 63, 64, 65, 4096] {
        let mut expected = random_bytes(len as u64 + 3, len);
        let mut actual = expected.clone();
        naive_rgba_to_bgra_in_place(&mut expected);
        rgba_to_bgra_in_place(&mut actual);
        assert_eq!(actual, expected, "len={len}");
    }
}

#[test]
fn rgba_to_bgra_in_place_is_an_involution() {
    let mut buf = random_bytes(1234, 4 * 97 + 3);
    let original = buf.clone();
    rgba_to_bgra_in_place(&mut buf);
    rgba_to_bgra_in_place(&mut buf);
    assert_eq!(buf, original);
}

#[test]
fn rgba_to_bgra_in_place_leaves_trailing_bytes_untouched() {
    let mut buf = vec![1, 2, 3, 4, 5, 6, 7]; // one pixel + 3 tail bytes
    rgba_to_bgra_in_place(&mut buf);
    assert_eq!(buf, vec![3, 2, 1, 4, 5, 6, 7]);
}

#[test]
fn conversions_never_panic_on_mismatched_buffers() {
    // A caller mistake (wrong output length) must not panic: work is clipped
    // to the largest whole number of pixels both buffers can hold.
    for src_len in 0..40usize {
        let src = random_bytes(src_len as u64, src_len);
        for dst_len in 0..40usize {
            let mut dst = vec![0u8; dst_len];
            rgb_to_rgba(&src, &mut dst);
            let mut dst = vec![0u8; dst_len];
            rgb_to_bgra(&src, &mut dst);
            let mut buf = vec![7u8; src_len];
            rgba_to_bgra_in_place(&mut buf);
        }
    }
}

// ---------------------------------------------------------------------------
// JPEG dimension scanner and pre-flight validation
// ---------------------------------------------------------------------------

#[test]
fn scan_dimensions_reads_sof() {
    for marker in [0xC0u8, 0xC1, 0xC2, 0xC3, 0xC5, 0xC9, 0xCF] {
        let frame = synthetic_frame(marker, 640, 480);
        assert_eq!(
            scan_jpeg_dimensions(&frame),
            Some((640, 480)),
            "marker 0x{marker:02X}"
        );
    }
}

#[test]
fn scan_dimensions_skips_app_segments_and_fill_bytes() {
    let mut frame = vec![0xFF, 0xD8];
    // APP0 JFIF-style segment (length 16) followed by 3 fill bytes.
    frame.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x10]);
    frame.extend_from_slice(&[b'J', b'F', b'I', b'F', 0, 1, 1, 0, 0, 1, 0, 1, 0, 0]);
    frame.extend_from_slice(&[0xFF, 0xFF, 0xFF]);
    // SOF0 segment.
    frame.extend_from_slice(&[
        0xFF, 0xC0, 0x00, 0x0B, 8, 0x01, 0xE0, 0x02, 0x80, 1, 1, 0x11, 0,
    ]);
    assert_eq!(scan_jpeg_dimensions(&frame), Some((640, 480)));
}

#[test]
fn scan_dimensions_rejects_junk() {
    assert_eq!(scan_jpeg_dimensions(&[]), None);
    assert_eq!(scan_jpeg_dimensions(&[0xFF]), None);
    assert_eq!(scan_jpeg_dimensions(&[0xFF, 0xD8]), None);
    assert_eq!(scan_jpeg_dimensions(b"not a jpeg at all"), None);
    assert_eq!(scan_jpeg_dimensions(&[0xFF, 0xD9, 0xFF, 0xD8]), None);
    // SOI but no SOF (only an EOI marker).
    assert_eq!(scan_jpeg_dimensions(&[0xFF, 0xD8, 0xFF, 0xD9]), None);
    // Truncated segment: declared length runs past the end of the buffer.
    assert_eq!(
        scan_jpeg_dimensions(&[0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x40, 8, 0x00]),
        None
    );
    // Corrupt zero segment length.
    assert_eq!(
        scan_jpeg_dimensions(&[0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x00]),
        None
    );
    // Truncated SOF payload (needs 7 bytes, only 5 available).
    assert_eq!(
        scan_jpeg_dimensions(&[0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x05, 8, 0x00, 0x10]),
        None
    );
}

#[test]
fn preflight_checks_stream_markers() {
    let (jpeg, ..) = small_jpeg();

    // A complete frame passes.
    preflight(&jpeg).unwrap();

    // Too short to be a JPEG.
    assert!(matches!(
        preflight(&jpeg[..3]),
        Err(DecodeError::Corrupt(_))
    ));

    // Missing SOI.
    let mut broken = jpeg.clone();
    broken[0] = 0x00;
    assert!(matches!(preflight(&broken), Err(DecodeError::Corrupt(_))));

    // Truncated: EOI marker gone.
    for cut in [1usize, 2, 3, 10, jpeg.len() / 2] {
        let truncated = &jpeg[..jpeg.len() - cut];
        assert!(
            matches!(preflight(truncated), Err(DecodeError::Corrupt(_))),
            "cut of {cut} bytes must be rejected"
        );
    }

    // Data appended after EOI is rejected (the phone frames are exact).
    let mut trailing = jpeg.clone();
    trailing.extend_from_slice(&[0xDE, 0xAD]);
    assert!(matches!(preflight(&trailing), Err(DecodeError::Corrupt(_))));
}

#[test]
fn preflight_rejects_oversized_and_zero_dimensions() {
    for (width, height) in [(8193u16, 100u16), (100, 8193), (9000, 9000), (u16::MAX, 1)] {
        match preflight(&synthetic_frame(0xC0, width, height)) {
            Err(DecodeError::TooLarge {
                width: w,
                height: h,
            }) => {
                assert_eq!((w, h), (u32::from(width), u32::from(height)));
            }
            other => panic!("{width}x{height} must be TooLarge, got {other:?}"),
        }
    }
    // The agreed limit itself is accepted by the pre-flight check.
    preflight(&synthetic_frame(0xC0, 8192, 8192)).unwrap();

    // Zero dimensions are invalid JPEGs.
    assert!(matches!(
        preflight(&synthetic_frame(0xC0, 0, 100)),
        Err(DecodeError::Corrupt(_))
    ));
    assert!(matches!(
        preflight(&synthetic_frame(0xC0, 100, 0)),
        Err(DecodeError::Corrupt(_))
    ));
}

#[test]
fn decode_returns_too_large_for_oversized_frames() {
    let mut decoder = JpegDecoder::new();
    match decoder.decode(&synthetic_frame(0xC0, 9000, 480)) {
        Err(DecodeError::TooLarge { width, height }) => {
            assert_eq!((width, height), (9000, 480));
        }
        other => panic!("expected TooLarge, got {other:?}"),
    }
    // A failed frame leaves no stale output behind.
    assert!(decoder.rgba().is_empty());
    assert!(decoder.rgb().is_empty());
}

// ---------------------------------------------------------------------------
// Decode behaviour
// ---------------------------------------------------------------------------

#[test]
fn decode_roundtrip_returns_dimensions_and_sane_pixels() {
    let (jpeg, source_rgb, width, height) = small_jpeg();
    let mut decoder = JpegDecoder::new();
    let dimensions = decoder.decode(&jpeg).unwrap();
    assert_eq!(dimensions, (width, height));

    let rgb = decoder.rgb();
    let rgba = decoder.rgba();
    let pixel_count = (width * height) as usize;
    assert_eq!(rgb.len(), pixel_count * 3);
    assert_eq!(rgba.len(), pixel_count * 4);

    // RGBA is the RGB frame plus an opaque alpha channel, unchanged.
    for index in 0..pixel_count {
        assert_eq!(
            &rgba[index * 4..index * 4 + 3],
            &rgb[index * 3..index * 3 + 3]
        );
        assert_eq!(rgba[index * 4 + 3], 255);
    }

    // Interior pixels of every flat colour tile must come back close to the
    // original colour (JPEG is lossy and uses 4:2:2 chroma subsampling).
    let block = 32u32;
    for block_y in 0..height / block {
        for block_x in 0..width / block {
            let x = block_x * block + block / 2;
            let y = block_y * block + block / 2;
            let expected = pixel(&source_rgb, width, x, y);
            let actual = pixel(rgb, width, x, y);
            for channel in 0..3 {
                let delta = i32::from(actual[channel]) - i32::from(expected[channel]);
                assert!(
                    delta.abs() <= 12,
                    "block ({block_x},{block_y}) channel {channel}: expected {expected:?}, got {actual:?}"
                );
            }
        }
    }

    // The frame must not be a flat/garbage image: several distinct colours.
    let mut colours = std::collections::BTreeSet::new();
    for block_y in 0..height / block {
        for block_x in 0..width / block {
            colours.insert(pixel(
                rgb,
                width,
                block_x * block + 16,
                block_y * block + 16,
            ));
        }
    }
    assert!(colours.len() >= 8, "decoded image lost its colour variety");
}

#[test]
fn decode_into_matches_decode() {
    let (jpeg, ..) = small_jpeg();
    let mut internal = JpegDecoder::new();
    let (width, height) = internal.decode(&jpeg).unwrap();
    let expected = internal.rgba().to_vec();

    let mut direct = JpegDecoder::new();
    let mut out = vec![0u8; expected.len()];
    assert_eq!(
        direct.decode_into(&jpeg, &mut out).unwrap(),
        (width, height)
    );
    assert_eq!(out, expected);

    // The internal pixel views stay empty on the direct path.
    assert!(direct.rgba().is_empty());
    assert!(direct.rgb().is_empty());
}

#[test]
fn decode_into_validates_output_buffer() {
    let (jpeg, ..) = small_jpeg();
    let mut decoder = JpegDecoder::new();

    // One byte short: rejected without panicking.
    let needed = 128 * 64 * 4;
    let mut short = vec![0u8; needed - 1];
    assert!(matches!(
        decoder.decode_into(&jpeg, &mut short),
        Err(DecodeError::Corrupt(_))
    ));

    // Oversized output: only the frame prefix is written, the tail is kept.
    let mut oversized = vec![0xABu8; needed + 16];
    decoder.decode_into(&jpeg, &mut oversized).unwrap();
    assert_eq!(oversized[needed..], [0xAB; 16]);
}

#[test]
fn failed_decode_clears_previous_pixels() {
    let (jpeg, ..) = small_jpeg();
    let mut decoder = JpegDecoder::new();
    decoder.decode(&jpeg).unwrap();
    assert!(!decoder.rgba().is_empty());

    assert!(decoder.decode(b"\xFF\xD8 not a jpeg \xFF\xD9").is_err());
    assert!(decoder.rgba().is_empty());
    assert!(decoder.rgb().is_empty());

    // The decoder keeps working after an error.
    decoder.decode(&jpeg).unwrap();
    assert!(!decoder.rgba().is_empty());
}

#[test]
fn capacities_are_stable_across_fifty_frames() {
    let (jpeg, ..) = small_jpeg();
    let mut decoder = JpegDecoder::new();
    decoder.decode(&jpeg).unwrap();
    let rgb_capacity = decoder.rgb.capacity();
    let rgba_capacity = decoder.rgba.capacity();
    let rgb_len = decoder.rgb.len();
    let rgba_len = decoder.rgba.len();

    for frame in 0..50 {
        decoder.decode(&jpeg).unwrap();
        assert_eq!(decoder.rgb.capacity(), rgb_capacity, "frame {frame}");
        assert_eq!(decoder.rgba.capacity(), rgba_capacity, "frame {frame}");
        assert_eq!(decoder.rgb.len(), rgb_len, "frame {frame}");
        assert_eq!(decoder.rgba.len(), rgba_len, "frame {frame}");
    }
}

#[test]
fn decode_into_capacity_is_stable_across_fifty_frames() {
    let (jpeg, ..) = small_jpeg();
    let mut decoder = JpegDecoder::new();
    let mut out = vec![0u8; 128 * 64 * 4];
    for _ in 0..50 {
        decoder.decode_into(&jpeg, &mut out).unwrap();
        assert!(decoder.rgba.is_empty());
        assert!(decoder.rgb.is_empty());
    }
}

// ---------------------------------------------------------------------------
// Hostile input
// ---------------------------------------------------------------------------

#[test]
fn truncated_frames_are_rejected_at_every_prefix_length() {
    let (jpeg, ..) = small_jpeg();
    let mut decoder = JpegDecoder::new();
    for cut in 0..jpeg.len() {
        let result = decoder.decode(&jpeg[..cut]);
        assert!(
            result.is_err(),
            "prefix of {cut} bytes unexpectedly decoded to {result:?}"
        );
    }
}

#[test]
fn random_bytes_are_rejected_without_panicking() {
    let mut decoder = JpegDecoder::new();
    let mut out = vec![0u8; 256 * 4];
    for len in 0..300usize {
        let data = random_bytes(len as u64 + 1, len);
        assert!(decoder.decode(&data).is_err(), "len={len} decoded");
        assert!(decoder.decode_into(&data, &mut out).is_err(), "len={len}");
    }
}

#[test]
fn mutated_frames_never_panic() {
    let (jpeg, ..) = small_jpeg();
    let mut decoder = JpegDecoder::new();
    let mut out = vec![0u8; 128 * 64 * 4];
    // Flip bytes across the header and entropy sections; either an error or a
    // (possibly damaged) frame is acceptable — a panic is not.
    for step in 0..64usize {
        let mut mutated = jpeg.clone();
        let index = (step * 7919) % mutated.len();
        mutated[index] ^= 0xFF;
        let _ = decoder.decode(&mutated);
        let _ = decoder.decode_into(&mutated, &mut out);
    }
}

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

#[test]
fn decode_error_display_is_informative() {
    let corrupt = DecodeError::Corrupt("bad huffman code".to_owned());
    assert!(corrupt.to_string().contains("bad huffman code"));

    let unsupported = DecodeError::Unsupported("arithmetic coding".to_owned());
    assert!(unsupported.to_string().contains("arithmetic coding"));

    let too_large = DecodeError::TooLarge {
        width: 9000,
        height: 100,
    };
    let text = too_large.to_string();
    assert!(text.contains("9000x100"), "{text}");
    assert!(text.contains("8192"), "{text}");

    // std::error::Error is implemented (usable with `Box<dyn Error>`).
    let boxed: Box<dyn std::error::Error> = Box::new(corrupt);
    assert!(!boxed.to_string().is_empty());
}

#[test]
fn max_dimension_is_the_documented_limit() {
    assert_eq!(MAX_DIMENSION, 8192);
}
