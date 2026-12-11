//! Frozen shared-memory layout (see `ARCHITECTURE.md` §3).
//!
//! Everything here is `repr(C)` and offset-asserted at compile time, so the
//! producer (this crate) and the consumer (which may be the DirectShow DLL
//! compiled against this same contract) agree on the byte-for-byte ABI.

use core::mem::{align_of, offset_of, size_of};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::ffi;

/// Magic value identifying a RustCam frame channel: `"RSVC"`.
pub const MAGIC: u32 = 0x5253_5643;

/// Layout version of the shared structure. Bumped on any ABI change.
pub const VERSION: u32 = 1;

/// Name of the named file mapping that holds the header, slots and pixels.
///
/// `Local\` keeps the object inside the current session (no cross-session or
/// service access, which is all the virtual camera needs).
pub const MAP_NAME: &str = r"Local\RustCam.Frame.v1";

/// Name of the named auto-reset event signalled after every published frame.
pub const EVENT_NAME: &str = r"Local\RustCam.Frame.v1.ready";

/// Size in bytes of the shared [`Header`] at the start of the mapping.
pub const HEADER_SIZE: usize = 4096;

/// Number of frame slots in the ring.
pub const SLOT_COUNT: u32 = 3;

/// Pixel format tag for `B,G,R,X` 32-bit pixels (DirectShow `RGB32`).
pub const FORMAT_BGRA8: u32 = 1;

/// Bytes per pixel for [`FORMAT_BGRA8`].
pub const BYTES_PER_PIXEL: u32 = 4;

/// Largest frame width/height accepted by [`crate::Producer::create`].
///
/// Matches the decoder limit in `ARCHITECTURE.md` §2 so the app can never hand
/// us a frame that the rest of the pipeline considers impossible.
pub const MAX_DIMENSION: u32 = 8192;

/// Shared channel header, mapped at offset 0 of the file mapping.
///
/// The plain `u32`/`u64` fields are immutable once initialised (except while a
/// producer re-initialises a restarted channel) and are only ever accessed by
/// this crate through atomic operations (see the `ffi` module). The `Atomic*`
/// fields are live protocol state.
///
/// # Field-offset contract
///
/// | offset | field |
/// | ---: | --- |
/// | 0 | `magic` |
/// | 4 | `version` |
/// | 8 | `width` |
/// | 12 | `height` |
/// | 16 | `stride` |
/// | 20 | `format` |
/// | 24 | `fps` |
/// | 28 | `slot_count` |
/// | 32 | `slot_stride` |
/// | 40 | `slots_offset` |
/// | 48 | `seq` |
/// | 56 | `latest` |
/// | 60 | `readers` |
/// | 64 | `write_ms` |
/// | 72 | `_reserved` (to 4096) |
#[repr(C)]
pub struct Header {
    /// [`MAGIC`] while the channel is valid; 0 while a producer is
    /// (re)initialising the mapping.
    pub magic: u32,
    /// [`VERSION`].
    pub version: u32,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Bytes per row (`width * 4`).
    pub stride: u32,
    /// Pixel format, always [`FORMAT_BGRA8`].
    pub format: u32,
    /// Nominal producer frame rate (advisory).
    pub fps: u32,
    /// Number of slots in the ring, always [`SLOT_COUNT`].
    pub slot_count: u32,
    /// Distance in bytes between consecutive slots, aligned to 64.
    pub slot_stride: u64,
    /// Byte offset of slot 0 inside the mapping, always [`HEADER_SIZE`].
    pub slots_offset: u64,
    /// Monotonic published-frame counter (a 1-based sequence number for the
    /// newest frame). Carried forward across producer restarts whenever the
    /// previous channel was still readable; only starts over at 0 if the old
    /// header was invalid.
    pub seq: AtomicU64,
    /// Index (0..`slot_count`) of the newest complete slot, or `u32::MAX` when
    /// no frame has been published yet.
    pub latest: AtomicU32,
    /// Advisory count of consumers currently attached to the channel.
    pub readers: AtomicU32,
    /// Producer timestamp of the last publish, in producer-clock milliseconds.
    pub write_ms: AtomicU64,
    /// Reserved for future layout extensions; always zero for [`VERSION`] 1.
    pub _reserved: [u64; 503],
}

/// Per-slot header, mapped at `slots_offset + index * slot_stride`.
///
/// Pixels start 16 bytes after the slot header (see [`crate::SlotHeader`]
/// size) and run for `stride * height` bytes.
#[repr(C)]
pub struct SlotHeader {
    /// Seqlock word: odd while the producer is writing this slot, otherwise
    /// `frame_seq << 1` for the complete frame stored in it.
    pub seq: AtomicU64,
    /// Producer timestamp of the frame in this slot, in producer-clock ms.
    pub ts_ms: u64,
}

impl SlotHeader {
    /// Raw seqlock word (acquire semantics).
    ///
    /// Odd values mean "a write is in progress, do not read the pixels".
    #[inline]
    pub fn raw_seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    /// Frame sequence number if the slot currently holds a complete frame.
    #[inline]
    pub fn frame_seq(&self) -> Option<u64> {
        let raw = self.raw_seq();
        ((raw & 1) == 0).then_some(raw >> 1)
    }

    /// Timestamp of the frame in this slot (producer clock, milliseconds).
    ///
    /// Read atomically: the producer may be updating this slot concurrently, in
    /// which case the seqlock protects the pairing of pixels and timestamp.
    #[inline]
    pub fn ts_ms(&self) -> u64 {
        ffi::slot_ts(self)
    }
}

/// Compile-time verification of the frozen ABI. If any of these assertions
/// fails the crate does not build — better than a silent protocol mismatch
/// with the DirectShow filter.
const _: () = {
    // Header size and alignment.
    assert!(size_of::<Header>() == HEADER_SIZE);
    assert!(align_of::<Header>() == 8);

    // Header field offsets, exactly as frozen in ARCHITECTURE.md §3.
    assert!(offset_of!(Header, magic) == 0);
    assert!(offset_of!(Header, version) == 4);
    assert!(offset_of!(Header, width) == 8);
    assert!(offset_of!(Header, height) == 12);
    assert!(offset_of!(Header, stride) == 16);
    assert!(offset_of!(Header, format) == 20);
    assert!(offset_of!(Header, fps) == 24);
    assert!(offset_of!(Header, slot_count) == 28);
    assert!(offset_of!(Header, slot_stride) == 32);
    assert!(offset_of!(Header, slots_offset) == 40);
    assert!(offset_of!(Header, seq) == 48);
    assert!(offset_of!(Header, latest) == 56);
    assert!(offset_of!(Header, readers) == 60);
    assert!(offset_of!(Header, write_ms) == 64);
    assert!(offset_of!(Header, _reserved) == 72);

    // Slot header: seq then ts_ms, 16 bytes total, pixels start at +16.
    assert!(size_of::<SlotHeader>() == 16);
    assert!(align_of::<SlotHeader>() == 8);
    assert!(offset_of!(SlotHeader, seq) == 0);
    assert!(offset_of!(SlotHeader, ts_ms) == 8);
};
