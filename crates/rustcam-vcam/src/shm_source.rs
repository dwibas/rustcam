//! Shared-memory frame source: consumes the `dcam-shm` channel published by
//! the `rustcam` app.
//!
//! Enabled by the crate's default `shm` feature. The [`ShmSource`] attaches to
//! the frozen section-3 channel (`Local\RustCam.Frame.v1`), copies the newest
//! BGRA8 frame and letterboxes/crops it into the DirectShow-negotiated size.
//!
//! Robustness rules implemented here:
//! * The named event is auto-reset and wakes only one waiter, so we call
//!   `wait(15)` and then `read_latest` unconditionally (contract §3 note).
//! * If the producer stops publishing, the animated test pattern takes over
//!   after [`FALLBACK_AFTER`] so capture never freezes.
//! * The consumer is dropped after a longer producer outage and periodically
//!   re-opened, so a restarted app may recreate/grow the channel (the kernel
//!   cannot grow a mapping held by a stale consumer).
//! * The consumer is also dropped when the filter stops: the worker thread owns
//!   the source and exits on `Stop`, which releases the mapping handle.

use std::time::{Duration, Instant};

use dcam_shm::{Consumer, FORMAT_BGRA8};

use crate::media_type::VideoFormat;
use crate::source::{blit_letterbox, TestPattern};

/// After this long without a new shared-memory frame, show the test pattern.
const FALLBACK_AFTER: Duration = Duration::from_millis(1500);
/// After this long, drop the consumer so a restarted producer can recreate the
/// mapping with a different geometry.
const RECONNECT_AFTER: Duration = Duration::from_millis(3000);
/// Minimum time between channel-open attempts while no producer is running.
const REOPEN_INTERVAL: Duration = Duration::from_secs(2);
/// Blocking wait for one publish event per streaming tick (the worker paces at
/// 30 fps, so this must stay well below one frame interval).
const FRAME_WAIT_MS: u32 = 15;

/// Returns the geometry advertised by a running producer, if any.
pub fn detect_format() -> Option<VideoFormat> {
    let consumer = Consumer::open().ok()?;
    format_of(&consumer)
}

fn format_of(consumer: &Consumer) -> Option<VideoFormat> {
    let header = consumer.header();
    let format = VideoFormat::new(header.width, header.height);
    // The frozen contract guarantees stride == width * 4 for BGRA8.
    if header.format == FORMAT_BGRA8
        && format.is_usable()
        && header.stride as usize == format.stride() as usize
    {
        Some(format)
    } else {
        None
    }
}

/// A live consumer of the `dcam-shm` channel.
pub struct ShmSource {
    target: VideoFormat,
    consumer: Option<Consumer>,
    /// Producer frame buffer (`stride * height` of the current producer).
    scratch: Vec<u8>,
    source_format: VideoFormat,
    last_frame_at: Instant,
    reconnect_at: Instant,
    /// Fallback pattern used while the producer is silent.
    fallback: TestPattern,
}

impl ShmSource {
    /// Attaches to a running producer. Returns `None` when the channel does not
    /// exist or advertises an unsupported format.
    pub fn new(target: VideoFormat) -> Option<Self> {
        let consumer = Consumer::open().ok()?;
        let source_format = format_of(&consumer)?;
        let scratch = vec![0u8; source_format.frame_bytes()];
        Some(Self {
            target,
            consumer: Some(consumer),
            scratch,
            source_format,
            last_frame_at: Instant::now(),
            reconnect_at: Instant::now() + REOPEN_INTERVAL,
            fallback: TestPattern::new(target),
        })
    }

    /// Tries to (re)attach or resize the scratch buffer to the current header.
    fn refresh_consumer(&mut self) {
        if self.consumer.is_none() && Instant::now() >= self.reconnect_at {
            self.reconnect_at = Instant::now() + REOPEN_INTERVAL;
            if let Ok(consumer) = Consumer::open() {
                if let Some(format) = format_of(&consumer) {
                    self.ensure_scratch(format);
                    self.source_format = format;
                    self.consumer = Some(consumer);
                    self.last_frame_at = Instant::now();
                }
            }
        }

        if let Some(consumer) = self.consumer.as_ref() {
            if let Some(format) = format_of(consumer) {
                if format != self.source_format {
                    self.ensure_scratch(format);
                    self.source_format = format;
                }
            }
        }
    }

    fn ensure_scratch(&mut self, format: VideoFormat) {
        let needed = format.frame_bytes();
        if self.scratch.len() < needed {
            self.scratch.resize(needed, 0);
        }
    }

    /// Fills `canvas` (target size, top-down BGRA) with the newest producer
    /// frame, or the fallback pattern when the producer is silent.
    ///
    /// Returns `true` when the canvas content changed.
    pub fn update(&mut self, canvas: &mut [u8], seq: u64) -> bool {
        self.refresh_consumer();

        let mut got_frame = false;
        if let Some(consumer) = self.consumer.as_ref() {
            // Auto-reset event: consume one wake-up, then always poll the slots.
            let _signalled = consumer.wait(FRAME_WAIT_MS);
        }
        if let Some(consumer) = self.consumer.as_mut() {
            let scratch_len = self.scratch.len();
            if let Some(info) = consumer.read_latest(&mut self.scratch[..scratch_len]) {
                let src = VideoFormat::new(info.width, info.height);
                if src.is_usable()
                    && src == self.source_format
                    && info.stride as usize == src.stride() as usize
                {
                    if src == self.target {
                        canvas[..src.frame_bytes()]
                            .copy_from_slice(&self.scratch[..src.frame_bytes()]);
                    } else {
                        blit_letterbox(
                            &self.scratch[..src.frame_bytes()],
                            src.width as usize,
                            src.height as usize,
                            canvas,
                            self.target.width as usize,
                            self.target.height as usize,
                        );
                    }
                    self.last_frame_at = Instant::now();
                    got_frame = true;
                }
            }
        }

        if got_frame {
            return true;
        }

        let silent_for = self.last_frame_at.elapsed();
        if silent_for >= RECONNECT_AFTER {
            // Drop the mapping so the app can recreate/grow the channel.
            self.consumer = None;
            self.reconnect_at = Instant::now() + REOPEN_INTERVAL;
            self.last_frame_at = Instant::now();
        }
        if silent_for >= FALLBACK_AFTER {
            // Keep capture alive with the animated test pattern.
            self.fallback.render(seq);
            self.fallback.copy_into(canvas);
            return true;
        }
        false
    }
}
