//! Pure geometry math and header validation for the frozen layout.
//!
//! This module contains no OS calls and no `unsafe`: it turns a
//! (width, height) pair into the mapping geometry, and it validates a snapshot
//! of the on-mapping header against that geometry before a consumer is allowed
//! to touch the pixels.

use crate::header::{
    SlotHeader, BYTES_PER_PIXEL, FORMAT_BGRA8, HEADER_SIZE, MAGIC, MAX_DIMENSION, SLOT_COUNT,
    VERSION,
};

/// Alignment of every slot (and therefore of every pixel buffer) in bytes.
pub(crate) const SLOT_ALIGN: u64 = 64;

/// Bytes of per-slot header before the pixels: `size_of::<SlotHeader>()`.
pub(crate) const SLOT_HEADER_SIZE: usize = core::mem::size_of::<SlotHeader>();

/// Highest `slot_count` a consumer will accept. The frozen contract is
/// exactly [`SLOT_COUNT`]; the upper bound only keeps the validation honest if
/// a foreign implementation ever probes with a different ring size.
const MAX_SLOT_COUNT: u32 = 16;

/// Immutable geometry of one channel instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Layout {
    /// Frame width in pixels.
    pub(crate) width: u32,
    /// Frame height in pixels.
    pub(crate) height: u32,
    /// Bytes per row (`width * BYTES_PER_PIXEL`).
    pub(crate) stride: u32,
    /// `stride * height`, the number of BGRA8 bytes per frame.
    pub(crate) frame_bytes: usize,
    /// Number of slots.
    pub(crate) slot_count: u32,
    /// Distance between slots, aligned to [`SLOT_ALIGN`].
    pub(crate) slot_stride: u64,
    /// Byte offset of slot 0 in the mapping.
    pub(crate) slots_offset: u64,
    /// Total size of the mapping in bytes.
    pub(crate) mapping_size: usize,
}

impl Layout {
    /// Computes the layout for a frame size, or `None` if the dimensions are
    /// invalid (zero, larger than [`MAX_DIMENSION`], or overflowing).
    pub(crate) fn new(width: u32, height: u32) -> Option<Self> {
        if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
            return None;
        }

        let stride = width.checked_mul(BYTES_PER_PIXEL)?;
        let frame_bytes =
            usize::try_from(u64::from(stride).checked_mul(u64::from(height))?).ok()?;
        let slot_stride = align_up(SLOT_HEADER_SIZE as u64 + frame_bytes as u64, SLOT_ALIGN)?;
        let slots_offset = HEADER_SIZE as u64;
        let mapping_size_u64 =
            slots_offset.checked_add(slot_stride.checked_mul(u64::from(SLOT_COUNT))?)?;
        let mapping_size = usize::try_from(mapping_size_u64).ok()?;

        Some(Self {
            width,
            height,
            stride,
            frame_bytes,
            slot_count: SLOT_COUNT,
            slot_stride,
            slots_offset,
            mapping_size,
        })
    }

    /// Byte offset of the slot header for `index`, or `None` when `index` is
    /// out of range (consumers must never trust `latest` without this check).
    pub(crate) fn slot_offset(&self, index: u32) -> Option<usize> {
        if index >= self.slot_count {
            return None;
        }

        let offset = u64::from(index)
            .checked_mul(self.slot_stride)?
            .checked_add(self.slots_offset)?;
        let offset = usize::try_from(offset).ok()?;
        let end = offset
            .checked_add(SLOT_HEADER_SIZE)?
            .checked_add(self.frame_bytes)?;
        (end <= self.mapping_size).then_some(offset)
    }
}

/// Plain-data snapshot of the on-mapping [`crate::Header`] fields.
///
/// The `ffi` module fills this in with atomic loads; this type validates it
/// without touching shared memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RawHeader {
    /// See [`crate::Header::magic`].
    pub(crate) magic: u32,
    /// See [`crate::Header::version`].
    pub(crate) version: u32,
    /// See [`crate::Header::width`].
    pub(crate) width: u32,
    /// See [`crate::Header::height`].
    pub(crate) height: u32,
    /// See [`crate::Header::stride`].
    pub(crate) stride: u32,
    /// See [`crate::Header::format`].
    pub(crate) format: u32,
    /// See [`crate::Header::fps`].
    pub(crate) fps: u32,
    /// See [`crate::Header::slot_count`].
    pub(crate) slot_count: u32,
    /// See [`crate::Header::slot_stride`].
    pub(crate) slot_stride: u64,
    /// See [`crate::Header::slots_offset`].
    pub(crate) slots_offset: u64,
    /// See [`crate::Header::seq`].
    pub(crate) seq: u64,
    /// See [`crate::Header::latest`].
    pub(crate) latest: u32,
    /// See [`crate::Header::readers`].
    pub(crate) readers: u32,
    /// See [`crate::Header::write_ms`].
    pub(crate) write_ms: u64,
}

impl RawHeader {
    /// Validates this header snapshot against the frozen contract and returns
    /// the geometry it describes.
    ///
    /// Every rejection path returns `None`; a consumer treats that as "channel
    /// not (yet) valid" and never dereferences pixels.
    pub(crate) fn to_layout(self) -> Option<Layout> {
        if self.magic != MAGIC || self.version != VERSION {
            return None;
        }
        if self.format != FORMAT_BGRA8 {
            return None;
        }
        if self.slot_count != SLOT_COUNT || self.slot_count > MAX_SLOT_COUNT {
            return None;
        }

        let layout = Layout::new(self.width, self.height)?;

        // The header must describe exactly the ring we would build ourselves.
        if self.stride != layout.stride
            || self.slot_stride != layout.slot_stride
            || self.slots_offset != layout.slots_offset
        {
            return None;
        }

        Some(layout)
    }

    /// Builds the header snapshot a producer publishes for `layout`.
    pub(crate) fn for_layout(layout: Layout, fps: u32) -> Self {
        Self {
            magic: MAGIC,
            version: VERSION,
            width: layout.width,
            height: layout.height,
            stride: layout.stride,
            format: FORMAT_BGRA8,
            fps,
            slot_count: layout.slot_count,
            slot_stride: layout.slot_stride,
            slots_offset: layout.slots_offset,
            seq: 0,
            latest: u32::MAX,
            readers: 0,
            write_ms: 0,
        }
    }
}

/// Rounds `value` up to the next multiple of `align`; `None` on overflow.
fn align_up(value: u64, align: u64) -> Option<u64> {
    debug_assert!(align.is_power_of_two());
    let mask = align - 1;
    value.checked_add(mask).map(|v| v & !mask)
}
