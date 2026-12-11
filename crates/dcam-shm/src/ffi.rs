//! Win32 handles, mapped views and atomic access to the shared header/slots.
//!
//! This is the only module in the crate that contains `unsafe` code. Everything
//! above it (`producer`, `consumer`) is safe Rust built on the wrappers below.
//!
//! # Safety invariants
//!
//! * [`Mapping`] owns exactly one file-mapping `HANDLE` and at most one mapped
//!   view; both are released exactly once, in [`Drop`]. The view is always at
//!   least [`crate::HEADER_SIZE`] bytes and is page aligned.
//! * [`Event`] owns exactly one event `HANDLE`, released in [`Drop`].
//! * The producer (this process) and the consumer (possibly another process)
//!   touch the same mapped bytes. Every access to the header and slot fields is
//!   an atomic load/store on a correctly aligned location inside the view, so
//!   the frozen plain-`u32`/`u64` fields are never accessed non-atomically
//!   here; the seqlock decides whether a snapshot is consistent.
//! * A [`SlotView`] is a borrowed window into a `Mapping`; it must not outlive
//!   the mapping, and the byte ranges handed to it were validated against the
//!   view length before construction.

use core::ptr::addr_of;
use core::sync::atomic::{fence, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::io;

use windows::core::{HSTRING, WIN32_ERROR};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
    MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
};
use windows::Win32::System::Threading::{
    CreateEventW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE,
    SYNCHRONIZATION_ACCESS_RIGHTS,
};

use crate::header::{Header, SlotHeader, MAGIC};
use crate::layout::{Layout, RawHeader, SLOT_HEADER_SIZE};

/// `SYNCHRONIZE` standard access right for an event handle.
///
/// The `windows` crate exposes it under `Win32::Storage::FileSystem`, which this
/// crate deliberately does not enable (it is a file-system namespace); the
/// numeric value is part of the stable Win32 ABI.
const SYNCHRONIZE_ACCESS: u32 = 0x0010_0000;

// ---------------------------------------------------------------------------
// Error helpers
// ---------------------------------------------------------------------------

/// Converts a `windows` error into an [`io::Error`], preserving the Win32 code
/// when the error wrapper carries one.
fn with_context(err: windows::core::Error, what: &str) -> io::Error {
    match WIN32_ERROR::from_error(&err) {
        Some(code) => {
            let raw = io::Error::from_raw_os_error(code.0 as i32);
            io::Error::new(raw.kind(), format!("{what}: {raw}"))
        }
        None => io::Error::other(format!("{what}: {err}")),
    }
}

/// The Win32 code carried by a `windows` error, if it represents one.
fn win32_code(err: &windows::core::Error) -> Option<u32> {
    WIN32_ERROR::from_error(err).map(|code| code.0)
}

/// Converts the calling thread's last Win32 error into an [`io::Error`].
fn last_win32_error() -> io::Error {
    io::Error::from_raw_os_error(WIN32_ERROR::from_thread().0 as i32)
}

// ---------------------------------------------------------------------------
// File mapping
// ---------------------------------------------------------------------------

/// Owned named file-mapping handle plus one mapped view of it.
pub(crate) struct Mapping {
    handle: HANDLE,
    base: *mut u8,
    len: usize,
}

// SAFETY: a mapping view is process-wide memory and the `HANDLE` is not
// thread-affine; Windows allows both to be used from (and closed by) any thread.
// Cross-thread access to the mapped bytes is governed by the seqlock protocol,
// not by Rust's ownership, and all field accesses go through atomics.
unsafe impl Send for Mapping {}

