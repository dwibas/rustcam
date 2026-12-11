//! Unit tests for the frozen layout, the seqlock read path, and the full
//! producer/consumer handshake (including restarts and torn writes).
//!
//! The channel name is a frozen constant, so all tests that touch the mapping
//! are serialised by [`CHANNEL_TEST_LOCK`]. Every test drops its producer and
//! consumer before releasing the lock, so each test starts from "no channel".

use core::mem::{align_of, offset_of, size_of};
use core::sync::atomic::Ordering;
use std::io;
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use crate::consumer::Consumer;
use crate::ffi;
use crate::header::{
    Header, SlotHeader, BYTES_PER_PIXEL, EVENT_NAME, FORMAT_BGRA8, HEADER_SIZE, MAGIC, MAP_NAME,
    MAX_DIMENSION, SLOT_COUNT, VERSION,
};
use crate::layout::{Layout, RawHeader};
use crate::producer::Producer;

/// The frozen mapping/event names are process-global, so channel tests must not
/// overlap. Poisoning is ignored: a panicking test unwinds (dropping its
/// handles) before the next one acquires the lock.
static CHANNEL_TEST_LOCK: Mutex<()> = Mutex::new(());

fn lock_channel() -> MutexGuard<'static, ()> {
    // On Unix the named objects live in /dev/shm until unlinked, so a test
    // whose consumer outlived its producer can leave a stale channel behind
    // (on Windows the kernel destroys the objects with the last handle).
    // Tests hold this lock and have no live endpoints by construction, so
    // unlinking here restores the "no channel" starting state.
    let guard = CHANNEL_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    #[cfg(unix)]
    {
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        for name in [
            format!("/local.rustcam.frame.v1.{uid}"),
            format!("/local.rustcam.frame.v1.ready.{uid}"),
        ] {
            let cname = std::ffi::CString::new(name).unwrap();
            // SAFETY: `cname` is NUL-terminated; errors (absent) are ignored.
            unsafe {
                libc::shm_unlink(cname.as_ptr());
                libc::sem_unlink(cname.as_ptr());
            }
        }
    }
    guard
}

/// Expected `slot_stride` for a frame, straight from ARCHITECTURE.md §3:
/// `align_up(16 + stride*height, 64)`.
fn expected_slot_stride(frame_bytes: usize) -> u64 {
    (16 + frame_bytes as u64).div_ceil(64) * 64
}

fn expected_mapping_size(frame_bytes: usize) -> usize {
    HEADER_SIZE + SLOT_COUNT as usize * expected_slot_stride(frame_bytes) as usize
}

/// Deterministic, non-uniform frame contents that make a partially copied or
/// misaligned copy obvious.
fn frame_buffer(width: u32, height: u32, seed: u8) -> Vec<u8> {
    let len = width as usize * BYTES_PER_PIXEL as usize * height as usize;
    (0..len)
        .map(|index| seed.wrapping_add((index % 251) as u8))
        .collect()
}

// ---------------------------------------------------------------------------
// Frozen constants and ABI
// ---------------------------------------------------------------------------

#[test]
fn constants_match_frozen_contract() {
    assert_eq!(MAGIC, 0x5253_5643);
    assert_eq!(VERSION, 1);
    assert_eq!(MAP_NAME, r"Local\RustCam.Frame.v1");
    assert_eq!(EVENT_NAME, r"Local\RustCam.Frame.v1.ready");
    assert_eq!(HEADER_SIZE, 4096);
    assert_eq!(SLOT_COUNT, 3);
    assert_eq!(FORMAT_BGRA8, 1);
    assert_eq!(BYTES_PER_PIXEL, 4);
    assert_eq!(MAX_DIMENSION, 8192);
}

