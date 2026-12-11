//! DroidCam protocol client: video stream, camera controls, battery.
//!
//! The phone app exposes a tiny binary protocol over TCP 4747. This crate
//! implements the parts a desktop webcam client needs, with no async runtime
//! and no HTTP stack: a reader thread, a latest-frame slot, and a control queue.

pub mod battery;
pub mod client;
pub mod protocol;
pub mod slot;
pub mod usb;

pub use battery::BatteryPoller;
pub use client::{Event, Frame, StreamConfig, StreamStats, Transport, VideoClient};
pub use protocol::{Ctl, Handshake, DEFAULT_PORT, WHITE_BALANCE_VALUES};
pub use slot::Latest;

/// Resolution presets offered in the UI. The phone may cap these (many devices
/// stop at 720p), the handshake always tells us what we actually got.
pub const RESOLUTIONS: &[(u32, u32, &str)] = &[
    (640, 360, "640 x 360"),
    (640, 480, "640 x 480 (4:3)"),
    (960, 540, "960 x 540"),
    (1280, 720, "1280 x 720 (HD)"),
    (1920, 1080, "1920 x 1080 (FHD)"),
];
