//! `dcam-codec` — fast, allocation-stable JPEG (MJPEG) decoding for the RustCam
//! webcam pipeline, plus the RGB8 → RGBA8/BGRA8 conversions used by the
//! shared-memory / DirectShow virtual-camera path.
//!
//! The decoder is built for a 30 fps live stream: after the first frame of a
//! given size, its output buffers (`rgba()` / the internal RGB8 buffer) never
//! grow or reallocate, and each frame is decoded with **one** `zune-jpeg`
//! header pass plus one direct `decode_into` call. No `image` dependency is
//! pulled in by the library.
//!
//! # Decode paths
//!
//! * [`JpegDecoder::decode`] decodes into an internal RGB8 buffer and then
//!   converts that to RGBA8 in a single interleaving pass. Both [`JpegDecoder::rgb`]
//!   and [`JpegDecoder::rgba`] are valid after it returns.
//! * [`JpegDecoder::decode_into`] is the hot path for the frame pipeline: it
//!   asks `zune-jpeg` for RGBA8 directly and decodes straight into the caller's
//!   buffer, so no intermediate conversion pass is needed. After it returns,
//!   both [`JpegDecoder::rgb`] and [`JpegDecoder::rgba`] are empty (the pixels
//!   live in the caller's buffer) — see the method documentation.
//!
//! Nothing here panics on malformed input: every failure is reported as a
//! [`DecodeError`], including corrupt/truncated JPEGs, random bytes and frames
//! whose declared dimensions exceed [`MAX_DIMENSION`].
//!
//! # Frame validation
//!
//! Before decoding, only the marker structure of the frame is inspected: it
//! must start with SOI (`FF D8`), end with EOI (`FF D9`), and declare
//! dimensions within [`MAX_DIMENSION`]. The EOI check is deliberate —
//! `zune-jpeg` tolerates a truncated bitstream and returns a half-decoded frame
//! filled with placeholder data, which would otherwise be rendered as garbage.
//! DroidCam delivers exactly one complete JPEG per length-prefixed frame, so
//! requiring the trailer costs nothing and turns a desynchronised stream into a
//! clean error.
//!
//! # Allocations
//!
//! The decoder's own pixel buffers are allocated once per frame size and then
//! reused; in steady state this crate performs no allocation at all.
//! `zune-jpeg` 0.5.15 itself allocates a small, constant set of internal
//! scratch buffers at the start of every decode (17 allocations, ≈216 KiB for
//! a 4:2:0 720p frame; its public API offers no way to supply reusable
//! scratch), so the literal "zero allocation per frame" is not reachable
//! without forking the decoder. A counting-allocator test pins that per-frame
//! profile so it can never grow (see `tests/allocations.rs`); measured cost is
//! a few microseconds per frame, far below the decode time.
//!
//! # Performance
//!
//! Measured with `cargo test -p dcam-codec --release --test bench -- --ignored
//! --nocapture` on the development machine (best of 5 rounds of 30 frames),
//! 4:2:0 baseline frames:
//!
//! | frame size | `decode()` (RGB + RGBA) | `decode_into()` (caller RGBA) |
//! |------------|-------------------------|-------------------------------|
//! | 1280×720   | 1.01 ms (913 MPix/s)    | 0.77 ms (1196 MPix/s)         |
//! | 1920×1080  | 2.09 ms (993 MPix/s)    | 1.56 ms (1326 MPix/s)         |
//!
//! Pixel conversions at 1920×1080: [`rgb_to_rgba`] 0.40 ms, [`rgb_to_bgra`]
//! 0.55 ms, [`rgba_to_bgra_in_place`] 0.18 ms. Full shared-memory producer path
//! (`decode_into` + swizzle): 0.90 ms at 720p, 1.81 ms at 1080p.
//!
//! # Example
//!
//! ```
//! use dcam_codec::JpegDecoder;
//!
//! // `frame` is one MJPEG frame as received from the phone.
//! let frame: &[u8] = &[];
//! let mut decoder = JpegDecoder::new();
//! match decoder.decode(frame) {
//!     Ok((width, height)) => {
//!         let rgba = decoder.rgba();
//!         assert_eq!(rgba.len(), width as usize * height as usize * 4);
//!     }
//!     Err(err) => eprintln!("dropping frame: {err}"),
//! }
//! ```

