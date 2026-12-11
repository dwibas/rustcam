//! Consumer half of the shared-memory frame channel.
//!
//! A [`Consumer`] attaches to an existing channel (created by a [`crate::Producer`]
//! in another process, usually the `rustcam` app), waits on the named
//! auto-reset event, and copies frames out of the triple-buffered ring. The
//! copy path allocates nothing and never blocks on the producer.
//!
//! # Torn frames and restarts
//!
//! Every slot carries a seqlock. [`Consumer::read_latest`] retries a bounded
//! number of times if the slot's sequence changes while it is copying, and
//! returns `None` when no complete newer frame is available. That also covers:
//!
//! * a producer that dies mid-copy (the busily-written slot is simply skipped),
//! * a producer that exits and restarts: the restarted producer carries the
//!   frame counter forward when possible, so reading resumes immediately; if the
//!   counter did regress (crash during (re)initialisation), the consumer detects
//!   the regression and accepts the new generation,
//! * a producer that is missing entirely when [`Consumer::open`] is called
//!   (that returns `io::ErrorKind::NotFound`).

use core::cell::Cell;
use core::fmt;
use core::sync::atomic::Ordering;
use std::io;
use std::thread;
use std::time::{Duration, Instant};

use crate::ffi::{self, Event, Mapping};
use crate::header::{Header, EVENT_NAME, HEADER_SIZE, MAP_NAME};
use crate::layout::Layout;

/// Metadata of the frame returned by [`Consumer::read_latest`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameInfo {
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Bytes per row (`width * 4`).
    pub stride: u32,
    /// Producer frame sequence number (1-based, resets when a producer restarts).
    pub seq: u64,
    /// Producer timestamp of the frame, in producer-clock milliseconds.
    pub ts_ms: u64,
}

impl FrameInfo {
    /// Number of bytes in this frame's pixel buffer (`stride * height`).
    #[inline]
    pub fn frame_bytes(&self) -> usize {
        self.stride as usize * self.height as usize
    }
}

/// Attaches to an existing shared-memory frame channel and reads frames.
///
/// One consumer per process/thread is the normal case; a consumer may also be
/// kept alive across producer restarts. It must be dropped to release its
/// mapping/event handles (and so that a restarted producer can grow the
/// channel).
pub struct Consumer {
    mapping: Mapping,
    event: Event,
    /// Last geometry validated by [`Consumer::read_latest`] (or `open`).
    layout: Cell<Layout>,
    /// Sequence number of the last successfully copied frame.
    last_seq: u64,
    /// Last `header.seq` observed, used to detect a producer restart (the new
    /// producer resets `header.seq` to 0).
    last_header_seq: u64,
}

/// How long [`Consumer::open`] retries while the channel header is not valid.
///
/// Covers the tiny window in which a producer has created the mapping but has
/// not published its magic yet; a channel that stays invalid is an error.
const OPEN_RETRY_BUDGET: Duration = Duration::from_millis(100);

/// Sleep between header validation retries in [`Consumer::open`].
const OPEN_RETRY_INTERVAL: Duration = Duration::from_millis(1);

/// Bounded seqlock retries inside [`Consumer::read_latest`].
const MAX_READ_ATTEMPTS: u32 = 8;

impl Consumer {
    /// Opens the existing channel.
    ///
    /// # Errors
    ///
    /// * [`io::ErrorKind::NotFound`] if no producer is currently running (no
    ///   mapping with the frozen name exists).
    /// * [`io::ErrorKind::InvalidData`] if the channel exists but its header is
    ///   not a valid `VERSION` 1 RustCam header (other version, foreign
    ///   geometry, mapping smaller than the header claims), or if the
    ///   frame-ready event cannot be opened.
    ///
    /// A consumer that wants to wait for a producer should retry `open()` (the
    /// DirectShow filter does this on its first `Run`, or falls back to its
    /// built-in test pattern).
    pub fn open() -> io::Result<Self> {
        // First map only the header: the mapping size is not known before the
        // header has been validated.
        let mut mapping = Mapping::open_existing(MAP_NAME, HEADER_SIZE)?
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;

        let layout = Self::wait_for_valid_layout(&mapping)?;

        if mapping.len() < layout.mapping_size {
            mapping
                .remap(layout.mapping_size)
                .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
        }

        // The producer may have restarted between validation and re-mapping;
        // only hand out a consumer that sees a complete, valid header.
        let layout = ffi::try_read_layout(mapping.header())
            .filter(|layout| layout.mapping_size <= mapping.len())
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;

        let event = Event::open(EVENT_NAME)?;

        let consumer = Self {
            mapping,
            event,
            layout: Cell::new(layout),
            last_seq: 0,
            last_header_seq: 0,
        };

        // Advisory accounting for diagnostics (`Header::readers`).
        consumer
            .mapping
            .header()
            .readers
            .fetch_add(1, Ordering::Relaxed);

        Ok(consumer)
    }

    /// The mapped channel header (live shared state).
    #[inline]
    pub fn header(&self) -> &Header {
        self.mapping.header()
    }