#[test]
fn header_layout_matches_frozen_offsets() {
    assert_eq!(size_of::<Header>(), HEADER_SIZE);
    assert_eq!(align_of::<Header>(), 8);

    assert_eq!(offset_of!(Header, magic), 0);
    assert_eq!(offset_of!(Header, version), 4);
    assert_eq!(offset_of!(Header, width), 8);
    assert_eq!(offset_of!(Header, height), 12);
    assert_eq!(offset_of!(Header, stride), 16);
    assert_eq!(offset_of!(Header, format), 20);
    assert_eq!(offset_of!(Header, fps), 24);
    assert_eq!(offset_of!(Header, slot_count), 28);
    assert_eq!(offset_of!(Header, slot_stride), 32);
    assert_eq!(offset_of!(Header, slots_offset), 40);
    assert_eq!(offset_of!(Header, seq), 48);
    assert_eq!(offset_of!(Header, latest), 56);
    assert_eq!(offset_of!(Header, readers), 60);
    assert_eq!(offset_of!(Header, write_ms), 64);
    assert_eq!(offset_of!(Header, _reserved), 72);

    assert_eq!(size_of::<SlotHeader>(), 16);
    assert_eq!(align_of::<SlotHeader>(), 8);
    assert_eq!(offset_of!(SlotHeader, seq), 0);
    assert_eq!(offset_of!(SlotHeader, ts_ms), 8);
}

// ---------------------------------------------------------------------------
// Layout math and header validation
// ---------------------------------------------------------------------------

#[test]
fn layout_geometry_math() {
    let layout = Layout::new(640, 480).expect("640x480 is valid");
    assert_eq!(layout.stride, 640 * 4);
    assert_eq!(layout.frame_bytes, 640 * 4 * 480);
    assert_eq!(layout.slot_stride, expected_slot_stride(layout.frame_bytes));
    assert_eq!(layout.slots_offset, HEADER_SIZE as u64);
    assert_eq!(
        layout.mapping_size,
        expected_mapping_size(layout.frame_bytes)
    );
    assert_eq!(layout.slot_stride % 64, 0);

    // Slots are contiguous 64-byte aligned blocks and pixels start at +16.
    for index in 0..SLOT_COUNT {
        let offset = layout.slot_offset(index).expect("slot in range");
        assert_eq!(
            offset,
            HEADER_SIZE + index as usize * layout.slot_stride as usize
        );
        assert_eq!(offset % 64, 0);
        assert_eq!((offset + 16) % 8, 0);
        assert!(offset + 16 + layout.frame_bytes <= layout.mapping_size);
    }
    assert_eq!(layout.slot_offset(SLOT_COUNT), None);

    // Odd widths exercise the 4-byte copy path.
    let odd = Layout::new(3, 5).expect("3x5 is valid");
    assert_eq!(odd.stride, 12);
    assert_eq!(odd.frame_bytes, 60);
    assert_eq!(odd.slot_stride, expected_slot_stride(60));

    // Largest accepted frame; still fits the u32 mapping-size arguments.
    let max = Layout::new(MAX_DIMENSION, MAX_DIMENSION).expect("max dimension is valid");
    assert_eq!(max.frame_bytes, 8192 * 4 * 8192);
    assert!(max.mapping_size > 0);
}

#[test]
fn layout_rejects_bad_dimensions() {
    for (width, height) in [
        (0, 0),
        (0, 480),
        (640, 0),
        (MAX_DIMENSION + 1, 1),
        (1, MAX_DIMENSION + 1),
        (u32::MAX, 1),
        (1, u32::MAX),
        (u32::MAX, u32::MAX),
    ] {
        assert!(
            Layout::new(width, height).is_none(),
            "{width}x{height} must be rejected"
        );
    }
}