#![forbid(unsafe_code)]
#![deny(missing_docs)]

use std::fmt;

use zune_core::bytestream::ZCursor;
use zune_core::colorspace::ColorSpace;
use zune_core::options::DecoderOptions;
use zune_jpeg::errors::DecodeErrors;
use zune_jpeg::JpegDecoder as ZuneDecoder;

/// Largest accepted width or height, in pixels (both axes).
///
/// Frames declaring a larger dimension are rejected with
/// [`DecodeError::TooLarge`] before `zune-jpeg` is allowed to allocate
/// anything for them. 8192×8192 is the cap agreed in `ARCHITECTURE.md`;
/// DroidCam itself maxes out well below that (96 MiB compressed-frame cap).
pub const MAX_DIMENSION: u32 = 8192;

/// Why a JPEG frame could not be decoded.
///
/// All variants are recoverable: a streaming client should drop the frame and
/// keep going.
#[derive(Debug)]
pub enum DecodeError {
    /// The input is not a valid JPEG: malformed/truncated data, bad entropy
    /// code, unsupported colour layout that `zune-jpeg` reports as a format
    /// error, or a caller-provided output buffer that is too small.
    ///
    /// The string is a human-readable reason for logs and metrics.
    Corrupt(String),
    /// The input is a well-formed image of a kind this decoder cannot output
    /// (for example a 12-bit or arithmetic-coded JPEG).
    Unsupported(String),
    /// The frame header declares a width or height above [`MAX_DIMENSION`].
    TooLarge {
        /// Declared width in pixels.
        width: u32,
        /// Declared height in pixels.
        height: u32,
    },
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Corrupt(reason) => write!(f, "corrupt JPEG frame: {reason}"),
            Self::Unsupported(reason) => write!(f, "unsupported JPEG frame: {reason}"),
            Self::TooLarge { width, height } => write!(
                f,
                "JPEG dimensions {width}x{height} exceed the {MAX_DIMENSION}x{MAX_DIMENSION} limit"
            ),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Reusable JPEG decoder for a live MJPEG stream.
///
/// Create one per decode thread and feed it every frame in sequence. The
/// internal buffers are retained across calls, so the steady-state decode path
/// performs no dynamic buffer growth: only the first frame of a new size (and a
/// size change) may allocate. See the crate documentation for the two decode
/// paths.
///
/// # Example
///
/// ```
/// use dcam_codec::JpegDecoder;
///
/// let mut decoder = JpegDecoder::new();
/// // ... for each frame received from the phone:
/// let frame: &[u8] = &[];
/// if decoder.decode(frame).is_err() {
///     // drop it and wait for the next one
/// }
/// ```
pub struct JpegDecoder {
    /// RGB8 output of the last [`JpegDecoder::decode`] (3 bytes/pixel).
    rgb: Vec<u8>,
    /// RGBA8 output of the last [`JpegDecoder::decode`] (4 bytes/pixel).
    rgba: Vec<u8>,
}

impl JpegDecoder {
    /// Create a decoder with empty (not yet allocated) buffers.
    #[must_use]
    pub fn new() -> Self {
        Self {
            rgb: Vec::new(),
            rgba: Vec::new(),
        }
    }

