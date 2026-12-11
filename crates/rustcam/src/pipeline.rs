//! Network -> decode -> preview + virtual-camera pipeline.
//!
//! Three threads, each with exactly one job:
//!
//! ```text
//! dcam-proto reader  --> Latest<Frame>         (drops stale compressed frames)
//! decode thread      --> Latest<PreviewFrame>  (drops stale decoded frames)
//!                    --> dcam-shm Producer     (BGRA for the DirectShow filter)
//! ```
//!
//! Nothing ever queues: if the GUI or the decoder falls behind, the older frame
//! is overwritten. That keeps end-to-end latency at roughly
//! `network + jpeg decode + vsync` instead of growing without bound.
//!
//! Memory design: **one** full-resolution frame buffer circulates between the
//! decoder and the GUI. The decoder writes RGBA into it, converts it in place to
//! BGRA for the virtual camera (DirectShow RGB32), publishes it to shared
//! memory, and then hands the very same buffer to the preview slot; the GUI
//! uploads it to a texture and sends the buffer back. When the window is hidden
//! in the tray nothing consumes preview frames, so publishing is skipped
//! entirely and the buffer simply stays in the decode thread.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use dcam_codec::JpegDecoder;
use dcam_proto::{Event, Frame, Latest, StreamConfig, VideoClient};
use dcam_shm::Producer;

/// Nominal framerate written into the shared-memory header. The stream itself is
/// push-based; this only tells the filter how often to re-push a held frame.
pub const NOMINAL_FPS: u32 = 30;

/// A decoded frame ready for the GUI.
///
/// `pixels` is 4 bytes per pixel. It is RGBA unless the virtual-camera path ran
/// for this frame, in which case the buffer was converted in place and `bgra`
/// is true.
pub struct PreviewFrame {
    pub width: u32,
    pub height: u32,
    pub seq: u64,
    pub pixels: Vec<u8>,
    pub bgra: bool,
    /// JPEG decode time for this frame, milliseconds.
    pub decode_ms: f32,
    /// Age of the compressed frame when it finished decoding (network+pipeline).
    pub age_ms: f32,
}

#[derive(Default)]
pub struct PipelineStats {
    pub decoded: AtomicU64,
    pub decode_failures: AtomicU64,
    pub shm_frames: AtomicU64,
    pub decode_us: AtomicU64,
    pub frame_w: AtomicU64,
    pub frame_h: AtomicU64,
}

/// Client-side mirror/flip toggles (the phone does not do this for us).
#[derive(Clone, Default)]
pub struct Flip {
    pub horizontal: Arc<AtomicBool>,
    pub vertical: Arc<AtomicBool>,
}

impl Flip {
    pub fn set(&self, horizontal: bool, vertical: bool) {
        self.horizontal.store(horizontal, Ordering::Relaxed);
        self.vertical.store(vertical, Ordering::Relaxed);
    }

    pub fn get(&self) -> (bool, bool) {
        (
            self.horizontal.load(Ordering::Relaxed),
            self.vertical.load(Ordering::Relaxed),
        )
    }
}

pub struct Pipeline {
    pub preview: Arc<Latest<PreviewFrame>>,
    pub events: Receiver<Event>,
    pub stats: Arc<PipelineStats>,
    pub flip: Flip,
    pub client: VideoClient,
    decode: Option<JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    recycle: Sender<Vec<u8>>,
    /// False while the window is hidden: the decoder then skips preview frames
    /// instead of building and recycling full-resolution buffers nothing reads.
    preview_wanted: Arc<AtomicBool>,
    /// Called (from the decode thread) when a new preview frame is published, so
    /// the GUI repaints on frame arrival instead of polling at display rate.
    wake: Arc<Mutex<Option<Box<dyn Fn() + Send + Sync>>>>,
}

