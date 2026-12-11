//! Streaming thread: pulls frames from the [`FrameSource`], copies them into
//! downstream `IMemSample`s and pushes them through `IMemInputPin::Receive`.
//!
//! Timing model: frames are produced at [`crate::guids::FPS`] and timestamped
//! with `frame_index * AVG_TIME_PER_FRAME` in 100 ns stream-time units, which
//! is what a DirectShow live source is expected to do. ffmpeg's dshow input
//! adds the graph start time itself.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::Win32::Media::DirectShow::{IMediaSample, State_Running};

use crate::com_util::lock;
use crate::guids::AVG_TIME_PER_FRAME;
use crate::media_type::VideoFormat;
use crate::source::FrameSource;
use crate::state::Core;

const FRAME_DURATION: Duration = Duration::from_nanos(33_333_333);

pub(crate) fn stream_thread(core: Arc<Core>) {
    let (mem_input, allocator, buffer_size, format) = {
        let conn = lock(&core.conn);
        (
            conn.mem_input.clone(),
            conn.allocator.clone(),
            conn.buffer_size,
            conn.media_type.unwrap_or(conn.selected),
        )
    };
    let (Some(mem_input), Some(allocator)) = (mem_input, allocator) else {
        trace!("stream: no connection, thread exiting");
        return;
    };
    trace!(
        "stream: thread started format={}x{} buf={} frame_bytes={}",
        format.width,
        format.height,
        buffer_size,
        format.frame_bytes()
    );

    let frame_len = format.frame_bytes();
    let target = VideoFormat::new(format.width, format.height);
    let mut canvas = vec![0u8; frame_len];
    let mut source = FrameSource::new(target);
    let mut seq: i64 = 0;
    let mut next_deadline = Instant::now();

    while !core.stop.load(Ordering::Relaxed) {
        if core.current_state() != State_Running {
            next_deadline = Instant::now();
            std::thread::sleep(Duration::from_millis(4));
            continue;
        }

        source.update(&mut canvas, seq as u64);

        // Acquire a sample from the downstream allocator. This blocks only
        // while the downstream side holds every buffer; Stop() decommits the
        // allocator to break out of it.
        let mut sample: Option<IMediaSample> = None;
        // SAFETY: live allocator; out-parameter storage is valid.
        if unsafe { allocator.get().GetBuffer(&mut sample, None, None, 0) }.is_err() {
            if core.stop.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        let Some(sample) = sample else {
            if core.stop.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
            continue;
        };

        // SAFETY: live sample object from the allocator.
        let pointer = unsafe { sample.GetPointer() };
        let size = unsafe { sample.GetSize() };
        let Ok(dst) = pointer else {
            continue;
        };
        if dst.is_null() || size <= 0 || (size as usize) < frame_len {
            continue;
        }
        if buffer_size < frame_len {
            // The downstream allocator gave us buffers too small for one RGB32
            // frame; cannot deliver anything meaningful.
            break;
        }

        // Copy top-down canvas into the bottom-up DIB-shaped sample buffer.
        // SAFETY: `dst` points at `size` writable bytes and `size >= frame_len`.
        unsafe {
            copy_flipped(&canvas, format, dst, frame_len);
        }

        // SAFETY: live sample, writable through its COM interface.
        unsafe {
            let _ = sample.SetActualDataLength(frame_len as i32);
            let _ = sample.SetSyncPoint(true);
            let start = seq * AVG_TIME_PER_FRAME;
            let end = start + AVG_TIME_PER_FRAME;
            let _ = sample.SetTime(Some(&start), Some(&end));
        }

        // SAFETY: live downstream pin; `sample` is a valid IMediaSample. The
        // call must not be made under one of our locks (Receive may call back
        // into us for allocator queries in other filters).
        let received = unsafe { mem_input.get().Receive(&sample) };
        if seq < 3 || seq % 30 == 0 {
            trace!(
                "stream: frame {} sent rc={:?} ptr_ok={} size={}",
                seq,
                received.is_ok(),
                !dst.is_null(),
                size
            );
        }
        if received.is_err() {
            // VFW_E_SAMPLE_REJECTED / downstream stop: drop this frame and
            // keep trying until Stop.
            if core.stop.load(Ordering::Relaxed) {
                break;
            }
        }
        seq += 1;

        // Pace at the nominal frame rate. Sleep in short slices so Stop and
        // Pause are honoured quickly.
        let now = Instant::now();
        if next_deadline < now {
            next_deadline = now;
        }
        next_deadline += FRAME_DURATION;
        loop {
            if core.stop.load(Ordering::Relaxed) {
                break;
            }
            if core.current_state() != State_Running {
                next_deadline = Instant::now();
                break;
            }
            let now = Instant::now();
            if now >= next_deadline {
                break;
            }
            let remaining = next_deadline - now;
            std::thread::sleep(remaining.min(Duration::from_millis(4)));
        }
    }
}

/// Copies a top-down BGRA canvas into a bottom-up RGB32 buffer (positive
/// `biHeight` DIB convention, used by our `VIDEOINFOHEADER`).
///
/// # Safety
///
/// `dst` must be valid for writes of `frame_len` bytes.
unsafe fn copy_flipped(canvas: &[u8], format: VideoFormat, dst: *mut u8, frame_len: usize) {
    let stride = format.stride() as usize;
    let height = format.height as usize;
    debug_assert!(canvas.len() >= frame_len);
    // SAFETY: caller guarantees `dst` is valid for `frame_len` bytes.
    unsafe {
        for y in 0..height {
            let src_row = &canvas[y * stride..(y + 1) * stride];
            let dst_row = dst.add((height - 1 - y) * stride);
            std::ptr::copy_nonoverlapping(src_row.as_ptr(), dst_row, stride);
        }
    }
}