    /// Decode one JPEG frame into the internal RGBA8 buffer.
    ///
    /// Returns `(width, height)` on success. The pixels are RGBA8, 4 bytes per
    /// pixel, tightly packed, top-down — available through
    /// [`JpegDecoder::rgba`]; the raw RGB8 decoded by `zune-jpeg` is available
    /// through [`JpegDecoder::rgb`].
    ///
    /// On error both internal buffers are cleared, so a caller can never
    /// observe stale or partially decoded pixels after a failed frame. The
    /// buffers themselves are retained (no deallocation) ready for the next
    /// frame.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::TooLarge`] if the frame declares a dimension
    /// above [`MAX_DIMENSION`], [`DecodeError::Unsupported`] for unsupported
    /// JPEG variants, and [`DecodeError::Corrupt`] for everything else
    /// (truncated/corrupt/random input, internal output-size mismatch, or the
    /// rare allocation failure on a valid but enormous frame).
    pub fn decode(&mut self, jpeg: &[u8]) -> Result<(u32, u32), DecodeError> {
        match self.decode_to_rgba(jpeg) {
            Ok(dimensions) => Ok(dimensions),
            Err(err) => {
                self.clear_outputs();
                Err(err)
            }
        }
    }

    /// Decode one JPEG frame directly into a caller-provided RGBA8 buffer.
    ///
    /// `out` must hold at least `width * height * 4` bytes; only that prefix is
    /// written (any extra bytes are left untouched). Returns `(width, height)`
    /// on success.
    ///
    /// This is the fast path for the frame pipeline: `zune-jpeg` writes RGBA8
    /// straight into `out`, so no intermediate RGB8 buffer and no conversion
    /// pass are involved.
    ///
    /// After a successful call both [`JpegDecoder::rgba`] and
    /// [`JpegDecoder::rgb`] are empty: the decoded pixels live in `out`, not in
    /// the decoder. On error `out` may contain a partially written frame and
    /// must not be presented.
    ///
    /// # Errors
    ///
    /// Same as [`JpegDecoder::decode`], plus [`DecodeError::Corrupt`] if `out`
    /// is smaller than the decoded frame.
    pub fn decode_into(&mut self, jpeg: &[u8], out: &mut [u8]) -> Result<(u32, u32), DecodeError> {
        match self.decode_frame_into(jpeg, out) {
            Ok(dimensions) => {
                self.clear_outputs();
                Ok(dimensions)
            }
            Err(err) => {
                self.clear_outputs();
                Err(err)
            }
        }
    }

    /// RGBA8 pixels of the last successful [`JpegDecoder::decode`].
    ///
    /// Empty after [`JpegDecoder::decode_into`], before any decode, and after
    /// a failed decode.
    #[must_use]
    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }

    /// RGB8 pixels of the last successful [`JpegDecoder::decode`].
    ///
    /// This is the raw `zune-jpeg` output buffer; it aliases the same
    /// allocation across frames. Empty after [`JpegDecoder::decode_into`],
    /// before any decode, and after a failed decode.
    #[must_use]
    pub fn rgb(&self) -> &[u8] {
        &self.rgb
    }

    /// Decode headers and the RGB8 frame into [`Self::rgb`], then convert to
    /// RGBA8 in [`Self::rgba`] (the [`JpegDecoder::decode`] path).
    fn decode_to_rgba(&mut self, jpeg: &[u8]) -> Result<(u32, u32), DecodeError> {
        preflight(jpeg)?;

        let mut decoder = new_decoder(jpeg, ColorSpace::RGB)?;
        let (width, height) = checked_dimensions(decoder.dimensions())?;
        let rgb_size = rgb_buffer_size(width, height)?;
        let reported = decoder
            .output_buffer_size()
            .ok_or_else(|| corrupt("zune-jpeg reported no output size after decoding headers"))?;
        if reported != rgb_size {
            return Err(corrupt(format!(
                "unexpected RGB output size {reported} (expected {rgb_size}) for {width}x{height}"
            )));
        }

        ensure_len(&mut self.rgb, rgb_size)?;
        decoder.decode_into(&mut self.rgb).map_err(map_zune_error)?;

        let rgba_size = rgba_buffer_size(width, height)?;
        ensure_len(&mut self.rgba, rgba_size)?;
        rgb_to_rgba(&self.rgb, &mut self.rgba);
        Ok((width, height))
    }