#[test]
fn raw_header_validation_rejects_inconsistent_geometry() {
    let layout = Layout::new(640, 480).expect("valid");
    let valid = RawHeader::for_layout(layout, 30);
    assert_eq!(valid.to_layout(), Some(layout));

    // Foreign or corrupt headers must be rejected field by field.
    let mutations: [(&str, RawHeader); 9] = [
        ("magic", RawHeader { magic: 0, ..valid }),
        (
            "version",
            RawHeader {
                version: 2,
                ..valid
            },
        ),
        ("format", RawHeader { format: 0, ..valid }),
        ("width-zero", RawHeader { width: 0, ..valid }),
        (
            "too-large",
            RawHeader {
                width: MAX_DIMENSION + 1,
                ..valid
            },
        ),
        (
            "stride",
            RawHeader {
                stride: 1280,
                ..valid
            },
        ),
        (
            "slot-count",
            RawHeader {
                slot_count: SLOT_COUNT + 1,
                ..valid
            },
        ),
        (
            "slot-stride",
            RawHeader {
                slot_stride: valid.slot_stride + 64,
                ..valid
            },
        ),
        (
            "slots-offset",
            RawHeader {
                slots_offset: valid.slots_offset + 64,
                ..valid
            },
        ),
    ];
    for (name, header) in mutations {
        assert_eq!(
            header.to_layout(),
            None,
            "mutation `{name}` must be rejected"
        );
    }
}

// ---------------------------------------------------------------------------
// Producer creation / header initialisation
// ---------------------------------------------------------------------------

#[test]
fn producer_initialises_header_and_mapping() {
    let _guard = lock_channel();
    let producer = Producer::create(320, 240, 25).expect("create");
    let layout = producer.test_layout();
    let header = producer.header();

    assert_eq!(header.magic, MAGIC);
    assert_eq!(header.version, VERSION);
    assert_eq!(header.width, 320);
    assert_eq!(header.height, 240);
    assert_eq!(header.stride, 320 * 4);
    assert_eq!(header.format, FORMAT_BGRA8);
    assert_eq!(header.fps, 25);
    assert_eq!(header.slot_count, SLOT_COUNT);
    assert_eq!(header.slot_stride, layout.slot_stride);
    assert_eq!(header.slots_offset, HEADER_SIZE as u64);
    assert_eq!(header.seq.load(Ordering::Acquire), 0);
    assert_eq!(header.latest.load(Ordering::Acquire), u32::MAX);
    assert_eq!(header.readers.load(Ordering::Acquire), 0);

    assert_eq!(producer.frame_bytes(), layout.frame_bytes);
    assert_eq!(producer.frame_bytes(), 320 * 4 * 240);
    assert_eq!(producer.test_mapping_len(), layout.mapping_size);
    assert_eq!(
        layout.mapping_size,
        expected_mapping_size(layout.frame_bytes)
    );

    // The mapping is exactly header + three fully usable slots.
    for index in 0..SLOT_COUNT {
        let offset = producer.test_slot_offset(index);
        assert_eq!(offset, layout.slot_offset(index).expect("slot in range"));
        assert_eq!(producer.test_slot_seq(index), 0, "slots start empty");
    }
}