    /// Number of BGRA8 bytes in one frame (`stride * height`).
    ///
    /// Refreshed from the live header when the channel is valid, so it follows
    /// a producer restart that changes the frame size; falls back to the last
    /// validated geometry while the channel is between restarts.
    #[inline]
    pub fn frame_bytes(&self) -> usize {
        if let Some(layout) = ffi::try_read_layout(self.mapping.header())
            .filter(|layout| layout.mapping_size <= self.mapping.len())
        {
            self.layout.set(layout);
            layout.frame_bytes
        } else {
            self.layout.get().frame_bytes
        }
    }

    /// Waits up to `timeout_ms` milliseconds for the producer to publish.
    ///
    /// Returns `true` if the frame-ready event was signalled. Because the event
    /// is a named *auto-reset* event (frozen by the contract), each successful
    /// wait consumes one wake-up and only one waiter (thread/process) is woken
    /// per publish; a consumer that must never fall behind should poll
    /// [`Consumer::read_latest`] too.
    #[inline]
    pub fn wait(&self, timeout_ms: u32) -> bool {
        self.event.wait(timeout_ms)
    }

    /// Copies the newest frame into `dst` and returns its metadata, or `None`
    /// if there is no complete frame newer than the last one returned.
    ///
    /// `dst` must be at least [`Consumer::frame_bytes`] long; a shorter buffer
    /// makes the call return `None` (it never panics on a frame-size change).
    /// The copy is allocation free and never blocks on the producer.
    pub fn read_latest(&mut self, dst: &mut [u8]) -> Option<FrameInfo> {
        let header = self.mapping.header();
        let layout = ffi::try_read_layout(header)?;
        if layout.mapping_size > self.mapping.len() || dst.len() < layout.frame_bytes {
            return None;
        }

        // Detect a restarted producer: its frame counter starts over at 0, so a
        // decrease in `header.seq` means "accept the new generation".
        let header_seq = header.seq.load(Ordering::Acquire);
        if header_seq < self.last_header_seq {
            self.last_seq = 0;
        }
        self.last_header_seq = header_seq;
        self.layout.set(layout);

        for _ in 0..MAX_READ_ATTEMPTS {
            // Re-read `latest` every attempt: a retry may land after the
            // producer published a newer, complete slot.
            let latest = header.latest.load(Ordering::Acquire);
            if latest >= layout.slot_count {
                // Producer not publishing yet (or a corrupt/foreign header).
                return None;
            }
            let offset = layout.slot_offset(latest)?;
            let slot = self.mapping.slot_view(offset, layout.frame_bytes);

            // Seqlock read: skip slots that are being written, copy, then make
            // sure the slot was not rewritten while we copied.
            let raw_seq = slot.load_seq();
            if (raw_seq & 1) != 0 {
                continue;
            }
            let frame_seq = raw_seq >> 1;
            if frame_seq <= self.last_seq {
                return None; // newest complete frame already delivered
            }

            let ts_ms = slot.load_ts();
            slot.read_pixels(&mut dst[..layout.frame_bytes]);
            if slot.load_seq() != raw_seq {
                continue; // torn: the producer overwrote the slot during the copy
            }

            self.last_seq = frame_seq;
            return Some(FrameInfo {
                width: layout.width,
                height: layout.height,
                stride: layout.stride,
                seq: frame_seq,
                ts_ms,
            });
        }

        // Bounded retries exhausted (producer is publishing faster than we can
        // copy, or a slot is stuck "in progress"). Report "no new frame"; the
        // caller simply tries again.
        None
    }

    /// Waits (bounded) until the mapped header is a valid channel header.
    fn wait_for_valid_layout(mapping: &Mapping) -> io::Result<Layout> {
        let deadline = Instant::now() + OPEN_RETRY_BUDGET;
        loop {
            if let Some(layout) = ffi::try_read_layout(mapping.header()) {
                return Ok(layout);
            }
            if Instant::now() >= deadline {
                return Err(io::Error::from(io::ErrorKind::InvalidData));
            }
            thread::sleep(OPEN_RETRY_INTERVAL);
        }
    }
}

impl Drop for Consumer {
    fn drop(&mut self) {
        // Best effort: the producer may have restarted (or be gone), so the
        // counter is only advisory. Saturating because a producer restart can
        // reset it while consumers are still attached.
        let _ = self.mapping.header().readers.try_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |value| Some(value.saturating_sub(1)),
        );
    }
}

impl fmt::Debug for Consumer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Consumer")
            .field("width", &self.layout.get().width)
            .field("height", &self.layout.get().height)
            .field("frame_bytes", &self.layout.get().frame_bytes)
            .field("last_seq", &self.last_seq)
            .finish_non_exhaustive()
    }
}

/// Test-only hooks used to inspect internal state.
#[cfg(test)]
impl Consumer {
    /// Last frame sequence number successfully delivered.
    pub(crate) fn test_last_seq(&self) -> u64 {
        self.last_seq
    }

    /// Last `header.seq` observed.
    pub(crate) fn test_last_header_seq(&self) -> u64 {
        self.last_header_seq
    }
}
