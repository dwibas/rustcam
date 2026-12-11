//! Integration tests against real, 4:2:0 subsampled MJPEG frames (the format
//! DroidCam sends; the fixtures were produced by ffmpeg's MJPEG encoder).

use dcam_codec::{DecodeError, JpegDecoder};

const JPEG_720P: &[u8] = include_bytes!("fixtures/pattern_1280x720.jpg");
const JPEG_1080P: &[u8] = include_bytes!("fixtures/pattern_1920x1080.jpg");

/// JPEG skeleton with a synthetic SOF marker (dimensions only, no image data).
fn synthetic_frame(width: u16, height: u16) -> Vec<u8> {
    let mut out = vec![0xFF, 0xD8];
    out.extend_from_slice(&[0xFF, 0xC0]);
    out.extend_from_slice(&17u16.to_be_bytes());
    out.push(8);
    out.extend_from_slice(&height.to_be_bytes());
    out.extend_from_slice(&width.to_be_bytes());
    out.push(3);
    out.extend_from_slice(&[1, 0x22, 0]);
    out.extend_from_slice(&[2, 0x11, 1]);
    out.extend_from_slice(&[3, 0x11, 1]);
    out.extend_from_slice(&[0xFF, 0xD9]);
    out
}

#[test]
fn decodes_real_720p_frame() {
    let mut decoder = JpegDecoder::new();
    assert_eq!(decoder.decode(JPEG_720P).unwrap(), (1280, 720));

    let rgb = decoder.rgb();
    let rgba = decoder.rgba();
    assert_eq!(rgb.len(), 1280 * 720 * 3);
    assert_eq!(rgba.len(), 1280 * 720 * 4);

    // Alpha is opaque everywhere and the RGBA frame is the RGB frame plus it.
    let (rgba_pixels, _) = rgba.as_chunks::<4>();
    let (rgb_pixels, _) = rgb.as_chunks::<3>();
    for (rgba_pixel, rgb_pixel) in rgba_pixels.iter().zip(rgb_pixels.iter()) {
        assert_eq!(rgba_pixel[3], 255);
        assert_eq!(&rgba_pixel[..3], rgb_pixel);
    }

    // A real camera/test picture is not a flat image: check for lots of
    // distinct sample values in each channel.
    for channel in 0..3 {
        let distinct: std::collections::BTreeSet<u8> =
            rgb_pixels.iter().map(|pixel| pixel[channel]).collect();
        assert!(
            distinct.len() > 64,
            "channel {channel} decoded as nearly flat: {} distinct values",
            distinct.len()
        );
    }
}

#[test]
fn decodes_real_1080p_frame() {
    let mut decoder = JpegDecoder::new();
    assert_eq!(decoder.decode(JPEG_1080P).unwrap(), (1920, 1080));
    assert_eq!(decoder.rgba().len(), 1920 * 1080 * 4);
}

#[test]
fn decode_into_and_decode_agree_on_real_frames() {
    for jpeg in [JPEG_720P, JPEG_1080P] {
        let mut internal = JpegDecoder::new();
        let dimensions = internal.decode(jpeg).unwrap();
        let expected = internal.rgba().to_vec();

        let mut direct = JpegDecoder::new();
        let mut out = vec![0u8; expected.len()];
        assert_eq!(direct.decode_into(jpeg, &mut out).unwrap(), dimensions);
        assert_eq!(out, expected);
    }
}

#[test]
fn repeated_decode_of_same_frame_is_deterministic() {
    let mut decoder = JpegDecoder::new();
    decoder.decode(JPEG_720P).unwrap();
    let first = decoder.rgba().to_vec();
    for _ in 0..3 {
        decoder.decode(JPEG_720P).unwrap();
        assert_eq!(decoder.rgba(), &first[..]);
    }
}

#[test]
fn truncated_real_frames_are_errors() {
    let mut decoder = JpegDecoder::new();
    for (name, jpeg) in [("720p", JPEG_720P), ("1080p", JPEG_1080P)] {
        for cut in [
            0,
            1,
            2,
            3,
            4,
            16,
            64,
            jpeg.len() / 4,
            jpeg.len() / 2,
            jpeg.len() - 3,
            jpeg.len() - 2,
            jpeg.len() - 1,
        ] {
            let result = decoder.decode(&jpeg[..cut]);
            assert!(
                matches!(result, Err(DecodeError::Corrupt(_))),
                "{name} prefix of {cut} bytes decoded to {result:?}"
            );
            let mut out = vec![0u8; 16];
            let result = decoder.decode_into(&jpeg[..cut], &mut out);
            assert!(
                result.is_err(),
                "{name} decode_into prefix {cut}: {result:?}"
            );
        }
    }
}

#[test]
fn garbage_after_eoi_is_rejected() {
    let mut decoder = JpegDecoder::new();
    let mut framed = JPEG_720P.to_vec();
    framed.extend_from_slice(&[0x00, 0x01, 0x02]);
    assert!(matches!(
        decoder.decode(&framed),
        Err(DecodeError::Corrupt(_))
    ));
}

#[test]
fn random_bytes_are_rejected_without_panicking() {
    let mut decoder = JpegDecoder::new();
    let mut state = 0x1234_5678_9ABC_DEF0u64;
    for len in [0usize, 1, 2, 3, 4, 8, 64, 1024, 65536] {
        let data: Vec<u8> = (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 24) as u8
            })
            .collect();
        assert!(decoder.decode(&data).is_err());
    }
}

#[test]
fn oversized_frames_are_rejected_before_decoding() {
    let mut decoder = JpegDecoder::new();
    for (width, height) in [(8193u16, 100u16), (100, 8193), (u16::MAX, u16::MAX)] {
        match decoder.decode(&synthetic_frame(width, height)) {
            Err(DecodeError::TooLarge {
                width: w,
                height: h,
            }) => {
                assert_eq!((w, h), (u32::from(width), u32::from(height)));
            }
            other => panic!("{width}x{height}: expected TooLarge, got {other:?}"),
        }
    }
}