#[test]
fn create_rejects_bad_dimensions() {
    let _guard = lock_channel();
    for (width, height) in [
        (0, 0),
        (0, 240),
        (320, 0),
        (MAX_DIMENSION + 1, 1),
        (1, MAX_DIMENSION + 1),
        (u32::MAX, u32::MAX),
    ] {
        let err = Producer::create(width, height, 30)
            .err()
            .unwrap_or_else(|| panic!("{width}x{height} must be rejected"));
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}

// ---------------------------------------------------------------------------
// Round trips
// ---------------------------------------------------------------------------

#[test]
fn publish_read_round_trip() {
    let _guard = lock_channel();
    let (width, height) = (64, 48);
    let producer = Producer::create(width, height, 30).expect("create");
    let mut consumer = Consumer::open().expect("open");

    assert_eq!(consumer.frame_bytes(), producer.frame_bytes());
    assert_eq!(consumer.frame_bytes(), width as usize * 4 * height as usize);

    let frame = frame_buffer(width, height, 0x11);
    producer.publish(&frame).expect("publish");

    assert!(consumer.wait(1_000), "publish must signal the event");
    let mut dst = vec![0u8; consumer.frame_bytes()];
    let info = consumer.read_latest(&mut dst).expect("first frame");

    assert_eq!(info.width, width);
    assert_eq!(info.height, height);
    assert_eq!(info.stride, width * 4);
    assert_eq!(info.seq, 1);
    assert_eq!(info.frame_bytes(), frame.len());
    assert_eq!(dst, frame, "published pixels must round-trip byte for byte");
    assert!(
        info.ts_ms < 60_000,
        "timestamp is producer-clock ms, got {}",
        info.ts_ms
    );

    // No new publication since the last successful read -> None (not a repeat).
    assert_eq!(consumer.read_latest(&mut dst), None);
    assert_eq!(consumer.test_last_seq(), 1);
}

#[test]
fn publish_rejects_wrong_sized_buffers() {
    let _guard = lock_channel();
    let producer = Producer::create(32, 16, 30).expect("create");
    let frame_bytes = producer.frame_bytes();

    // Zero-length frame, explicit requirement of the contract.
    assert_eq!(
        producer.publish(&[]).err().map(|err| err.kind()),
        Some(io::ErrorKind::InvalidInput)
    );
    assert_eq!(
        producer
            .publish(&vec![0u8; frame_bytes - 1])
            .err()
            .map(|err| err.kind()),
        Some(io::ErrorKind::InvalidInput)
    );
    assert_eq!(
        producer
            .publish(&vec![0u8; frame_bytes + 1])
            .err()
            .map(|err| err.kind()),
        Some(io::ErrorKind::InvalidInput)
    );
    assert!(producer.publish(&vec![0u8; frame_bytes]).is_ok());
}

#[test]
fn odd_width_frames_round_trip() {
    let _guard = lock_channel();
    // Widths that are not a multiple of 2 exercise the 4-byte (and byte-tail)
    // copy paths in the seqlock pixel copy.
    for (width, height) in [(1u32, 1u32), (3, 5), (7, 2), (5, 3), (2, 2)] {
        let producer = Producer::create(width, height, 30).expect("create");
        let mut consumer = Consumer::open().expect("open");
        let frame = frame_buffer(width, height, 0x5A);
        assert_eq!(frame.len(), producer.frame_bytes());

        producer.publish(&frame).expect("publish");
        assert!(consumer.wait(1_000));
        let mut dst = vec![0u8; consumer.frame_bytes()];
        let info = consumer.read_latest(&mut dst).expect("frame");
        assert_eq!(info.seq, 1);
        assert_eq!(dst, frame, "{width}x{height} must round-trip");
    }
}

#[test]
fn newest_frame_wins_over_intermediate_slots() {
    let _guard = lock_channel();
    let (width, height) = (64, 48);
    let producer = Producer::create(width, height, 30).expect("create");
    let mut consumer = Consumer::open().expect("open");

    // Publish nine frames without reading: the ring rotates 3 times, the reader
    // must deliver the newest frame, not the oldest buffered one.
    for seq in 1u64..=9 {
        let mut frame = frame_buffer(width, height, seq as u8);
        frame[..8].copy_from_slice(&seq.to_le_bytes());
        producer.publish(&frame).expect("publish");
    }

    let mut dst = vec![0u8; consumer.frame_bytes()];
    let info = consumer.read_latest(&mut dst).expect("newest frame");
    assert_eq!(info.seq, 9);
    assert_eq!(&dst[..8], &9u64.to_le_bytes());
    assert_eq!(consumer.read_latest(&mut dst), None);
}

#[test]
fn slot_rotation_cycles_over_three_slots() {
    let _guard = lock_channel();
    let producer = Producer::create(16, 16, 30).expect("create");
    let frame = vec![0x7Fu8; producer.frame_bytes()];

    for seq in 1u64..=7 {
        producer.publish(&frame).expect("publish");
        let header_seq = producer.header().seq.load(Ordering::Acquire);
        let latest = producer.header().latest.load(Ordering::Acquire);
        assert_eq!(header_seq, seq);
        // 1-based frame number modulo the slot count.
        assert_eq!(latest, (seq % u64::from(SLOT_COUNT)) as u32);
        // Each slot carries the seqlock value of the frame it holds.
        assert_eq!(
            producer.test_slot_seq(latest),
            seq << 1,
            "slot must be complete with frame seq {seq}"
        );
    }
}

// ---------------------------------------------------------------------------
// Torn writes / corrupt state
// ---------------------------------------------------------------------------

#[test]
fn torn_write_is_rejected_until_slot_completes() {
    let _guard = lock_channel();
    let (width, height) = (64, 48);
    let producer = Producer::create(width, height, 30).expect("create");
    let mut consumer = Consumer::open().expect("open");

    let frame = frame_buffer(width, height, 0x33);
    producer.publish(&frame).expect("publish");
    assert!(consumer.wait(1_000));

    let latest = producer.header().latest.load(Ordering::Acquire);
    assert!(latest < SLOT_COUNT);

    // Simulate a producer that died (or is still busy) with the newest slot in
    // the "write in progress" state (odd seqlock word).
    producer.test_set_slot_seq(latest, (1u64 << 1) | 1);

    let mut dst = vec![0u8; consumer.frame_bytes()];
    assert_eq!(
        consumer.read_latest(&mut dst),
        None,
        "an odd seqlock word must never be delivered as a frame"
    );
    // The failed read must not have advanced the delivery point.
    assert_eq!(consumer.test_last_seq(), 0);

    // Once the slot is complete again, the frame is delivered.
    producer.test_set_slot_seq(latest, 1u64 << 1);
    let info = consumer.read_latest(&mut dst).expect("completed slot");
    assert_eq!(info.seq, 1);
    assert_eq!(dst, frame);
}

#[test]
fn all_torn_slots_return_none_without_panic() {
    let _guard = lock_channel();
    let producer = Producer::create(32, 16, 30).expect("create");
    let mut consumer = Consumer::open().expect("open");
    let frame = vec![0x5Au8; producer.frame_bytes()];

    for _ in 0..SLOT_COUNT {
        producer.publish(&frame).expect("publish");
    }
    // Every slot looks like it is being written right now.
    for index in 0..SLOT_COUNT {
        producer.test_set_slot_seq(index, (7u64 << 1) | 1);
    }

    let mut dst = vec![0u8; consumer.frame_bytes()];
    assert_eq!(consumer.read_latest(&mut dst), None);
}

#[test]
fn out_of_range_latest_is_ignored() {
    let _guard = lock_channel();
    let producer = Producer::create(32, 16, 30).expect("create");
    let mut consumer = Consumer::open().expect("open");
    let frame = vec![0x22u8; producer.frame_bytes()];
    let mut dst = vec![0u8; consumer.frame_bytes()];

    // A producer that publishes nothing leaves `latest == u32::MAX`.
    assert_eq!(consumer.read_latest(&mut dst), None);

    // Corrupt/foreign indices must be range-checked, never dereferenced.
    producer.header().latest.store(99, Ordering::Release);
    assert_eq!(consumer.read_latest(&mut dst), None);
    producer.header().latest.store(u32::MAX, Ordering::Release);
    assert_eq!(consumer.read_latest(&mut dst), None);

    // A real frame restores normal operation.
    producer.publish(&frame).expect("publish");
    assert_eq!(consumer.read_latest(&mut dst).map(|info| info.seq), Some(1));
}

#[test]
fn dst_too_small_returns_none_instead_of_panicking() {
    let _guard = lock_channel();
    let producer = Producer::create(64, 48, 30).expect("create");
    let mut consumer = Consumer::open().expect("open");
    let frame = frame_buffer(64, 48, 0x77);

    producer.publish(&frame).expect("publish");
    assert!(consumer.wait(1_000));

    let mut short = vec![0u8; consumer.frame_bytes() - 1];
    assert_eq!(consumer.read_latest(&mut short), None);

    // A correctly sized buffer still gets the frame.
    let mut dst = vec![0u8; consumer.frame_bytes()];
    assert_eq!(consumer.read_latest(&mut dst).map(|info| info.seq), Some(1));
    assert_eq!(dst, frame);
}

#[test]
fn invalid_header_is_rejected_by_open_and_by_read() {
    let _guard = lock_channel();
    let producer = Producer::create(64, 48, 30).expect("create");

    // A producer that is re-initialising the channel clears the magic.
    ffi::set_header_magic(producer.header(), 0);
    assert_eq!(
        Consumer::open().err().map(|err| err.kind()),
        Some(io::ErrorKind::InvalidData)
    );

    ffi::set_header_magic(producer.header(), MAGIC);
    ffi::set_header_version(producer.header(), VERSION + 1);
    assert_eq!(
        Consumer::open().err().map(|err| err.kind()),
        Some(io::ErrorKind::InvalidData)
    );
    ffi::set_header_version(producer.header(), VERSION);

    let mut consumer = Consumer::open().expect("restored header must open");
    let mut dst = vec![0u8; consumer.frame_bytes()];

    // While invalid, reads must fail closed rather than trust `latest`.
    ffi::set_header_magic(producer.header(), 0);
    let frame = frame_buffer(64, 48, 0x01);
    producer.publish(&frame).expect("publish");
    assert_eq!(consumer.read_latest(&mut dst), None);
    ffi::set_header_magic(producer.header(), MAGIC);
    assert_eq!(consumer.read_latest(&mut dst).map(|info| info.seq), Some(1));
}

// ---------------------------------------------------------------------------
// Attachment / lifecycle
// ---------------------------------------------------------------------------

#[test]
fn consumer_open_without_producer_is_not_found() {
    let _guard = lock_channel();
    assert_eq!(
        Consumer::open().err().map(|err| err.kind()),
        Some(io::ErrorKind::NotFound)
    );
}

#[test]
fn readers_counter_tracks_attached_consumers() {
    let _guard = lock_channel();
    let producer = Producer::create(32, 16, 30).expect("create");
    let readers = || producer.header().readers.load(Ordering::Acquire);

    assert_eq!(readers(), 0);
    let first = Consumer::open().expect("first consumer");
    assert_eq!(readers(), 1);
    let second = Consumer::open().expect("second consumer");
    assert_eq!(readers(), 2);
    drop(first);
    assert_eq!(readers(), 1);
    drop(second);
    assert_eq!(readers(), 0);
}

#[test]
fn event_wait_is_auto_reset() {
    let _guard = lock_channel();
    let producer = Producer::create(32, 16, 30).expect("create");
    let consumer = Consumer::open().expect("open");

    assert!(!consumer.wait(20), "nothing published yet");
    let frame = vec![0x44u8; producer.frame_bytes()];
    producer.publish(&frame).expect("publish");
    assert!(consumer.wait(1_000), "publish must signal the event");
    assert!(
        !consumer.wait(20),
        "auto-reset event: one publish wakes exactly one wait"
    );
    producer.publish(&frame).expect("publish");
    assert!(consumer.wait(1_000));
}

#[test]
fn consumer_survives_producer_restart() {
    let _guard = lock_channel();
    let (width, height) = (64, 48);

    let first = Producer::create(width, height, 30).expect("create first");
    let mut consumer = Consumer::open().expect("open");
    assert_eq!(consumer.header().magic, MAGIC);

    let frame = frame_buffer(width, height, 0x40);
    for _ in 0..5 {
        first.publish(&frame).expect("publish");
    }
    let mut dst = vec![0u8; consumer.frame_bytes()];
    let info = consumer
        .read_latest(&mut dst)
        .expect("last frame of first run");
    assert_eq!(info.seq, 5);

    // Producer process/instance goes away; the consumer's handles keep the
    // kernel objects alive, exactly as when the app restarts.
    drop(first);

    let second = Producer::create(width, height, 30).expect("create second");
    assert_eq!(
        second.header().seq.load(Ordering::Acquire),
        5,
        "a restarted producer carries the frame counter forward"
    );
    assert_eq!(second.header().magic, MAGIC);

    // The restarted producer continues at seq 6; the consumer resumes on the
    // very next publish instead of waiting for a reset counter to catch up.
    let frame2 = frame_buffer(width, height, 0x80);
    second.publish(&frame2).expect("publish after restart");
    assert!(
        consumer.wait(1_000),
        "consumer must be woken by the restarted producer"
    );
    let info = consumer
        .read_latest(&mut dst)
        .expect("frame from the restarted producer");
    assert_eq!(info.seq, 6, "frame counter continues across the restart");
    assert_eq!(dst, frame2);

    second
        .publish(&frame2)
        .expect("second publish after restart");
    assert!(consumer.wait(1_000));
    let info = consumer.read_latest(&mut dst).expect("second frame");
    assert_eq!(info.seq, 7);
    assert_eq!(consumer.test_last_header_seq(), 7);
}

#[test]
fn consumer_recovers_when_restart_loses_the_frame_counter() {
    let _guard = lock_channel();
    let (width, height) = (64, 48);

    let first = Producer::create(width, height, 30).expect("create first");
    let mut consumer = Consumer::open().expect("open");
    let frame = frame_buffer(width, height, 0x40);
    for _ in 0..5 {
        first.publish(&frame).expect("publish");
    }
    let mut dst = vec![0u8; consumer.frame_bytes()];
    assert_eq!(consumer.read_latest(&mut dst).map(|info| info.seq), Some(5));

    // Simulate a producer that crashed while (re)initialising the channel: the
    // old header is invalid, so the restart cannot carry the counter forward.
    drop(first);
    ffi::set_header_magic(consumer.header(), 0);
    let second = Producer::create(width, height, 30).expect("create second");
    assert_eq!(second.header().seq.load(Ordering::Acquire), 0);

    second.publish(&frame).expect("publish");
    assert!(consumer.wait(1_000));
    let info = consumer
        .read_latest(&mut dst)
        .expect("consumer must detect the counter regression");
    assert_eq!(info.seq, 1);
    assert_eq!(consumer.test_last_seq(), 1);
}

#[test]
fn restart_with_smaller_geometry_is_tolerated_by_attached_consumer() {
    let _guard = lock_channel();

    let big = Producer::create(640, 480, 30).expect("create big");
    let mut consumer = Consumer::open().expect("open");
    let big_dst = big.frame_bytes();
    let frame = frame_buffer(640, 480, 0x21);
    big.publish(&frame).expect("publish");
    let mut dst = vec![0u8; big_dst];
    assert_eq!(consumer.read_latest(&mut dst).map(|info| info.seq), Some(1));

    // Restart smaller: the old (larger) mapping object is reused, the header is
    // re-initialised with the smaller geometry.
    drop(big);
    let small = Producer::create(320, 240, 30).expect("create small");
    let small_frame = frame_buffer(320, 240, 0x99);
    small.publish(&small_frame).expect("publish");

    assert!(consumer.wait(1_000));
    let info = consumer
        .read_latest(&mut dst)
        .expect("smaller frame after restart");
    assert_eq!(info.width, 320);
    assert_eq!(info.height, 240);
    assert_eq!(info.seq, 2, "frame counter continues across the restart");
    assert_eq!(&dst[..info.frame_bytes()], &small_frame[..]);
    assert_eq!(consumer.frame_bytes(), small_frame.len());
}

#[test]
fn producer_restart_with_larger_geometry_fails_until_consumer_detaches() {
    let _guard = lock_channel();

    let small = Producer::create(320, 240, 30).expect("create small");
    let consumer = Consumer::open().expect("open");

    // The consumer keeps the small mapping object alive; a restarted producer
    // asking for a bigger geometry must fail *cleanly* on Windows (documented
    // limitation) and must not corrupt the attached consumer. On Unix the
    // shared-memory object is growable, so the larger restart simply succeeds
    // (the stale consumer keeps its smaller view and must reopen, as
    // `read_latest` returning None for the new geometry shows).
    drop(small);
    #[cfg(windows)]
    {
        let err = Producer::create(640, 480, 30)
            .expect_err("stale consumer must prevent a larger mapping");
        assert!(
            err.to_string().contains("stale"),
            "error must explain the stale consumer, got: {err}"
        );
        assert!(
            matches!(
                err.kind(),
                io::ErrorKind::Other | io::ErrorKind::PermissionDenied
            ),
            "unexpected error kind: {:?}",
            err.kind()
        );
        // Once the stale consumer is gone the channel can be created at any size.
        drop(consumer);
        let larger = Producer::create(640, 480, 30).expect("create larger after detach");
        assert_eq!(larger.header().width, 640);
    }
    #[cfg(unix)]
    {
        let larger = Producer::create(640, 480, 30).expect("growable shm object");
        assert_eq!(larger.header().width, 640);
        drop(larger);
        drop(consumer);
    }
}

// ---------------------------------------------------------------------------
// Threaded producer/consumer
// ---------------------------------------------------------------------------

#[test]
fn threaded_producer_consumer_300_frames() {
    let _guard = lock_channel();
    const FRAMES: u64 = 300;

    let producer = Producer::create(160, 120, 60).expect("create");
    let mut consumer = Consumer::open().expect("open");
    let frame_bytes = producer.frame_bytes();
    assert_eq!(consumer.frame_bytes(), frame_bytes);

    let producer_thread = thread::spawn(move || {
        let mut bgra = vec![0u8; frame_bytes];
        for seq in 1u64..=FRAMES {
            // Each frame is self-describing: sequence number in the first eight
            // bytes, constant byte everywhere else.
            bgra.fill((seq & 0xFF) as u8);
            bgra[..8].copy_from_slice(&seq.to_le_bytes());
            producer.publish(&bgra).expect("publish must not fail");
            // Let the consumer observe most frames; the ring is latest-only so
            // exact catch-up is not part of the contract.
            thread::sleep(Duration::from_micros(150));
        }
        producer
    });

    let mut dst = vec![0u8; frame_bytes];
    let mut seen = 0u64;
    let mut last_seq = 0u64;
    let mut last_ts = 0u64;
    let deadline = Instant::now() + Duration::from_secs(20);

    while last_seq < FRAMES && Instant::now() < deadline {
        if consumer.wait(100) {
            if let Some(info) = consumer.read_latest(&mut dst) {
                assert!(info.seq > last_seq, "seq must be strictly monotonic");
                assert_eq!(info.width, 160);
                assert_eq!(info.height, 120);
                assert_eq!(info.stride, 160 * 4);
                assert_eq!(info.frame_bytes(), frame_bytes);
                assert_eq!(&dst[..8], &info.seq.to_le_bytes());
                assert_eq!(dst[8], (info.seq & 0xFF) as u8);
                assert_eq!(dst[frame_bytes - 1], (info.seq & 0xFF) as u8);
                assert!(info.ts_ms >= last_ts, "timestamps must be monotonic");
                last_ts = info.ts_ms;
                last_seq = info.seq;
                seen += 1;
            }
        }
    }

    let producer = producer_thread.join().expect("producer thread panicked");
    assert_eq!(
        last_seq, FRAMES,
        "consumer must eventually see the last published frame (observed {seen})"
    );
    assert!(seen >= 50, "consumer observed only {seen} distinct frames");
    drop(producer);
    drop(consumer);
}