impl Mapping {
    /// Creates the named mapping, or re-uses an already existing object (a
    /// producer restart while a consumer still holds the old object), and maps
    /// `size` bytes of it.
    pub(crate) fn create_or_reuse(name: &str, size: usize) -> io::Result<Self> {
        if size == 0 || size > u32::MAX as usize {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }

        let wide = HSTRING::from(name);
        let size_u64 = size as u64;

        // SAFETY: INVALID_HANDLE_VALUE requests a page-file backed mapping, the
        // default security attributes are used (None), and `wide` is a valid
        // NUL-terminated UTF-16 string that outlives the call. If an object with
        // this name already exists the kernel hands back a handle to that
        // (possibly differently sized) object.
        let created = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                (size_u64 >> 32) as u32,
                (size_u64 & 0xFFFF_FFFF) as u32,
                &wide,
            )
        };

        let handle = match created {
            Ok(handle) => handle,
            Err(err) => {
                // A stale consumer may keep an older, smaller mapping object
                // alive; the kernel then cannot create a bigger one. Retry as an
                // open so a same-size restart still succeeds and otherwise
                // report a precise error.
                return match Self::open_existing(name, size) {
                    Ok(Some(mapping)) => Ok(mapping),
                    _ => Err(with_context(err, "create shared-memory frame channel")),
                };
            }
        };

        match Self::map_view(handle, size) {
            Ok(base) => Ok(Self {
                handle,
                base,
                len: size,
            }),
            Err(err) => {
                // SAFETY: `handle` was just returned by CreateFileMappingW and is
                // owned by this function; the view failed, so the handle is
                // closed exactly once here.
                unsafe {
                    let _ = CloseHandle(handle);
                }
                Err(io::Error::new(
                    err.kind(),
                    format!(
                        "map {size} bytes for the shared-memory frame channel (is a stale \
                         consumer holding a mapping created for a different frame size?): {err}"
                    ),
                ))
            }
        }
    }

    /// Opens the named mapping if it exists and maps `size` bytes of it.
    ///
    /// `Ok(None)` means "no producer" (no object with that name); an error means
    /// the object exists but could not be opened/mapped as requested.
    pub(crate) fn open_existing(name: &str, size: usize) -> io::Result<Option<Self>> {
        if size == 0 {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }

        let wide = HSTRING::from(name);

        // SAFETY: FILE_MAP_ALL_ACCESS is requested because the consumer also
        // updates the readers counter; `wide` outlives the call.
        let opened = unsafe { OpenFileMappingW(FILE_MAP_ALL_ACCESS.0, false, &wide) };
        let handle = match opened {
            Ok(handle) => handle,
            Err(err) => {
                if win32_code(&err) == Some(ERROR_FILE_NOT_FOUND.0) {
                    return Ok(None);
                }
                return Err(with_context(err, "open shared-memory frame channel"));
            }
        };

        match Self::map_view(handle, size) {
            Ok(base) => Ok(Some(Self {
                handle,
                base,
                len: size,
            })),
            Err(err) => {
                // SAFETY: `handle` is owned by this function and is released
                // exactly once because no `Mapping` was constructed.
                unsafe {
                    let _ = CloseHandle(handle);
                }
                Err(io::Error::new(
                    err.kind(),
                    format!(
                        "map {size} bytes of the shared-memory frame channel (the existing \
                         channel is smaller than its header claims): {err}"
                    ),
                ))
            }
        }
    }

    /// Replaces the current view with a view of `size` bytes of the same mapping.
    ///
    /// Used by a consumer that first maps only the header and then maps the full
    /// channel once it knows the geometry.
    pub(crate) fn remap(&mut self, size: usize) -> io::Result<()> {
        if size == 0 {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        if self.len == size && !self.base.is_null() {
            return Ok(());
        }

        if !self.base.is_null() {
            // SAFETY: `base` is the only view owned by `self` and was returned
            // by MapViewOfFile; it is unmapped exactly once here.
            unsafe {
                let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.base.cast(),
                });
            }
            self.base = core::ptr::null_mut();
            self.len = 0;
        }

        // If this fails, `self` stays unmapped; `Drop` is then a no-op for the
        // view and only closes the handle.
        let base = Self::map_view(self.handle, size)?;
        self.base = base;
        self.len = size;
        Ok(())
    }

    /// Number of bytes in the current mapped view.
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// The frozen channel header at offset 0 of the view.
    ///
    /// Note: the *plain* fields of the returned reference may be concurrently
    /// rewritten by a producer that restarts the channel. Read geometry through
    /// [`try_read_layout`], which takes an atomically consistent snapshot.
    #[inline]
    pub(crate) fn header(&self) -> &Header {
        debug_assert!(self.len >= core::mem::size_of::<Header>());
        // SAFETY: the view is at least `HEADER_SIZE` bytes (every caller maps at
        // least the header) and is page aligned, so the 4096-byte, 8-byte
        // aligned `Header` is valid at offset 0. The mapping is zero-filled by
        // the OS on creation, so all header fields are initialised bit patterns.
        unsafe { &*self.base.cast::<Header>() }
    }

    /// A borrowed window over slot `index`'s header and pixels.
    ///
    /// The caller must have validated `offset + SLOT_HEADER_SIZE + pixel_len`
    /// against [`Mapping::len`] (see `Layout::slot_offset`).
    #[inline]
    pub(crate) fn slot_view(&self, offset: usize, pixel_len: usize) -> SlotView {
        debug_assert_eq!(offset % 8, 0);
        debug_assert!(offset + SLOT_HEADER_SIZE <= self.len);
        debug_assert!(offset + SLOT_HEADER_SIZE + pixel_len <= self.len);
        // SAFETY: `offset` was validated against the mapped length by the caller,
        // so both derived pointers are inside the view; the slot header is
        // 8-byte aligned because slots start 64-byte aligned and `offset` is a
        // slot start.
        unsafe {
            SlotView {
                header: self.base.add(offset).cast::<SlotHeader>(),
                pixels: self.base.add(offset + SLOT_HEADER_SIZE),
                pixel_len,
            }
        }
    }

    /// Maps `size` bytes of `handle`, returning the base address.
    fn map_view(handle: HANDLE, size: usize) -> io::Result<*mut u8> {
        // SAFETY: `handle` is a valid file-mapping handle; `size` was validated
        // by the caller to be non-zero; MapViewOfFile returns NULL on failure.
        let view = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, size) };
        if view.Value.is_null() {
            Err(last_win32_error())
        } else {
            Ok(view.Value.cast::<u8>())
        }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        if !self.base.is_null() {
            // SAFETY: `base` was returned by MapViewOfFile, is still mapped, and
            // is unmapped exactly once here.
            unsafe {
                let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.base.cast(),
                });
            }
            self.base = core::ptr::null_mut();
        }
        if !self.handle.is_invalid() {
            // SAFETY: the handle is owned by `self` and is closed exactly once.
            unsafe {
                let _ = CloseHandle(self.handle);
            }
            self.handle = HANDLE::default();
        }
    }
}