    /// Decode straight into `out` as RGBA8 (the [`JpegDecoder::decode_into`]
    /// path).
    fn decode_frame_into(
        &mut self,
        jpeg: &[u8],
        out: &mut [u8],
    ) -> Result<(u32, u32), DecodeError> {
        preflight(jpeg)?;

        let mut decoder = new_decoder(jpeg, ColorSpace::RGBA)?;
        let (width, height) = checked_dimensions(decoder.dimensions())?;
        let rgba_size = rgba_buffer_size(width, height)?;
        let reported = decoder
            .output_buffer_size()
            .ok_or_else(|| corrupt("zune-jpeg reported no output size after decoding headers"))?;
        if reported != rgba_size {
            return Err(corrupt(format!(
                "unexpected RGBA output size {reported} (expected {rgba_size}) for {width}x{height}"
            )));
        }
        if out.len() < rgba_size {
            return Err(corrupt(format!(
                "output buffer too small: {width}x{height} RGBA8 needs {rgba_size} bytes, got {}",
                out.len()
            )));
        }

        decoder
            .decode_into(&mut out[..rgba_size])
            .map_err(map_zune_error)?;
        Ok((width, height))
    }

    /// Drop the decoded pixel views but keep the allocations for reuse.
    fn clear_outputs(&mut self) {
        self.rgb.clear();
        self.rgba.clear();
    }
}

impl Default for JpegDecoder {
    fn default() -> Self {
        Self::new()
    }
}

/// Read the declared dimensions of a JPEG frame **without decoding it**.
///
/// This is a marker scan only: it validates the SOI/EOI markers, rejects absurd
/// dimensions and returns `(width, height)`. No pixel buffers are allocated and
/// the decoder is not run, so it is safe and cheap to call on every frame.
///
/// Pipelines use it to size their one reusable output buffer before calling
/// [`JpegDecoder::decode_into`], which avoids ever materialising the internal
/// RGB/RGBA buffers of [`JpegDecoder::decode`] (worth several MB at 1080p).
///
/// # Errors
///
/// Same framing/limit errors as [`JpegDecoder::decode`]; additionally
/// [`DecodeError::Corrupt`] if the frame's marker structure does not declare
/// dimensions (which no real camera stream does).
pub fn probe_dimensions(jpeg: &[u8]) -> Result<(u32, u32), DecodeError> {
    preflight(jpeg)?;
    scan_jpeg_dimensions(jpeg)
        .ok_or_else(|| corrupt("JPEG frame does not declare its dimensions"))
}

impl fmt::Debug for JpegDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JpegDecoder")
            .field("rgb_len", &self.rgb.len())
            .field("rgba_len", &self.rgba.len())
            .finish()
    }
}

/// Build a `zune-jpeg` decoder for `jpeg` with our dimension cap applied and
/// the requested output colour space.
fn new_decoder(
    jpeg: &[u8],
    out_colorspace: ColorSpace,
) -> Result<ZuneDecoder<ZCursor<&[u8]>>, DecodeError> {
    let options = DecoderOptions::default()
        .set_max_width(MAX_DIMENSION as usize)
        .set_max_height(MAX_DIMENSION as usize)
        .jpeg_set_out_colorspace(out_colorspace);
    let mut decoder = ZuneDecoder::new_with_options(ZCursor::new(jpeg), options);
    decoder.decode_headers().map_err(map_zune_error)?;
    Ok(decoder)
}

/// Map a `zune-jpeg` error onto our public error type.
fn map_zune_error(err: DecodeErrors) -> DecodeError {
    match err {
        DecodeErrors::Unsupported(scheme) => DecodeError::Unsupported(format!("{scheme:?}")),
        other => DecodeError::Corrupt(other.to_string()),
    }
}

/// Validate the dimensions reported by `zune-jpeg` after its header pass.
fn checked_dimensions(dimensions: Option<(usize, usize)>) -> Result<(u32, u32), DecodeError> {
    let (width, height) =
        dimensions.ok_or_else(|| corrupt("JPEG headers decoded without reporting dimensions"))?;
    if width == 0 || height == 0 {
        return Err(corrupt("JPEG declares a zero width or height"));
    }
    if width > MAX_DIMENSION as usize || height > MAX_DIMENSION as usize {
        return Err(DecodeError::TooLarge {
            width: width as u32,
            height: height as u32,
        });
    }
    Ok((width as u32, height as u32))
}

