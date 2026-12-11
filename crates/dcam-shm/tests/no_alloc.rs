//! Proves that the producer/consumer hot path performs **zero** Rust heap
//! allocations after construction.
//!
//! This is a harness-less integration test (`harness = false`) so the
//! measurement runs single-threaded and deterministically; the process exits
//! non-zero if the counted allocations differ or a frame fails to round-trip.
//!
//! Run with: `cargo test -p dcam-shm --test no_alloc`
//!
//! Note: only the crate's own allocation activity is observable here — Windows
//! kernel calls obviously may allocate inside the OS, which is out of scope.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use dcam_shm::{Consumer, Producer};

/// Allocator shim that counts every Rust-level allocation.
struct CountingAllocator;

static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: forwarding to the system allocator with the same layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: forwarding to the system allocator with the same pointer and
        // layout this allocator returned.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: forwarding to the system allocator with the same pointer and
        // layouts this allocator returned.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: forwarding to the system allocator with the same layout.
        unsafe { System.alloc_zeroed(layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn main() {
    let producer = Producer::create(320, 240, 30).expect("create producer");
    let mut consumer = Consumer::open().expect("open consumer");
    let frame_bytes = producer.frame_bytes();
    assert_eq!(frame_bytes, consumer.frame_bytes());

    let source = vec![0xA5u8; frame_bytes];
    let mut destination = vec![0u8; frame_bytes];

    // Warm-up outside the measured region.
    for _ in 0..16 {
        producer.publish(&source).expect("warm-up publish");
        let _ = consumer.wait(1_000);
        let _ = consumer.read_latest(&mut destination);
    }

    let before = ALLOCATIONS.load(Ordering::Relaxed);
    const ITERATIONS: u32 = 1_000;
    let mut delivered = 0u32;

    for _ in 0..ITERATIONS {
        producer.publish(&source).expect("publish");
        let _ = consumer.wait(1_000);
        if let Some(info) = consumer.read_latest(&mut destination) {
            assert!(info.seq > 0);
            assert_eq!(destination[0], 0xA5);
            delivered += 1;
        }
    }

    let after = ALLOCATIONS.load(Ordering::Relaxed);
    let allocated = after - before;

    assert_eq!(
        delivered, ITERATIONS,
        "every published frame must be delivered"
    );
    assert_eq!(
        allocated, 0,
        "publish/wait/read_latest must not allocate; {allocated} allocations in {ITERATIONS} iterations"
    );

    // Control: prove the counter actually observes allocations.
    let control = String::from("allocation control");
    assert!(!control.is_empty());
    assert!(
        ALLOCATIONS.load(Ordering::Relaxed) > after,
        "allocation counter is not working"
    );

    println!(
        "dcam-shm: {ITERATIONS} publish/wait/read_latest iterations, {delivered} frames delivered, \
         {allocated} Rust allocations in the hot path"
    );
}
