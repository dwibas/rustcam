//! Steady-state allocation behaviour of the decoder.
//!
//! This is an integration test (its own binary), so the counting allocator
//! below measures only the code exercised here. Both profiles are measured from
//! one single test so nothing else can allocate concurrently and skew the
//! counters.
//!
//! The decoder's own buffers are allocation-free after the first frame of a
//! given size: `rgb()`/`rgba()` lengths stay constant and the `decode_into`
//! path never touches the decoder's buffers at all.
//!
//! `zune-jpeg` 0.5.15 does allocate a small, *constant* set of internal scratch
//! buffers at the start of every `decode_into` call (coefficient rows,
//! upsampler scratch). Those are upstream-internal and cannot be reused through
//! its public API, so the test pins the profile instead of demanding zero: it
//! must be identical for every steady-state frame and must never grow.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use dcam_codec::JpegDecoder;

/// Counting wrapper around the system allocator (test binary only).
struct CountingAllocator;

static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static ALLOCATED_BYTES: AtomicUsize = AtomicUsize::new(0);

// SAFETY: forwards every call to `System`, which is a valid `GlobalAlloc`, and
// only increments atomics before/after doing so.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        ALLOCATED_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        // SAFETY: same contract as the caller's call.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as the caller's call.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// A small real 4:2:0 frame (small enough to decode quickly even in debug
/// builds; the allocation profile is constant per frame and independent of the
/// frame size).
const JPEG_320X240: &[u8] = include_bytes!("fixtures/pattern_320x240.jpg");

/// Allocations (count, bytes) performed while running `op`.
fn measure<T>(op: impl FnOnce() -> T) -> (usize, usize, T) {
    let allocations = ALLOCATIONS.load(Ordering::Relaxed);
    let bytes = ALLOCATED_BYTES.load(Ordering::Relaxed);
    let result = op();
    (
        ALLOCATIONS.load(Ordering::Relaxed) - allocations,
        ALLOCATED_BYTES.load(Ordering::Relaxed) - bytes,
        result,
    )
}

fn assert_constant_profile(profiles: &[(usize, usize)], label: &str) {
    let first = profiles[0];
    for (index, &profile) in profiles.iter().enumerate().skip(1) {
        assert_eq!(
            profile, first,
            "{label}: allocation profile changed at steady-state frame {index} \
             (first frame {first:?}, now {profile:?}); steady-state cost must be constant"
        );
    }
}

fn decode_allocations(jpeg: &[u8]) {
    let mut decoder = JpegDecoder::new();

    // First frame: allocates the persistent RGB8/RGBA8 buffers.
    let (cold_allocs, cold_bytes, dimensions) = measure(|| decoder.decode(jpeg).unwrap());
    assert_eq!(dimensions, (320, 240));
    assert!(
        cold_allocs > 0,
        "first decode must allocate the output buffers"
    );
    let rgb_len = decoder.rgb().len();
    let rgba_len = decoder.rgba().len();

    let mut per_frame = Vec::new();
    for _ in 0..60 {
        let (allocs, bytes, dimensions) = measure(|| decoder.decode(jpeg).unwrap());
        assert_eq!(dimensions, (320, 240));
        per_frame.push((allocs, bytes));
        // Our output buffers never grow after the first frame.
        assert_eq!(decoder.rgb().len(), rgb_len);
        assert_eq!(decoder.rgba().len(), rgba_len);
    }
    assert_constant_profile(&per_frame, "decode()");

    println!(
        "decode(): first frame {cold_allocs} allocs / {cold_bytes} B; \
         steady state {} allocs / {} B per frame; rgb_len={rgb_len} rgba_len={rgba_len}",
        per_frame[0].0, per_frame[0].1
    );
}

fn decode_into_allocations(jpeg: &[u8]) {
    let mut decoder = JpegDecoder::new();
    let mut out = vec![0u8; 320 * 240 * 4];

    let (cold_allocs, _, dimensions) = measure(|| decoder.decode_into(jpeg, &mut out).unwrap());
    assert_eq!(dimensions, (320, 240));
    // The direct path does not touch the decoder's own pixel buffers.
    assert!(decoder.rgba().is_empty());
    assert!(decoder.rgb().is_empty());

    let mut per_frame = Vec::new();
    for _ in 0..60 {
        let (allocs, bytes, dimensions) = measure(|| decoder.decode_into(jpeg, &mut out).unwrap());
        assert_eq!(dimensions, (320, 240));
        per_frame.push((allocs, bytes));
    }
    assert_constant_profile(&per_frame, "decode_into()");

    println!(
        "decode_into(): first frame {cold_allocs} allocs; steady state {} allocs / {} B per frame",
        per_frame[0].0, per_frame[0].1
    );
}

#[test]
fn steady_state_allocation_profile() {
    decode_allocations(JPEG_320X240);
    decode_into_allocations(JPEG_320X240);
}