/// Cheap pre-flight validation of one encoded frame.
///
/// Three things are checked before `zune-jpeg` is allowed to run, all by reading
/// only a few bytes of the marker structure:
///
/// 1. the frame starts with the JPEG SOI marker and ends with the EOI marker
///    (truncated frames are rejected here instead of being decoded into
///    garbage — `zune-jpeg` itself silently pads missing data);
/// 2. the declared dimensions are inside [`MAX_DIMENSION`], so absurd headers
///    cannot drive any allocation;
/// 3. the dimensions are non-zero.
///
/// Files whose marker structure cannot be scanned are not rejected here;
/// `zune-jpeg` reports those as corrupt.
fn preflight(jpeg: &[u8]) -> Result<(), DecodeError> {
    if jpeg.len() < 4 {
        return Err(corrupt("not a JPEG frame: too short"));
    }
    if jpeg[0] != 0xFF || jpeg[1] != 0xD8 {
        return Err(corrupt("not a JPEG frame: missing SOI marker (FF D8)"));
    }
    // The phone sends one complete JPEG per length-prefixed frame; a stream
    // that lost bytes is rejected rather than shown as a corrupt image.
    if jpeg[jpeg.len() - 2] != 0xFF || jpeg[jpeg.len() - 1] != 0xD9 {
        return Err(corrupt(
            "truncated JPEG frame: missing EOI marker (FF D9) at the end",
        ));
    }

    if let Some((width, height)) = scan_jpeg_dimensions(jpeg) {
        if width == 0 || height == 0 {
            return Err(corrupt("JPEG declares a zero width or height"));
        }
        if width > MAX_DIMENSION || height > MAX_DIMENSION {
            return Err(DecodeError::TooLarge { width, height });
        }
    }
    Ok(())
}

/// Size in bytes of the RGB8 buffer for a validated frame size.
fn rgb_buffer_size(width: u32, height: u32) -> Result<usize, DecodeError> {
    pixel_count(width, height)?
        .checked_mul(3)
        .ok_or_else(|| corrupt("frame size overflows the address space"))
}

/// Size in bytes of the RGBA8 buffer for a validated frame size.
fn rgba_buffer_size(width: u32, height: u32) -> Result<usize, DecodeError> {
    pixel_count(width, height)?
        .checked_mul(4)
        .ok_or_else(|| corrupt("frame size overflows the address space"))
}

/// Pixel count for a validated frame size.
fn pixel_count(width: u32, height: u32) -> Result<usize, DecodeError> {
    (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| corrupt("frame size overflows the address space"))
}

/// Grow or shrink `buf` to exactly `len` bytes, keeping its allocation.
///
/// Growth uses `try_reserve_exact` so a hostile-but-in-limit frame that cannot
/// be allocated is reported as an error instead of aborting the process.
fn ensure_len(buf: &mut Vec<u8>, len: usize) -> Result<(), DecodeError> {
    match buf.len().cmp(&len) {
        std::cmp::Ordering::Equal => Ok(()),
        std::cmp::Ordering::Greater => {
            buf.truncate(len);
            Ok(())
        }
        std::cmp::Ordering::Less => {
            buf.try_reserve_exact(len - buf.len()).map_err(|_| {
                corrupt(format!(
                    "could not allocate {len} bytes for the decoder scratch buffers"
                ))
            })?;
            buf.resize(len, 0);
            Ok(())
        }
    }
}

/// Shorthand for [`DecodeError::Corrupt`].
fn corrupt(message: impl Into<String>) -> DecodeError {
    DecodeError::Corrupt(message.into())
}

