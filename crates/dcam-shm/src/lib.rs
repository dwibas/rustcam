//! Cross-process shared-memory frame channel for RustCam (Windows + Unix).
//!
//! `dcam-shm` implements the frozen contract in `ARCHITECTURE.md` §3: a
//! triple-buffered BGRA8 (= DirectShow `RGB32`) frame ring stored in a named
//! file mapping, plus a named auto-reset "frame ready" event. It lets the
//! `rustcam` app (the producer) hand decoded frames to the DirectShow virtual
//! camera DLL running in another process (the consumer) with no sockets and no
//! kernel copy: the consumer copies straight out of the shared mapping.
//!
//! # Layout
//!
//! The mapping starts with one 4096-byte [`Header`] ([`HEADER_SIZE`]), followed
//! by [`SLOT_COUNT`] equally sized slots. Every slot starts with a 16-byte
//! [`SlotHeader`] and stores `stride * height` BGRA8 pixels at `+16`, rows
//! top-down, bytes in `B, G, R, X` order. Pixels are written by the producer
//! and read by the consumer from different threads *and processes*, so every
//! slot is protected by a seqlock: an odd slot sequence marks a write in
//! progress, an even one means "complete frame `seq << 1`". The consumer never
//! trusts the slot without also checking that its sequence did not change
//! during the copy, and retries a bounded number of times.
//!
//! # Example
//!
//! Producer side (`rustcam` app):
//!
//! ```no_run
//! # fn main() -> std::io::Result<()> {
//! let producer = dcam_shm::Producer::create(1280, 720, 30)?;
//! let bgra = vec![0u8; producer.frame_bytes()];
//!
//! // Hot path: no allocation, no locking.
//! producer.publish(&bgra)?;
//! # Ok(()) }
//! ```
//!
//! Consumer side (DirectShow filter DLL, typically a different process):
//!
//! ```no_run
//! # fn main() -> std::io::Result<()> {
//! let mut consumer = dcam_shm::Consumer::open()?;
//! let mut frame = vec![0u8; consumer.frame_bytes()];
//!
//! // Wait for the producer to publish, then copy the newest frame.
//! if consumer.wait(50) {
//!     if let Some(info) = consumer.read_latest(&mut frame) {
//!         println!("{}x{} seq={} ts={}ms", info.width, info.height, info.seq, info.ts_ms);
//!     }
//! }
//! # Ok(()) }
//! ```
//!
//! # Concurrency contract
//!
//! * Exactly one [`Producer`] owns a channel (it creates the mapping and the
//!   event) and publishes from one thread at a time. [`Producer::publish`] takes
//!   `&self` and is internally seqlock-safe, but two concurrent publishers
//!   would hand out duplicate frame numbers, so do not do that.
//! * Any number of [`Consumer`]s may attach, in any process. Because the event
//!   is a **named auto-reset event** (frozen by the contract), a wake-up is
//!   delivered to only one waiter; consumers that must not miss frames should
//!   poll [`Consumer::read_latest`] as well as waiting. [`Header::readers`]
//!   counts currently attached consumers for diagnostics (it is advisory: a
//!   consumer that dies without dropping its handle leaks one count).
//! * A consumer tolerates the producer exiting and restarting: it keeps its
//!   mapping/event handles alive (so the kernel objects survive) and resumes
//!   reading. The restarted producer carries the frame counter forward when the
//!   old header is still readable, and a consumer that sees a regressed counter
//!   (e.g. the producer crashed while initialising) accepts the new generation
//!   instead of waiting for it to catch up. If the restarted producer uses a
//!   *larger* geometry, the stale consumer's smaller mapping object cannot be
//!   re-created; the new producer then reports an error and the stale consumer
//!   has to close first (same-size or smaller restarts always work).
//!
//! # Platform
//!
//! Windows uses a named file mapping + auto-reset event; Unix (Linux/macOS)
//! uses `shm_open`/`mmap` + a named semaphore with identical layout/semantics.

#![deny(missing_docs)]
#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(any(windows, unix))]
mod consumer;
#[cfg(windows)]
mod ffi;
#[cfg(unix)]
mod ffi_unix;
#[cfg(unix)]
#[allow(missing_docs)]
mod ffi_mod {
    pub(crate) use super::ffi_unix::*;
}
#[cfg(unix)]
use ffi_mod as ffi;
#[cfg(any(windows, unix))]
mod header;
#[cfg(any(windows, unix))]
mod layout;
#[cfg(any(windows, unix))]
mod producer;
#[cfg(any(windows, unix))]
#[cfg(test)]
mod tests;

#[cfg(any(windows, unix))]
pub use consumer::{Consumer, FrameInfo};
#[cfg(any(windows, unix))]
pub use header::{
    Header, SlotHeader, BYTES_PER_PIXEL, EVENT_NAME, FORMAT_BGRA8, HEADER_SIZE, MAGIC, MAP_NAME,
    MAX_DIMENSION, SLOT_COUNT, VERSION,
};
#[cfg(any(windows, unix))]
pub use producer::Producer;