// ---------------------------------------------------------------------------
// Slot window
// ---------------------------------------------------------------------------

/// Borrowed view of one slot: its seqlock header and its pixel buffer.
pub(crate) struct SlotView {
    header: *mut SlotHeader,
    pixels: *mut u8,
    pixel_len: usize,
}

impl SlotView {
    /// Atomically loads the seqlock word (acquire).
    #[inline]
    pub(crate) fn load_seq(&self) -> u64 {
        // SAFETY: `header` points at a live, 8-byte aligned `SlotHeader` inside
        // the mapping; `seq` is its first field (offset 0). Concurrent accesses
        // use this same atomic operation.
        unsafe { AtomicU64::from_ptr(self.header.cast::<u64>()).load(Ordering::Acquire) }
    }

    /// Atomically stores the seqlock word (release).
    #[inline]
    pub(crate) fn store_seq(&self, value: u64) {
        // SAFETY: as in `load_seq`; the store is atomic and 8-byte aligned.
        unsafe { AtomicU64::from_ptr(self.header.cast::<u64>()).store(value, Ordering::Release) }
    }

    /// Atomically loads the frame timestamp (relaxed; protected by the seqlock).
    #[inline]
    pub(crate) fn load_ts(&self) -> u64 {
        // SAFETY: `ts_ms` is at offset 8 of a live, 8-byte aligned SlotHeader.
        unsafe { AtomicU64::from_ptr(self.header.cast::<u64>().add(1)).load(Ordering::Relaxed) }
    }

    /// Atomically stores the frame timestamp (relaxed; covered by the release
    /// store of the completing seqlock word).
    #[inline]
    pub(crate) fn store_ts(&self, value: u64) {
        // SAFETY: as in `load_ts`.
        unsafe {
            AtomicU64::from_ptr(self.header.cast::<u64>().add(1)).store(value, Ordering::Relaxed)
        }
    }

