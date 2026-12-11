//! Wire protocol for DroidCam's "v3" MJPEG stream.
//!
//! Reverse engineered from the official Linux client
//! (<https://github.com/dev47apps/droidcam>, `src/common.h` and `src/av.c`).
//! The classic Windows client speaks the same protocol; the phone app listens
//! on TCP 4747 (USB mode uses the same port through `adb forward`).
//!
//! Session outline (all little-endian unless noted):
//!
//! ```text
//! client -> phone   "CMD /v3/video/jpg/<w>x<h>"          (no terminator)
//! phone  -> client  <9 byte handshake>                    w:be16 h:be16 + 5 bytes
//! phone  -> client  <4 byte length><length bytes JPEG>    repeated
//! client -> phone   "CMD /v1/ctl?<code>" / "CMD /v1/ctl?<code>=<value>"
//! ```
//!
//! Audio (`CMD /v2/audio`, Speex wideband) and battery (`GET /battery`) live on
//! the same port over their own connections.

use std::fmt;

/// DroidCam's default TCP port. Audio/UDP streaming uses `port + 1`.
pub const DEFAULT_PORT: u16 = 4747;

/// Size of the stream handshake the phone sends after the video request.
pub const HANDSHAKE_LEN: usize = 9;

/// A hard cap so a corrupt length prefix can never make us allocate wildly.
/// The official client caps a frame at the YUV420 size (`w*h*3/2`); MJPEG can
/// legitimately exceed that on noisy content, so allow up to 3 bytes/pixel.
pub fn max_frame_bytes(width: u32, height: u32) -> usize {
    let px = (width as usize)
        .saturating_mul(height as usize)
        .max(320 * 240);
    px.saturating_mul(3).max(1 << 20).min(96 << 20)
}

/// Build the video stream request. `width`/`height` are what we *ask* for; the
/// phone may cap them, so always trust the handshake instead.
pub fn video_request(width: u32, height: u32) -> String {
    format!("CMD /v3/video/jpg/{width}x{height}")
}

pub fn audio_request() -> &'static str {
    "CMD /v2/audio"
}

pub fn stop_request() -> &'static str {
    "CMD /v1/stop"
}

pub fn ping_request() -> &'static str {
    "CMD /ping"
}

pub fn battery_request() -> &'static str {
    "GET /battery HTTP/1.0\r\n\r\n"
}

/// Build a control request. `value` is only meaningful for `WhiteBalance`.
pub fn ctl_request(code: Ctl, value: Option<&str>) -> String {
    match value {
        Some(v) => format!("CMD /v1/ctl?{}={v}", code as u8),
        None => format!("CMD /v1/ctl?{}", code as u8),
    }
}

/// Camera control codes understood by the phone app (`enum control_codes`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Ctl {
    ExposureLockOff = 1,
    ExposureLockOn = 2,
    WhiteBalance = 3,
    ExposureValue = 4,
    ZoomIn = 6,
    ZoomOut = 7,
    AutoFocus = 8,
    Led = 9,
    HorizontalFlip = 10,
    VerticalFlip = 11,
}

impl Ctl {
    pub fn name(self) -> &'static str {
        match self {
            Ctl::ExposureLockOff => "exposure-lock-off",
            Ctl::ExposureLockOn => "exposure-lock-on",
            Ctl::WhiteBalance => "white-balance",
            Ctl::ExposureValue => "exposure-value",
            Ctl::ZoomIn => "zoom-in",
            Ctl::ZoomOut => "zoom-out",
            Ctl::AutoFocus => "auto-focus",
            Ctl::Led => "led",
            Ctl::HorizontalFlip => "hflip",
            Ctl::VerticalFlip => "vflip",
        }
    }
}

/// White balance values accepted by the phone (`wb_values` in the C client).
pub const WHITE_BALANCE_VALUES: &[(&str, &str)] = &[
    ("Auto", "auto"),
    ("Incandescent", "incandescent"),
    ("Warm fluorescent", "warm-fluorescent"),
    ("Twilight", "twilight"),
    ("Fluorescent", "fluorescent"),
    ("Daylight", "daylight"),
    ("Cloudy daylight", "cloudy-daylight"),
    ("Shade", "shade"),
];

/// The 9 bytes the phone sends once the stream is opened.
///
/// The first four bytes are `width`/`height` as big-endian 16-bit integers.
/// The remaining five are not documented anywhere; the official client ignores
/// them. They are kept so we can log what a real device reports.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Handshake {
    pub width: u32,
    pub height: u32,
    pub raw: [u8; HANDSHAKE_LEN],
}

impl Handshake {
    pub fn parse(raw: [u8; HANDSHAKE_LEN]) -> Self {
        let width = u16::from_be_bytes([raw[0], raw[1]]) as u32;
        let height = u16::from_be_bytes([raw[2], raw[3]]) as u32;
        Self { width, height, raw }
    }

    /// The five bytes the C client never looks at.
    pub fn tail(&self) -> [u8; 5] {
        [
            self.raw[4],
            self.raw[5],
            self.raw[6],
            self.raw[7],
            self.raw[8],
        ]
    }

    pub fn is_plausible(&self) -> bool {
        (16..=8192).contains(&self.width) && (16..=8192).contains(&self.height)
    }
}

impl fmt::Debug for Handshake {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Handshake {{ {}x{}, tail: {:02x?} }}",
            self.width,
            self.height,
            self.tail()
        )
    }
}

/// Pull the numeric battery percentage out of the HTTP response body.
pub fn parse_battery(body: &[u8]) -> Option<u8> {
    // Response is a plain HTTP/1.0 reply: headers, blank line, then "87" etc.
    let start = body
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| p + 4)
        .unwrap_or(0);
    let mut n: u32 = 0;
    let mut digits = 0usize;
    let mut started = false;
    for &b in &body[start..] {
        if b.is_ascii_digit() {
            started = true;
            n = n * 10 + (b - b'0') as u32;
            digits += 1;
            if digits == 3 {
                break;
            }
        } else if started {
            break;
        }
    }
    if !started {
        return None;
    }
    Some(n.min(100) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_request_matches_client() {
        assert_eq!(video_request(1280, 720), "CMD /v3/video/jpg/1280x720");
        assert_eq!(video_request(640, 480), "CMD /v3/video/jpg/640x480");
    }

    #[test]
    fn ctl_requests() {
        assert_eq!(ctl_request(Ctl::ZoomIn, None), "CMD /v1/ctl?6");
        assert_eq!(
            ctl_request(Ctl::WhiteBalance, Some("daylight")),
            "CMD /v1/ctl?3=daylight"
        );
    }

    #[test]
    fn handshake_is_big_endian() {
        let raw = [0x05, 0x00, 0x02, 0xd0, 0, 0, 0, 0, 0];
        let hs = Handshake::parse(raw);
        assert_eq!(hs.width, 1280);
        assert_eq!(hs.height, 720);
        assert!(hs.is_plausible());
    }

    #[test]
    fn battery_parsing() {
        assert_eq!(
            parse_battery(b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\n87"),
            Some(87)
        );
        assert_eq!(parse_battery(b"HTTP/1.0 200 OK\r\n\r\n100"), Some(100));
        assert_eq!(parse_battery(b"nonsense"), None);
    }

    #[test]
    fn frame_cap_is_sane() {
        let cap = max_frame_bytes(1280, 720);
        assert!(cap >= 1280 * 720 * 3);
        assert!(cap <= 96 << 20);
    }
}
