//! Producer half of the shared-memory frame channel.
//!
//! A [`Producer`] owns the named file mapping and the named auto-reset event
//! and is the only writer of the channel. [`Producer::publish`] is the hot
//! path: it allocates nothing, takes no locks, and only performs atomic stores
//! plus one pixel copy into the shared mapping.

use core::fmt;
use core::sync::atomic::{fence, Ordering};
use std::io;
use std::time::Instant;

use crate::ffi::{self, Event, Mapping};
use crate::header::{Header, EVENT_NAME, MAP_NAME, SLOT_COUNT};
use crate::layout::Layout;

/// Creates the shared-memory frame channel and publishes BGRA8 frames into it.
///
/// There must be exactly one `Producer` per channel. The producer may publish
/// without any consumer attached; it just writes into the ring and signals the
/// event (which nobody waits on).
pub struct Producer {
    mapping: Mapping,
    event: Event,
    layout: Layout,
    slot_offsets: [usize; SLOT_COUNT as usize],
    start: Instant,
}

impl Producer {
    /// Creates (or re-creates, after a restart) the named channel for
    /// `width` x `height` BGRA8 frames at a nominal `fps`.
    ///
    /// When a previous channel with the same name is still alive (typically
    /// because a consumer process kept its handles open across a producer
    /// crash/restart), the mapping and event objects are re-used and the frame
    /// counter continues from where the previous producer stopped. If the new
    /// geometry is *larger* than the stale mapping object, creation fails with
    /// an error that names the stale consumer; same-size or smaller restarts
    /// always succeed.
    ///
    /// # Errors
    ///
    /// * [`io::ErrorKind::InvalidInput`] if a dimension is zero or exceeds
    ///   [`crate::MAX_DIMENSION`].
    /// * `Other`/OS errors if the mapping or event cannot be created. The one
    ///   recoverable case is a *stale consumer process* still holding the
    ///   previous mapping object while the new geometry is larger than the old
    ///   one: the error message says so and the caller may retry once the stale
    ///   consumer has detached.
    ///
    /// The channel is fully initialised (magic published last) before this
    /// function returns, so a consumer can never observe a half-written header.
    pub fn create(width: u32, height: u32, fps: u32) -> io::Result<Self> {
        let layout = Layout::new(width, height)
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;

        let mut slot_offsets = [0usize; SLOT_COUNT as usize];
        for (index, slot_offset) in slot_offsets.iter_mut().enumerate() {
            *slot_offset = layout
                .slot_offset(index as u32)
                .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        }

        // The event is created before the mapping: a consumer that sees the
        // mapping is then guaranteed to find the event as well.
        let event = Event::create(EVENT_NAME)?;
        let mapping = Mapping::create_or_reuse(MAP_NAME, layout.mapping_size)?;
        if mapping.len() < layout.mapping_size {
            return Err(io::Error::from(io::ErrorKind::OutOfMemory));
        }

        // A restarted producer carries the previous frame counter forward when
        // the old channel is still readable, so an already attached consumer
        // resumes on the very next publish instead of waiting for a reset
        // counter to catch up. If the old header was invalid (crash during
        // initialisation, foreign channel) the counter restarts at 0 and the
        // consumer's regression detection takes over.
        let initial_seq = match ffi::try_read_layout(mapping.header()) {
            Some(_) => ffi::read_raw_header(mapping.header()).seq,
            None => 0,
        };

        ffi::init_header(&mapping, &layout, fps, initial_seq);

        Ok(Self {
            mapping,
            event,
            layout,
            slot_offsets,
            start: Instant::now(),
        })
    }

    /// The mapped channel header (live shared state).
    #[inline]
    pub fn header(&self) -> &Header {
        self.mapping.header()
    }

    /// Number of BGRA8 bytes in one frame (`stride * height`).
    #[inline]
    pub fn frame_bytes(&self) -> usize {
        self.layout.frame_bytes
    }

    /// Publishes one frame.
    ///
    /// `bgra` must be exactly [`Producer::frame_bytes`] bytes of `B,G,R,X`
    /// pixels, rows top-down. The copy into the shared mapping is allocation
    /// free and lock free.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::InvalidInput`] if `bgra` has the wrong length. OS errors
    /// are only possible if the event handle was somehow invalidated.
    pub fn publish(&self, bgra: &[u8]) -> io::Result<()> {
        if bgra.len() != self.layout.frame_bytes {
            // `Error::from(kind)` does not allocate, keeping even the rejection
            // path off the heap.
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }

        let header = self.mapping.header();

        // Frame numbers are 1-based: 0 means "never published".
        let frame_seq = header.seq.load(Ordering::Relaxed) + 1;
        let slot_index = (frame_seq % u64::from(SLOT_COUNT)) as u32;
        let slot = self.mapping.slot_view(
            self.slot_offsets[slot_index as usize],
            self.layout.frame_bytes,
        );

        // Seqlock write: mark the slot busy, copy the pixels, then publish the
        // even (complete) sequence number. The fences make the ordering
        // explicit for architectures weaker than x86-64 as well.
        slot.store_seq((frame_seq << 1) | 1);
        fence(Ordering::SeqCst);
        slot.write_pixels(bgra);
        let ts_ms = self.start.elapsed().as_millis() as u64;
        slot.store_ts(ts_ms);
        fence(Ordering::SeqCst);
        slot.store_seq(frame_seq << 1);

        // Publish the frame index last: `latest` is the contract's "newest
        // complete slot", so it must not point at the new slot before the slot
        // itself is complete.
        header.write_ms.store(ts_ms, Ordering::Relaxed);
        header.seq.store(frame_seq, Ordering::Release);
        header.latest.store(slot_index, Ordering::Release);

        self.event.set()
    }
}

impl fmt::Debug for Producer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Producer")
            .field("width", &self.layout.width)
            .field("height", &self.layout.height)
            .field("frame_bytes", &self.layout.frame_bytes)
            .field("mapping_bytes", &self.layout.mapping_size)
            .field("seq", &self.header().seq.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

/// Test-only hooks used to drive the seqlock into otherwise unreachable states.
#[cfg(test)]
impl Producer {
    /// Layout of this channel.
    pub(crate) fn test_layout(&self) -> Layout {
        self.layout
    }

    /// Byte offset of slot `index` inside the mapping.
    pub(crate) fn test_slot_offset(&self, index: u32) -> usize {
        self.slot_offsets[index as usize]
    }

    /// Current raw seqlock word of slot `index`.
    pub(crate) fn test_slot_seq(&self, index: u32) -> u64 {
        self.mapping
            .slot_view(self.slot_offsets[index as usize], self.layout.frame_bytes)
            .load_seq()
    }

    /// Overwrites the raw seqlock word of slot `index` (to simulate a torn
    /// write or a partially complete slot).
    pub(crate) fn test_set_slot_seq(&self, index: u32, value: u64) {
        self.mapping
            .slot_view(self.slot_offsets[index as usize], self.layout.frame_bytes)
            .store_seq(value);
    }

    /// Number of bytes mapped for this channel.
    pub(crate) fn test_mapping_len(&self) -> usize {
        self.mapping.len()
    }
}