/// Whether `marker` introduces a Start Of Frame segment (and therefore carries
/// the image dimensions).
fn is_start_of_frame(marker: u8) -> bool {
    matches!(
        marker,
        // Baseline, extended sequential, progressive, lossless.
        0xC0..=0xC3
        // Differential variants.
        | 0xC5..=0xC7
        | 0xC9..=0xCB
        | 0xCD..=0xCF
    )
}

/// Scan the JPEG marker structure for the frame size without decoding anything.
///
/// Returns `None` for anything that is not a recognisable JPEG header (wrong
/// SOI, missing SOF, truncated segment); callers let `zune-jpeg` produce the
/// actual error for those. Only the marker structure is walked — entropy-coded
/// data is never touched, so this is a handful of memory reads even for a
/// multi-megabyte frame.
fn scan_jpeg_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }

    let mut pos = 2usize;
    while pos + 1 < data.len() {
        // Markers may be padded with any number of 0xFF fill bytes. Bytes that
        // are not 0xFF are skipped so a stray byte cannot wedge the scan; the
        // position strictly advances in every iteration.
        if data[pos] != 0xFF {
            pos += 1;
            continue;
        }
        pos += 1;
        while pos < data.len() && data[pos] == 0xFF {
            pos += 1;
        }
        let marker = *data.get(pos)?;
        pos += 1;

        // Markers without a length field.
        if matches!(marker, 0x01 | 0xD0..=0xD7 | 0xD8) {
            continue;
        }
        // End of image before any frame header: not a usable JPEG.
        if marker == 0xD9 {
            return None;
        }

        let length = u16::from_be_bytes([*data.get(pos)?, *data.get(pos + 1)?]) as usize;
        // A segment length of 2 or more counts itself but no payload; anything
        // less is corrupt.
        if length < 2 {
            return None;
        }
        let segment_end = pos.checked_add(length)?;
        if segment_end > data.len() {
            return None;
        }

        if is_start_of_frame(marker) {
            // SOFn payload: length(2) precision(1) height(2) width(2) ...
            if length < 7 {
                return None;
            }
            let height = u32::from(u16::from_be_bytes([data[pos + 3], data[pos + 4]]));
            let width = u32::from(u16::from_be_bytes([data[pos + 5], data[pos + 6]]));
            return Some((width, height));
        }

        pos = segment_end;
    }
    None
}

/// Convert tightly packed RGB8 to tightly packed RGBA8 (alpha set to opaque).
///
/// At most `min(src.len() / 3, dst.len() / 4)` pixels are converted — a short
/// `dst` is truncated, a short `src` is ignored — so this never panics on
/// mismatched buffers. The main decode path always calls it with matching,
/// exactly sized buffers.
///
/// # Example
///
/// ```
/// use dcam_codec::rgb_to_rgba;
///
/// let mut rgba = [0u8; 8];
/// rgb_to_rgba(&[255, 0, 0, 0, 255, 0], &mut rgba);
/// assert_eq!(rgba, [255, 0, 0, 255, 0, 255, 0, 255]);
/// ```
pub fn rgb_to_rgba(src: &[u8], dst: &mut [u8]) {
    let pixels = core::cmp::min(src.len() / 3, dst.len() / 4);
    let src = &src[..pixels * 3];
    let dst = &mut dst[..pixels * 4];

    // Convert eight pixels per iteration (24 source bytes -> 32 destination
    // bytes). Building each pixel as one 32-bit word and storing it with a
    // single 4-byte write is roughly twice as fast as per-channel byte stores:
    // the compiler turns the fixed-size block into a vector shuffle + store.
    const BLOCK: usize = 8;
    let mut i = 0usize;
    while i + BLOCK <= pixels {
        let s = &src[i * 3..i * 3 + BLOCK * 3];
        let mut words = [0u32; BLOCK];
        for k in 0..BLOCK {
            words[k] = (s[3 * k] as u32)
                | ((s[3 * k + 1] as u32) << 8)
                | ((s[3 * k + 2] as u32) << 16)
                | 0xFF00_0000;
        }
        write_words(&mut dst[i * 4..i * 4 + BLOCK * 4], &words);
        i += BLOCK;
    }
    while i < pixels {
        dst[i * 4] = src[i * 3];
        dst[i * 4 + 1] = src[i * 3 + 1];
        dst[i * 4 + 2] = src[i * 3 + 2];
        dst[i * 4 + 3] = 255;
        i += 1;
    }
}