    /// Copies `src` (the whole frame) into the slot's pixel buffer.
    ///
    /// The copy uses relaxed atomic word stores: that keeps a concurrent reader
    /// from creating a Rust data race, and the seqlock sequence check decides
    /// whether the reader's snapshot is accepted or retried.
    pub(crate) fn write_pixels(&self, src: &[u8]) {
        debug_assert_eq!(src.len(), self.pixel_len);
        // SAFETY: the slot's pixel window is valid for `pixel_len` bytes (the
        // constructor validated `offset + header + pixel_len` against the view),
        // `src` has exactly that length, and every store is an atomic store to a
        // naturally aligned location (the pixel base is 8-byte aligned because
        // slots are 64-byte aligned and the slot header is 16 bytes).
        unsafe {
            let mut dst = self.pixels;
            let mut src_ptr = src.as_ptr();
            let mut remaining = src.len();

            while remaining >= 8 {
                let word = src_ptr.cast::<u64>().read_unaligned();
                AtomicU64::from_ptr(dst.cast::<u64>()).store(word, Ordering::Relaxed);
                dst = dst.add(8);
                src_ptr = src_ptr.add(8);
                remaining -= 8;
            }
            while remaining >= 4 {
                let word = src_ptr.cast::<u32>().read_unaligned();
                AtomicU32::from_ptr(dst.cast::<u32>()).store(word, Ordering::Relaxed);
                dst = dst.add(4);
                src_ptr = src_ptr.add(4);
                remaining -= 4;
            }
            while remaining > 0 {
                AtomicU8::from_ptr(dst).store(*src_ptr, Ordering::Relaxed);
                dst = dst.add(1);
                src_ptr = src_ptr.add(1);
                remaining -= 1;
            }
        }
    }