impl Pipeline {
    /// Start streaming. When `publish_shm` is set the decoder also feeds the
    /// virtual-camera shared-memory channel, resizing it if the phone answers
    /// with a different resolution than we asked for.
    pub fn start(cfg: StreamConfig, publish_shm: bool) -> Self {
        let mut client = VideoClient::spawn(cfg.clone());
        let events = client.take_events();
        let preview: Arc<Latest<PreviewFrame>> = Arc::new(Latest::new());
        let stats = Arc::new(PipelineStats::default());
        let flip = Flip::default();
        let stop = Arc::new(AtomicBool::new(false));
        let preview_wanted = Arc::new(AtomicBool::new(true));
        let wake: Arc<Mutex<Option<Box<dyn Fn() + Send + Sync>>>> = Arc::new(Mutex::new(None));
        let (recycle, recycle_rx) = mpsc::channel::<Vec<u8>>();

        let producer: Arc<Mutex<Option<Producer>>> = Arc::new(Mutex::new(if publish_shm {
            let p = Producer::create(cfg.width, cfg.height, NOMINAL_FPS);
            if let Err(e) = &p {
                crate::logln!("shm producer create failed: {e}");
            }
            p.ok()
        } else {
            None
        }));

        let stream_frames = client.frames().clone();
        let frame_recycle = client.recycle();
        let decode = {
            let preview = preview.clone();
            let stats = stats.clone();
            let stop = stop.clone();
            let flip = flip.clone();
            let preview_wanted = preview_wanted.clone();
            let wake = wake.clone();
            thread::Builder::new()
                .name("dcam-decode".into())
                .stack_size(512 * 1024)
                .spawn(move || {
                    decode_loop(
                        stream_frames,
                        preview,
                        stats,
                        stop,
                        recycle_rx,
                        producer,
                        flip,
                        publish_shm,
                        frame_recycle,
                        preview_wanted,
                        wake,
                    )
                })
                .expect("spawn decode thread")
        };

        Self {
            preview,
            events,
            stats,
            flip,
            client,
            decode: Some(decode),
            stop,
            recycle,
            preview_wanted,
            wake,
        }
    }

    /// Hand a consumed preview buffer back for reuse.
    pub fn recycle(&self) -> Sender<Vec<u8>> {
        self.recycle.clone()
    }

    /// Register a callback that the decode thread calls whenever a preview frame
    /// is published (used to wake the GUI instead of polling).
    pub fn set_wake(&self, wake: Option<Box<dyn Fn() + Send + Sync>>) {
        *self.wake.lock().unwrap_or_else(|e| e.into_inner()) = wake;
    }

    /// Tell the pipeline whether a GUI is actually showing frames.
    pub fn set_preview_wanted(&self, wanted: bool) {
        self.preview_wanted.store(wanted, Ordering::Relaxed);
    }

    pub fn control(&mut self, code: dcam_proto::Ctl, value: Option<String>) {
        self.client.control(code, value);
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.decode.take() {
            let _ = h.join();
        }
        self.client.stop();
        // Drop whatever the GUI still held; the pipeline is not reusable.
        self.preview.take();
    }

