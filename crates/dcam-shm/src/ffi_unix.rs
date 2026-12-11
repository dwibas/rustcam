//! POSIX shared memory (`shm_open` + `mmap`) and named semaphore primitives
//! backing the shared-memory frame channel on Unix (Linux/macOS).
//!
//! The public contract is identical to the Win32 implementation in
//! [`super`]'s sibling `ffi.rs`: a [`Mapping`] is a grow-only named shared
//! mapping (a producer restart never shrinks the object out from under a
//! consumer that still has it mapped, mirroring the Win32 object lifetime),
//! and an [`Event`] is an auto-reset "frame ready" signal. POSIX named
//! semaphores are counting semaphores, so [`Event::set`] first drains any
//! pending wake-up before posting: the count therefore stays at 0/1 and the
//! producer cannot overflow the semaphore when no consumer is waiting. The
//! [`SlotView`] and atomic header helpers below are shared verbatim with the
//! Windows implementation (generated from `ffi.rs`), so the byte layout and
//! seqlock protocol are identical on both platforms.

use core::ptr::addr_of;
use core::sync::atomic::{fence, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::ffi::CString;
use std::io;

use crate::header::{Header, SlotHeader, MAGIC};
use crate::layout::{Layout, RawHeader, SLOT_HEADER_SIZE};

/// Converts a frozen Win32-style object name (`Local\RustCam.Frame.v1`)
/// into a POSIX shared-memory / semaphore name (`/local.rustcam.frame.v1`).
/// POSIX names must start with `/` and contain no further `/`.
///
/// The owner's uid is appended (`... .<uid>`): Win32 `Local\` objects are
/// per-login-session, and the POSIX equivalent also stops a stale object
/// left by a *different* user (e.g. an earlier root-run test) from blocking
/// this user's producer with EACCES. Producer and consumer are always the
/// same user in practice (the app spawns/pairs with its own consumer).
fn posix_name(name: &str) -> io::Result<CString> {
    let converted = format!(
        "/{}.{uid}",
        name.replace('\\', ".").to_ascii_lowercase(),
        uid = unsafe { libc::getuid() }
    );
    CString::new(converted).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
}

fn last_error() -> io::Error {
    io::Error::last_os_error()
}

// ---------------------------------------------------------------------------
// Shared mapping (shm_open + mmap)
// ---------------------------------------------------------------------------

/// Owned POSIX shared-memory object plus one `mmap` view of it.
pub(crate) struct Mapping {
    fd: i32,
    base: *mut u8,
    len: usize,
    /// POSIX object name, kept so the creator can unlink on drop.
    cname: CString,
    /// True only for the producer-side create used to own the object name.
    creator: bool,
}

// SAFETY: a shared mapping is process-wide memory and the fd is not
// thread-affine; cross-process access to the mapped bytes is governed by
// the seqlock protocol, and all field accesses go through atomics. (Same
// reasoning as the Win32 implementation.)
unsafe impl Send for Mapping {}

impl Mapping {
    /// Creates the named mapping, or re-uses an already existing object (a
    /// producer restart while a consumer still holds the old object), and
    /// maps `size` bytes of it. The object is only ever grown, never shrunk.
    pub(crate) fn create_or_reuse(name: &str, size: usize) -> io::Result<Self> {
        if size == 0 {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        let cname = posix_name(name)?;
        // SAFETY: `cname` is NUL-terminated and outlives the call.
        let fd = unsafe { libc::shm_open(cname.as_ptr(), libc::O_CREAT | libc::O_RDWR, 0o600) };
        if fd < 0 {
            return Err(last_error());
        }
        let grow = (|| -> io::Result<()> {
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: `fd` is a valid open shm object; `st` is a valid out param.
            if unsafe { libc::fstat(fd, &mut st) } != 0 {
                return Err(last_error());
            }
            if st.st_size < size as libc::off_t {
                // SAFETY: `fd` is valid; growing a shared-memory object is
                // safe for existing mappings (they simply keep their length).
                if unsafe { libc::ftruncate(fd, size as libc::off_t) } != 0 {
                    return Err(last_error());
                }
            }
            Ok(())
        })();
        if let Err(e) = grow {
            // SAFETY: `fd` is owned by this function and not yet handed out.
            unsafe {
                libc::close(fd);
            }
            return Err(e);
        }
        let base = Self::map_view(fd, size)?;
        Ok(Self {
            fd,
            base,
            len: size,
            cname,
            creator: true,
        })
    }

    /// Opens the named mapping if it exists and maps `size` bytes of it.
    /// `Ok(None)` means "no producer" (no object with that name exists).
    pub(crate) fn open_existing(name: &str, size: usize) -> io::Result<Option<Self>> {
        if size == 0 {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        let cname = posix_name(name)?;
        // SAFETY: `cname` is NUL-terminated and outlives the call.
        let fd = unsafe { libc::shm_open(cname.as_ptr(), libc::O_RDWR, 0o600) };
        if fd < 0 {
            let err = last_error();
            if err.raw_os_error() == Some(libc::ENOENT) {
                return Ok(None);
            }
            return Err(err);
        }
        let check = (|| -> io::Result<()> {
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(fd, &mut st) } != 0 {
                return Err(last_error());
            }
            // Mapping past the end of the object would SIGBUS on access; a
            // producer may be between `shm_open(O_CREAT)` and `ftruncate`.
            if st.st_size < size as libc::off_t {
                return Err(io::Error::from(io::ErrorKind::InvalidData));
            }
            Ok(())
        })();
        if let Err(e) = check {
            unsafe {
                libc::close(fd);
            }
            return Err(e);
        }
        match Self::map_view(fd, size) {
            Ok(base) => Ok(Some(Self {
                fd,
                base,
                len: size,
                cname,
                creator: false,
            })),
            Err(e) => {
                // SAFETY: `fd` is owned by this function; no Mapping was built.
                unsafe {
                    libc::close(fd);
                }
                Err(e)
            }
        }
    }

    /// Replaces the current view with a view of `size` bytes of the same object.
    pub(crate) fn remap(&mut self, size: usize) -> io::Result<()> {
        if size == 0 {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        if self.len == size && !self.base.is_null() {
            return Ok(());
        }
        if !self.base.is_null() {
            // SAFETY: `base` is the only view owned by `self`, from mmap.
            unsafe {
                libc::munmap(self.base.cast(), self.len);
            }
            self.base = core::ptr::null_mut();
            self.len = 0;
        }
        // The new length must fit the object (refuse to map past EOF).
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `self.fd` is valid; `st` is a valid out param.
        if unsafe { libc::fstat(self.fd, &mut st) } != 0 {
            return Err(last_error());
        }
        if st.st_size < size as libc::off_t {
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
        let base = Self::map_view(self.fd, size)?;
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
    #[inline]
    pub(crate) fn header(&self) -> &Header {
        debug_assert!(self.len >= core::mem::size_of::<Header>());
        // SAFETY: the view is at least `HEADER_SIZE` bytes and page aligned,
        // so the 4096-byte, 8-byte aligned `Header` is valid at offset 0.
        unsafe { &*self.base.cast::<Header>() }
    }

    /// A borrowed window over one slot's header and pixels.
    #[inline]
    pub(crate) fn slot_view(&self, offset: usize, pixel_len: usize) -> SlotView {
        debug_assert_eq!(offset % 8, 0);
        debug_assert!(offset + SLOT_HEADER_SIZE <= self.len);
        debug_assert!(offset + SLOT_HEADER_SIZE + pixel_len <= self.len);
        // SAFETY: `offset` was validated against the mapped length by the
        // caller, so both pointers are inside the view; the slot header is
        // 8-byte aligned because slots start 64-byte aligned.
        unsafe {
            SlotView {
                header: self.base.add(offset).cast::<SlotHeader>(),
                pixels: self.base.add(offset + SLOT_HEADER_SIZE),
                pixel_len,
            }
        }
    }

    /// Maps `size` bytes of `fd`, returning the base address.
    fn map_view(fd: i32, size: usize) -> io::Result<*mut u8> {
        // SAFETY: `fd` is a valid open shm object and `size` was validated
        // to fit the object by the caller.
        let ptr = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            Err(last_error())
        } else {
            Ok(ptr.cast::<u8>())
        }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // The creator unlinks the name when no consumer is attached, so a
        // clean shutdown leaves no stale object in /dev/shm; while consumers
        // are attached the object (and their mappings) survive a producer
        // restart, exactly like the Win32 mapping object.
        let unlink = self.creator
            && self.len >= core::mem::size_of::<Header>()
            && self
                .header()
                .readers
                .load(Ordering::Relaxed)
                .saturating_sub(0)
                == 0;
        if !self.base.is_null() {
            // SAFETY: `base` was returned by mmap and is unmapped once here.
            unsafe {
                libc::munmap(self.base.cast(), self.len);
            }
            self.base = core::ptr::null_mut();
        }
        if self.fd >= 0 {
            // SAFETY: `fd` is owned by `self` and closed exactly once.
            unsafe {
                libc::close(self.fd);
            }
            self.fd = -1;
        }
        if unlink {
            // SAFETY: `cname` is NUL-terminated and outlives the call.
            unsafe {
                libc::shm_unlink(self.cname.as_ptr());
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Named auto-reset event (named POSIX semaphore, drained before posting)
// ---------------------------------------------------------------------------

/// Owned named semaphore used as the "frame ready" signal.
pub(crate) struct Event {
    sem: *mut libc::sem_t,
}

// SAFETY: a named semaphore handle is not thread-affine (same reasoning as
// the Win32 event handle).
unsafe impl Send for Event {}

impl Event {
    /// Creates (or, across a producer restart, re-opens) the named event.
    pub(crate) fn create(name: &str) -> io::Result<Self> {
        let cname = posix_name(name)?;
        // SAFETY: `cname` is NUL-terminated and outlives the call.
        let sem = unsafe { libc::sem_open(cname.as_ptr(), libc::O_CREAT, 0o600, 0) };
        if sem == libc::SEM_FAILED || sem.is_null() {
            return Err(last_error());
        }
        Ok(Self { sem })
    }

    /// Opens the existing named event for waiting.
    pub(crate) fn open(name: &str) -> io::Result<Self> {
        let cname = posix_name(name)?;
        // SAFETY: `cname` is NUL-terminated and outlives the call.
        let sem = unsafe { libc::sem_open(cname.as_ptr(), 0) };
        if sem == libc::SEM_FAILED || sem.is_null() {
            return Err(last_error());
        }
        Ok(Self { sem })
    }

    /// Signals the event, waking one waiter. Any pending wake-up is drained
    /// first, which emulates an auto-reset event on a counting semaphore and
    /// keeps the count bounded when nobody is waiting.
    pub(crate) fn set(&self) -> io::Result<()> {
        // SAFETY: `self.sem` is a valid open named semaphore.
        unsafe { while libc::sem_trywait(self.sem) == 0 {} }
        // SAFETY: as above.
        if unsafe { libc::sem_post(self.sem) } != 0 {
            let err = last_error();
            // EOVERFLOW only means a wake-up is already pending (a consumer
            // raced the drain above): the signal is effectively delivered.
            if err.raw_os_error() != Some(libc::EOVERFLOW) {
                return Err(err);
            }
        }
        Ok(())
    }

    /// Waits up to `timeout_ms` for the event; `true` if it was signalled.
    #[inline]
    pub(crate) fn wait(&self, timeout_ms: u32) -> bool {
        let mut deadline: libc::timespec = unsafe { std::mem::zeroed() };
        // SAFETY: `deadline` is a valid out param.
        if unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut deadline) } != 0 {
            return false;
        }
        deadline.tv_sec += (timeout_ms / 1000) as libc::time_t;
        deadline.tv_nsec += ((timeout_ms % 1000) as libc::time_t) * 1_000_000;
        if deadline.tv_nsec >= 1_000_000_000 {
            deadline.tv_sec += 1;
            deadline.tv_nsec -= 1_000_000_000;
        }
        // SAFETY: `self.sem` is valid and `deadline` is a valid absolute
        // CLOCK_REALTIME deadline.
        unsafe { libc::sem_timedwait(self.sem, &deadline) == 0 }
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        if !self.sem.is_null() && self.sem != libc::SEM_FAILED {
            // SAFETY: `self.sem` is owned by `self` and closed exactly once.
            unsafe {
                libc::sem_close(self.sem);
            }
            self.sem = core::ptr::null_mut();
        }
        // Deliberately no `sem_unlink` here: a consumer may still hold this
        // semaphore open across a producer restart (exactly like the Win32
        // event object), and unlinking would orphan it on a dead semaphore
        // while the restarted producer signals a fresh one. The named
        // semaphore is tiny and is re-opened by the next producer; the tests
        // unlink it explicitly between runs.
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