    /// Copies the slot's pixel buffer into `dst` (the whole frame).
    ///
    /// Mirror image of [`SlotView::write_pixels`]; correctness of the result is
    /// decided by the caller's seqlock check, not by this copy.
    pub(crate) fn read_pixels(&self, dst: &mut [u8]) {
        debug_assert_eq!(dst.len(), self.pixel_len);
        // SAFETY: mirror of `write_pixels`: `src` is a valid pixel window for
        // `pixel_len` bytes, `dst` has exactly that length, and every load is an
        // atomic load from a naturally aligned location.
        unsafe {
            let src = self.pixels;
            let mut remaining = dst.len();
            let mut offset = 0usize;

            while remaining >= 8 {
                let word = AtomicU64::from_ptr(src.add(offset) as *mut u64).load(Ordering::Relaxed);
                dst.as_mut_ptr()
                    .add(offset)
                    .cast::<u64>()
                    .write_unaligned(word);
                offset += 8;
                remaining -= 8;
            }
            while remaining >= 4 {
                let word = AtomicU32::from_ptr(src.add(offset) as *mut u32).load(Ordering::Relaxed);
                dst.as_mut_ptr()
                    .add(offset)
                    .cast::<u32>()
                    .write_unaligned(word);
                offset += 4;
                remaining -= 4;
            }
            while remaining > 0 {
                let byte = AtomicU8::from_ptr(src.add(offset)).load(Ordering::Relaxed);
                *dst.as_mut_ptr().add(offset) = byte;
                offset += 1;
                remaining -= 1;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Named auto-reset event
// ---------------------------------------------------------------------------

/// Owned named auto-reset event handle.
pub(crate) struct Event {
    handle: HANDLE,
}

// SAFETY: an event HANDLE is a process-wide OS object and is not thread-affine.
unsafe impl Send for Event {}

impl Event {
    /// Creates (or, across a producer restart, re-opens) the named auto-reset
    /// event, initially non-signalled.
    pub(crate) fn create(name: &str) -> io::Result<Self> {
        let wide = HSTRING::from(name);
        // SAFETY: default security attributes (None), auto-reset (manual reset
        // = false), initially non-signalled; `wide` outlives the call. If the
        // object exists already (a consumer kept it alive) the kernel returns a
        // handle to that same auto-reset object.
        let handle = unsafe { CreateEventW(None, false, false, &wide) }
            .map_err(|err| with_context(err, "create frame-ready event"))?;
        Ok(Self { handle })
    }

    /// Opens the existing named event for waiting.
    pub(crate) fn open(name: &str) -> io::Result<Self> {
        let wide = HSTRING::from(name);
        let access = SYNCHRONIZATION_ACCESS_RIGHTS(SYNCHRONIZE_ACCESS | EVENT_MODIFY_STATE.0);
        // SAFETY: `wide` outlives the call; only synchronisation rights are
        // requested (open + wait, never set).
        let handle = unsafe { OpenEventW(access, false, &wide) }
            .map_err(|err| with_context(err, "open frame-ready event"))?;
        Ok(Self { handle })
    }

    /// Signals the event, waking one waiter.
    pub(crate) fn set(&self) -> io::Result<()> {
        // SAFETY: `self.handle` is a valid event handle owned by `self` and is
        // kept alive for the duration of the call.
        unsafe { SetEvent(self.handle) }
            .map_err(|err| with_context(err, "signal frame-ready event"))
    }

    /// Waits up to `timeout_ms` for the event; `true` if it was signalled.
    ///
    /// For an auto-reset event a successful wait also resets it, so one call
    /// consumes one wake-up.
    pub(crate) fn wait(&self, timeout_ms: u32) -> bool {
        // SAFETY: `self.handle` is a valid event handle owned by `self`.
        let result = unsafe { WaitForSingleObject(self.handle, timeout_ms) };
        result == WAIT_OBJECT_0
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            // SAFETY: the handle is owned by `self` and is closed exactly once.
            unsafe {
                let _ = CloseHandle(self.handle);
            }
            self.handle = HANDLE::default();
        }
    }
}

// ---------------------------------------------------------------------------
// Atomic header field access
// ---------------------------------------------------------------------------

/// Generates safe atomic accessors for the `u32` fields of [`Header`].
///
/// The generated functions are safe wrappers: their only precondition is that
/// the `&Header` came from [`Mapping::header`], i.e. points into a live mapped
/// view (which is exactly how every caller obtains it).
macro_rules! header_u32_fields {
    ($(($get:ident, $set:ident, $field:ident)),* $(,)?) => {
        $(
            /// Atomically loads this field from the mapped header.
            #[inline]
            pub(crate) fn $get(header: &Header) -> u32 {
                // SAFETY: `header` is a live mapped `Header` (see
                // `Mapping::header`); this field is naturally 4-byte aligned
                // inside it, and the load is atomic so a concurrent producer
                // re-initialisation cannot create a data race.
                unsafe {
                    AtomicU32::from_ptr(addr_of!(header.$field) as *mut u32)
                        .load(Ordering::Acquire)
                }
            }

            /// Atomically stores this field in the mapped header.
            #[inline]
            pub(crate) fn $set(header: &Header, value: u32) {
                // SAFETY: as in the getter; release ordering publishes the
                // header initialisation in program order.
                unsafe {
                    AtomicU32::from_ptr(addr_of!(header.$field) as *mut u32)
                        .store(value, Ordering::Release)
                }
            }
        )*
    };
}

/// Generates safe atomic accessors for the `u64` fields of [`Header`].
macro_rules! header_u64_fields {
    ($(($get:ident, $set:ident, $field:ident)),* $(,)?) => {
        $(
            /// Atomically loads this field from the mapped header.
            #[inline]
            pub(crate) fn $get(header: &Header) -> u64 {
                // SAFETY: `header` is a live mapped `Header` (see
                // `Mapping::header`); this field is naturally 8-byte aligned
                // inside it, and the load is atomic so a concurrent producer
                // re-initialisation cannot create a data race.
                unsafe {
                    AtomicU64::from_ptr(addr_of!(header.$field) as *mut u64)
                        .load(Ordering::Acquire)
                }
            }

            /// Atomically stores this field in the mapped header.
            #[inline]
            pub(crate) fn $set(header: &Header, value: u64) {
                // SAFETY: as in the getter; release ordering publishes the
                // header initialisation in program order.
                unsafe {
                    AtomicU64::from_ptr(addr_of!(header.$field) as *mut u64)
                        .store(value, Ordering::Release)
                }
            }
        )*
    };
}

header_u32_fields!(
    (header_magic, set_header_magic, magic),
    (header_version, set_header_version, version),
    (header_width, set_header_width, width),
    (header_height, set_header_height, height),
    (header_stride, set_header_stride, stride),
    (header_format, set_header_format, format),
    (header_fps, set_header_fps, fps),
    (header_slot_count, set_header_slot_count, slot_count),
);

header_u64_fields!(
    (header_slot_stride, set_header_slot_stride, slot_stride),
    (header_slots_offset, set_header_slots_offset, slots_offset),
);

/// Atomically reads the timestamp field of a slot header.
#[inline]
pub(crate) fn slot_ts(header: &SlotHeader) -> u64 {
    // SAFETY: `header` is a live, mapped `SlotHeader`; `ts_ms` is 8-byte
    // aligned inside it and producers write it atomically (`SlotView::store_ts`).
    unsafe { AtomicU64::from_ptr(addr_of!(header.ts_ms) as *mut u64).load(Ordering::Relaxed) }
}

/// Takes an atomically consistent snapshot of the mapped header and validates
/// it against the frozen contract.
///
/// The header is bracketed by two atomic `magic` loads; the producer clears
/// `magic` before re-initialising a restarted channel and publishes it last, so
/// a stable `magic` snapshot cannot contain a half-written queue of geometry.
/// Returns `None` whenever the channel is not currently valid.
pub(crate) fn try_read_layout(header: &Header) -> Option<Layout> {
    let first = header_magic(header);
    if first != MAGIC {
        return None;
    }

    let raw = read_raw_header(header);

    // If the magic changed while the geometry was being read, the producer
    // invalidated (or fully re-published) the channel; retry on the next call.
    if header_magic(header) != first {
        return None;
    }

    raw.to_layout()
}

/// Atomically snapshots every field of the mapped header.
pub(crate) fn read_raw_header(header: &Header) -> RawHeader {
    RawHeader {
        magic: header_magic(header),
        version: header_version(header),
        width: header_width(header),
        height: header_height(header),
        stride: header_stride(header),
        format: header_format(header),
        fps: header_fps(header),
        slot_count: header_slot_count(header),
        slot_stride: header_slot_stride(header),
        slots_offset: header_slots_offset(header),
        seq: header.seq.load(Ordering::Acquire),
        latest: header.latest.load(Ordering::Acquire),
        readers: header.readers.load(Ordering::Relaxed),
        write_ms: header.write_ms.load(Ordering::Relaxed),
    }
}

/// (Re)initialises the mapped header and slot headers for `layout`.
///
/// The header is invalidated (`magic = 0`) before any field is touched and the
/// magic is published last, so consumers can never observe a partially written
/// geometry. `initial_seq` carries the previous frame counter forward across a
/// producer restart (when the old channel was still readable), which lets an
/// attached consumer resume immediately instead of waiting for a reset counter
/// to catch up. The `readers` counter is deliberately not reset: on a fresh
/// mapping it is already zero (the OS zero-fills page-file backed mappings), and
/// on a producer restart it keeps counting consumers that were attached across
/// the restart.
pub(crate) fn init_header(mapping: &Mapping, layout: &Layout, fps: u32, initial_seq: u64) {
    let header = mapping.header();
    let mut raw = RawHeader::for_layout(*layout, fps);
    raw.seq = initial_seq;

    set_header_magic(header, 0);
    set_header_version(header, raw.version);
    set_header_width(header, raw.width);
    set_header_height(header, raw.height);
    set_header_stride(header, raw.stride);
    set_header_format(header, raw.format);
    set_header_fps(header, raw.fps);
    set_header_slot_count(header, raw.slot_count);
    set_header_slot_stride(header, raw.slot_stride);
    set_header_slots_offset(header, raw.slots_offset);
    header.seq.store(raw.seq, Ordering::Release);
    header.latest.store(raw.latest, Ordering::Release);
    header.write_ms.store(raw.write_ms, Ordering::Relaxed);

    for index in 0..layout.slot_count {
        if let Some(offset) = layout.slot_offset(index) {
            let slot = mapping.slot_view(offset, layout.frame_bytes);
            slot.store_seq(0);
            slot.store_ts(0);
        }
    }

    // Publish every byte of the new geometry before the magic that makes the
    // channel valid again (consumers acquire-load `magic`).
    fence(Ordering::SeqCst);
    set_header_magic(header, raw.magic);
}