/// Convert tightly packed RGB8 to tightly packed BGRA8 — the byte order of
/// DirectShow `RGB32` (`B,G,R,X` in memory) and of the `dcam-shm` frame
/// format. The fourth byte (X) is written as opaque.
///
/// Length handling is identical to [`rgb_to_rgba`]: never panics on mismatched
/// buffers.
///
/// # Example
///
/// ```
/// use dcam_codec::rgb_to_bgra;
///
/// let mut bgra = [0u8; 4];
/// rgb_to_bgra(&[10, 20, 30], &mut bgra);
/// assert_eq!(bgra, [30, 20, 10, 255]);
/// ```
pub fn rgb_to_bgra(src: &[u8], dst: &mut [u8]) {
    let pixels = core::cmp::min(src.len() / 3, dst.len() / 4);
    let src = &src[..pixels * 3];
    let dst = &mut dst[..pixels * 4];

    const BLOCK: usize = 8;
    let mut i = 0usize;
    while i + BLOCK <= pixels {
        let s = &src[i * 3..i * 3 + BLOCK * 3];
        let mut words = [0u32; BLOCK];
        for k in 0..BLOCK {
            words[k] = (s[3 * k + 2] as u32)
                | ((s[3 * k + 1] as u32) << 8)
                | ((s[3 * k] as u32) << 16)
                | 0xFF00_0000;
        }
        write_words(&mut dst[i * 4..i * 4 + BLOCK * 4], &words);
        i += BLOCK;
    }
    while i < pixels {
        dst[i * 4] = src[i * 3 + 2];
        dst[i * 4 + 1] = src[i * 3 + 1];
        dst[i * 4 + 2] = src[i * 3];
        dst[i * 4 + 3] = 255;
        i += 1;
    }
}

/// Store `words` as little-endian bytes into `dst` (which must be exactly
/// `words.len() * 4` bytes long).
#[inline]
fn write_words(dst: &mut [u8], words: &[u32]) {
    debug_assert_eq!(dst.len(), words.len() * 4);
    let (chunks, _) = dst.as_chunks_mut::<4>();
    for (chunk, word) in chunks.iter_mut().zip(words.iter()) {
        *chunk = word.to_le_bytes();
    }
}

/// Swizzle RGBA8 to BGRA8 in place (alpha byte untouched).
///
/// This is the copy-path helper for the shared-memory producer: after a RGBA
/// decode, the frame can be turned into the DirectShow `RGB32` byte order
/// without allocating a second buffer.
///
/// Operates on whole 4-byte pixels; trailing bytes (if any) are left as-is.
///
/// # Example
///
/// ```
/// use dcam_codec::rgba_to_bgra_in_place;
///
/// let mut pixels = [255u8, 0, 0, 255, 0, 255, 0, 128];
/// rgba_to_bgra_in_place(&mut pixels);
/// assert_eq!(pixels, [0, 0, 255, 255, 0, 255, 0, 128]);
/// ```
pub fn rgba_to_bgra_in_place(buf: &mut [u8]) {
    let (pixels, _) = buf.as_chunks_mut::<4>();
    for pixel in pixels {
        // Read the four bytes as one little-endian word; the byte swap is a
        // couple of masks on a 32-bit register.
        let value = u32::from_le_bytes(*pixel);
        // RGBA -> swap the R and B byte lanes, keep G and A where they are.
        let swapped =
            (value & 0xFF00_FF00) | ((value & 0x0000_00FF) << 16) | ((value & 0x00FF_0000) >> 16);
        *pixel = swapped.to_le_bytes();
    }
}

#[cfg(test)]
mod tests;