    pub fn size(&self) -> (u32, u32) {
        (
            self.stats.frame_w.load(Ordering::Relaxed) as u32,
            self.stats.frame_h.load(Ordering::Relaxed) as u32,
        )
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Mirror / flip a packed 4-byte-pixel image in place (no second image buffer).
fn flip_in_place(buf: &mut [u8], w: usize, h: usize, fh: bool, fv: bool, row_tmp: &mut Vec<u8>) {
    let stride = w * 4;
    if fv {
        for y in 0..h / 2 {
            let top = y * stride;
            let bottom = (h - 1 - y) * stride;
            row_tmp.clear();
            row_tmp.extend_from_slice(&buf[top..top + stride]);
            buf.copy_within(bottom..bottom + stride, top);
            buf[bottom..bottom + stride].copy_from_slice(row_tmp);
        }
    }
    if fh {
        for y in 0..h {
            let row = &mut buf[y * stride..y * stride + stride];
            let mut lo = 0usize;
            let mut hi = w.saturating_sub(1);
            while lo < hi {
                let (a, b) = (lo * 4, hi * 4);
                for k in 0..4 {
                    row.swap(a + k, b + k);
                }
                lo += 1;
                hi -= 1;
            }
        }
    }
}

/// Resize the frame buffer to an exact byte length.
///
/// Shrinking also releases the allocation when it would otherwise keep a much
/// larger block resident (e.g. the phone switched from 1080p to 720p).
fn resize_buf(buf: &mut Vec<u8>, need: usize) {
    if need < buf.len() {
        buf.truncate(need);
        if need.saturating_mul(2) < buf.capacity() {
            buf.shrink_to_fit();
        }
    } else if buf.len() != need {
        buf.resize(need, 0);
    }
}

/// Decode one JPEG into the single circulating frame buffer.
///
/// Always uses [`JpegDecoder::decode_into`]; the frame size is learned with
/// [`dcam_codec::probe_dimensions`] (a marker scan, no pixel buffers) instead of
/// the buffered `decode()` path. That means the decoder's internal RGB/RGBA
/// buffers are never allocated — worth ~6 MB at 720p and ~14 MB at 1080p.
fn decode_frame(
    decoder: &mut JpegDecoder,
    buf: &mut Vec<u8>,
    known: &mut Option<(u32, u32)>,
    jpeg: &[u8],
) -> Result<(u32, u32), dcam_codec::DecodeError> {
    if let Some((w, h)) = *known {
        resize_buf(buf, (w as usize) * (h as usize) * 4);
        if let Ok(dims) = decoder.decode_into(jpeg, buf) {
            *known = Some(dims);
            return Ok(dims);
        }
        // Either the resolution changed under us or the frame is corrupt;
        // re-probing tells the two apart cheaply.
    }

    let (w, h) = dcam_codec::probe_dimensions(jpeg)?;
    *known = Some((w, h));
    resize_buf(buf, (w as usize) * (h as usize) * 4);
    let dims = decoder.decode_into(jpeg, buf)?;
    *known = Some(dims);
    Ok(dims)
}

#[allow(clippy::too_many_arguments)]
fn decode_loop(
    stream_frames: Arc<Latest<Frame>>,
    preview: Arc<Latest<PreviewFrame>>,
    stats: Arc<PipelineStats>,
    stop: Arc<AtomicBool>,
    recycle_rx: Receiver<Vec<u8>>,
    producer: Arc<Mutex<Option<Producer>>>,
    flip: Flip,
    shm_enabled: bool,
    frame_recycle: Sender<Vec<u8>>,
    preview_wanted: Arc<AtomicBool>,
    wake: Arc<Mutex<Option<Box<dyn Fn() + Send + Sync>>>>,
) {
    let mut decoder = JpegDecoder::new();
    let mut seen: u64 = 0;
    let mut buf: Vec<u8> = Vec::new();
    let mut row_tmp: Vec<u8> = Vec::new();
    let mut known_dims: Option<(u32, u32)> = None;
    let mut failures: u64 = 0;
    let mut last_shm_state = false;

    while !stop.load(Ordering::Relaxed) {
        let Some((version, frame)) = stream_frames.take_newer(seen, Duration::from_millis(100))
        else {
            continue;
        };
        seen = version;
        let Frame {
            data,
            seq,
            received_at,
        } = frame;

        let t0 = Instant::now();

        let (w, h) = match decode_frame(&mut decoder, &mut buf, &mut known_dims, &data) {
            Ok(dims) => dims,
            Err(e) => {
                failures += 1;
                stats.decode_failures.fetch_add(1, Ordering::Relaxed);
                // A broken phone stream would otherwise flood the log.
                if failures <= 3 || failures % 100 == 0 {
                    crate::logln!("decode failed (#{failures}, {} bytes): {e:?}", data.len());
                }
                let _ = frame_recycle.send(data);
                continue;
            }
        };
        let decode_ms = t0.elapsed().as_secs_f32() * 1000.0;
        stats
            .decode_us
            .store((decode_ms * 1000.0) as u64, Ordering::Relaxed);
        stats.frame_w.store(w as u64, Ordering::Relaxed);
        stats.frame_h.store(h as u64, Ordering::Relaxed);

        let (fh, fv) = flip.get();
        if fh || fv {
            flip_in_place(&mut buf, w as usize, h as usize, fh, fv, &mut row_tmp);
        }

        // --- virtual camera path -------------------------------------------
        // Convert the frame buffer to BGRA in place and publish it. No second
        // full-size copy is kept around.
        let mut bgra = false;
        if shm_enabled {
            let mut guard = producer.lock().unwrap_or_else(|e| e.into_inner());
            let recreate = match guard.as_ref() {
                Some(p) => p.header().width != w || p.header().height != h,
                None => true,
            };
            if recreate {
                *guard = Producer::create(w, h, NOMINAL_FPS).ok();
            }
            if let Some(p) = guard.as_ref() {
                dcam_codec::rgba_to_bgra_in_place(&mut buf);
                bgra = true;
                if p.publish(&buf).is_ok() {
                    stats.shm_frames.fetch_add(1, Ordering::Relaxed);
                    if !last_shm_state {
                        crate::logln!("shm: publishing {}x{} BGRA", w, h);
                        last_shm_state = true;
                    }
                }
            } else {
                last_shm_state = false;
            }
        }

        // --- preview path ---------------------------------------------------
        if preview_wanted.load(Ordering::Relaxed) {
            let out = PreviewFrame {
                width: w,
                height: h,
                seq,
                pixels: std::mem::take(&mut buf),
                bgra,
                decode_ms,
                age_ms: received_at.elapsed().as_secs_f32() * 1000.0,
            };
            match preview.publish(out) {
                Some(old) => buf = old.pixels,
                None => {
                    if let Ok(recycled) = recycle_rx.try_recv() {
                        buf = recycled;
                    }
                }
            }
            // Tell the GUI there is something new to draw, so it repaints on
            // frame arrival instead of polling the clock.
            let wake = wake.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(wake) = wake.as_ref() {
                wake();
            }
        } else {
            // Nobody is looking at the preview: keep the buffer, drop stale ones.
            while recycle_rx.try_recv().is_ok() {}
        }
        stats.decoded.fetch_add(1, Ordering::Relaxed);
        // The compressed buffer is no longer needed; the reader reuses it.
        let _ = frame_recycle.send(data);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_conversion_in_place() {
        let mut buf = vec![1u8, 2, 3, 255, 10, 20, 30, 255];
        dcam_codec::rgba_to_bgra_in_place(&mut buf);
        assert_eq!(buf, vec![3, 2, 1, 255, 30, 20, 10, 255]);
    }

    /// Reference implementation: build the flipped image from scratch.
    fn reference_flip(src: &[u8], w: usize, h: usize, fh: bool, fv: bool) -> Vec<u8> {
        let mut out = vec![0u8; src.len()];
        for y in 0..h {
            for x in 0..w {
                let sx = if fh { w - 1 - x } else { x };
                let sy = if fv { h - 1 - y } else { y };
                let s = (sy * w + sx) * 4;
                let d = (y * w + x) * 4;
                out[d..d + 4].copy_from_slice(&src[s..s + 4]);
            }
        }
        out
    }

    fn checker(w: usize, h: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                v.extend_from_slice(&[(x * 7 + y) as u8, x as u8, y as u8, 255]);
            }
        }
        v
    }

    #[test]
    fn flip_in_place_matches_reference() {
        let mut tmp = Vec::new();
        for (w, h) in [(2usize, 2usize), (3, 3), (5, 3), (3, 5), (1, 4), (4, 1)] {
            for (fh, fv) in [(true, true), (true, false), (false, true), (false, false)] {
                let src = checker(w, h);
                let expected = reference_flip(&src, w, h, fh, fv);
                let mut got = src.clone();
                flip_in_place(&mut got, w, h, fh, fv, &mut tmp);
                assert_eq!(got, expected, "flip {fh}/{fv} at {w}x{h}");
            }
        }
    }

    #[test]
    fn flip_none_is_identity() {
        let src = checker(4, 3);
        let mut got = src.clone();
        let mut tmp = Vec::new();
        flip_in_place(&mut got, 4, 3, false, false, &mut tmp);
        assert_eq!(got, src);
    }
}
