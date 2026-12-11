//! Core of the fake DroidCam phone server.
//!
//! The real Android app exposes a tiny binary protocol on TCP 4747 (see
//! `ARCHITECTURE.md` section 1); this crate implements the phone side of it so
//! the whole RustCam stack can be tested without a phone attached:
//!
//! ```text
//! client -> phone   "CMD /v3/video/jpg/<w>x<h>"           (no terminator)
//! phone  -> client  <9 byte handshake>                     w:be16 h:be16 + 5 bytes
//! phone  -> client  <u32le len><len bytes JPEG>            repeated
//! client -> phone   "CMD /v1/ctl?<code>[=<value>]"         interleaved with frames
//! client -> phone   "GET /battery HTTP/1.0\r\n\r\n"         own connection, body = digits
//! ```
//!
//! Requests are parsed from a raw byte stream that has no delimiters, matching
//! the way `dcam-proto` writes them: **one request per `write`**. A request is
//! only considered complete once its expected syntax is present; truncated
//! input is never executed. Malformed input is logged and the connection is
//! closed — the server never panics on client input.
//!
//! The server pushes pre-encoded JPEG frames at a fixed cadence. Frames are
//! generated once per `(size, zoom)` bank and then cycled, which keeps the CPU
//! free to act as a network peer (a real phone encodes continuously).
//!
//! # Resolution cap
//!
//! The requested resolution is clamped to [`Config::max_width`] /
//! [`Config::max_height`] exactly like a phone that cannot deliver more than it
//! was configured for. The handshake always reports the size actually served.
//!
//! # Example
//!
//! ```
//! use std::net::TcpListener;
//! use std::sync::atomic::AtomicBool;
//! use std::sync::Arc;
//!
//! let listener = TcpListener::bind("127.0.0.1:0").unwrap();
//! let addr = listener.local_addr().unwrap();
//! let cfg = Arc::new(mock_phone::Config::default());
//! let stats = Arc::new(mock_phone::Stats::new());
//! let stop = Arc::new(AtomicBool::new(false));
//! let stop2 = stop.clone();
//! let server = std::thread::spawn(move || mock_phone::serve(listener, cfg, stats, stop2));
//!
//! // ... connect a client to `addr` here ...
//!
//! stop.store(true, std::sync::atomic::Ordering::Relaxed);
//! server.join().unwrap().unwrap();
//! ```

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use image::{ImageEncoder, RgbImage};

pub mod pattern;
pub use pattern::{Pattern, Renderer, PATTERN_NAMES};

/// DroidCam's default TCP port.
pub const DEFAULT_PORT: u16 = 4747;
pub const DEFAULT_WIDTH: u32 = 1280;
pub const DEFAULT_HEIGHT: u32 = 720;
pub const DEFAULT_FPS: u32 = 30;
pub const DEFAULT_QUALITY: u8 = 75;
pub const DEFAULT_BATTERY: u8 = 87;
pub const DEFAULT_CACHE_FRAMES: usize = 60;

/// Handshake size: width/height big-endian u16 plus five bytes the official
/// client ignores.
pub const HANDSHAKE_LEN: usize = 9;

/// Accepted dimension range. The handshake stores sizes as u16, and the client
/// rejects implausible handshakes outside 16..=8192.
pub const MIN_DIM: u32 = 16;
pub const MAX_DIM: u32 = 8192;

/// Upper bound on an unparsed request buffer; protects against a junk peer.
const MAX_REQUEST_BYTES: usize = 64 * 1024;

// ---------------------------------------------------------------------------
// Fault injection (streaming robustness testing)
// ---------------------------------------------------------------------------

/// Faults injected into **one** video connection. This is how `mock-phone`
/// imitates a phone on bad Wi-Fi: slow stream startup, a send stall, a hard
/// connection drop, or corrupt JPEG payloads.
///
/// The same struct is used by the individual command-line flags (applied to
/// every connection) and by `--fault-plan` entries (one spec per video
/// connection, in order, last entry sticky).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FaultSpec {
    /// Delay before the 9-byte handshake is sent (the client's handshake-timeout
    /// path: it has to wait longer than its stream read timeout).
    pub slow_start_ms: u64,
    /// Stop sending for `stall_ms` once this many frames were sent (the
    /// connection stays open, then resumes).
    pub stall_after: Option<u64>,
    /// Length of the stall in milliseconds; only used with `stall_after`.
    pub stall_ms: u64,
    /// Close the connection with a TCP RST (SO_LINGER 0) once this many frames
    /// were sent. `Some(0)` drops immediately after the handshake.
    pub drop_after: Option<u64>,
    /// Inject corrupt/truncated JPEG payloads: one garbage frame every
    /// [`GARBAGE_EVERY`] frames, up to this many times.
    pub garbage_frames: u64,
}

/// Garbage frames are injected on wire frames 6, 12, 18, ... (1-based, i.e.
/// every 6th frame) until the configured count is exhausted.
pub const GARBAGE_EVERY: u64 = 6;

impl FaultSpec {
    /// Parse one `--fault-plan` entry. Clauses are joined with `+`:
    /// `none`, `drop:N`, `stall:N:MS`, `slow:MS`, `garbage:N`
    /// (e.g. `stall:20:800+drop:80`).
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("empty fault spec".to_string());
        }
        let mut spec = FaultSpec::default();
        for clause in text.split('+').map(str::trim) {
            let (name, args) = match clause.split_once(':') {
                Some((name, args)) => (name.trim(), Some(args.trim())),
                None => (clause, None),
            };
            match name {
                "none" => {
                    if args.is_some() {
                        return Err(format!(
                            "fault clause {clause:?}: 'none' takes no arguments"
                        ));
                    }
                }
                "drop" => spec.drop_after = Some(parse_fault_number(clause, args)?),
                "slow" => spec.slow_start_ms = parse_fault_number(clause, args)?,
                "garbage" => spec.garbage_frames = parse_fault_number(clause, args)?,
                "stall" => {
                    let args = args.ok_or_else(|| format!("fault clause {clause:?} needs N:MS"))?;
                    let (frames, ms) = args
                        .split_once(':')
                        .ok_or_else(|| format!("fault clause {clause:?} needs N:MS"))?;
                    let frames: u64 = frames
                        .trim()
                        .parse()
                        .map_err(|_| format!("fault clause {clause:?}: bad frame count"))?;
                    let ms: u64 = ms
                        .trim()
                        .parse()
                        .map_err(|_| format!("fault clause {clause:?}: bad milliseconds"))?;
                    if ms == 0 {
                        return Err(format!("fault clause {clause:?}: stall ms must be > 0"));
                    }
                    spec.stall_after = Some(frames);
                    spec.stall_ms = ms;
                }
                other => {
                    return Err(format!(
                        "unknown fault clause {other:?} \
                         (expected none / drop:N / stall:N:MS / slow:MS / garbage:N)"
                    ));
                }
            }
        }
        Ok(spec)
    }

    pub fn is_noop(&self) -> bool {
        *self == FaultSpec::default()
    }

    /// Human-readable description for logs and startup output.
    pub fn describe(&self) -> String {
        if self.is_noop() {
            return "none".to_string();
        }
        let mut parts = Vec::new();
        if self.slow_start_ms > 0 {
            parts.push(format!("slow start {} ms", self.slow_start_ms));
        }
        if let Some(after) = self.stall_after {
            parts.push(format!("stall {after} frames for {} ms", self.stall_ms));
        }
        if let Some(after) = self.drop_after {
            parts.push(format!("RST after {after} frames"));
        }
        if self.garbage_frames > 0 {
            parts.push(format!("{} garbage frames", self.garbage_frames));
        }
        parts.join(", ")
    }
}

/// Parse a `--fault-plan` value: comma-separated [`FaultSpec`]s, one per video
/// connection (`none,drop:40,stall:20:800+drop:80,none`). The last entry is
/// reused after the list is exhausted; an empty string means "no plan".
pub fn parse_fault_plan(text: &str) -> Result<Vec<FaultSpec>, String> {
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    text.split(',')
        .map(|entry| FaultSpec::parse(entry))
        .collect()
}

fn parse_fault_number(clause: &str, args: Option<&str>) -> Result<u64, String> {
    let args = args.ok_or_else(|| format!("fault clause {clause:?} needs a number"))?;
    args.parse()
        .map_err(|_| format!("fault clause {clause:?}: bad number {args:?}"))
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Everything the fake phone needs to know.
#[derive(Debug, Clone)]
pub struct Config {
    /// Bind address (default `127.0.0.1`; use `0.0.0.0` for LAN testing).
    pub bind: String,
    /// TCP port; `0` lets the OS pick a free port (tests).
    pub port: u16,
    /// Maximum stream width served (requests are clamped to this).
    pub max_width: u32,
    /// Maximum stream height served (requests are clamped to this).
    pub max_height: u32,
    /// Frame rate pushed to every client.
    pub fps: u32,
    /// JPEG quality of the synthetic frames, 1..=100.
    pub quality: u8,
    /// Frames to send per connection; `0` = unlimited.
    pub max_frames: u64,
    /// Test pattern rendered into the frames.
    pub pattern: Pattern,
    /// Battery percentage reported by `GET /battery`.
    pub battery: u8,
    /// Length of the pre-encoded animation loop.
    pub cache_frames: usize,
    /// Faults applied to every video connection (used when `fault_plan` is
    /// empty).
    pub fault: FaultSpec,
    /// Per-video-connection fault plan; when non-empty it replaces `fault` and
    /// advances one entry per video connection (battery connections do not
    /// consume entries). The last entry is reused once exhausted.
    pub fault_plan: Vec<FaultSpec>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1".to_string(),
            port: DEFAULT_PORT,
            max_width: DEFAULT_WIDTH,
            max_height: DEFAULT_HEIGHT,
            fps: DEFAULT_FPS,
            quality: DEFAULT_QUALITY,
            max_frames: 0,
            pattern: Pattern::Bars,
            battery: DEFAULT_BATTERY,
            cache_frames: DEFAULT_CACHE_FRAMES,
            fault: FaultSpec::default(),
            fault_plan: Vec::new(),
        }
    }
}

impl Config {
    /// Validate values that come from the command line.
    pub fn validate(&self) -> Result<(), String> {
        if self.bind.trim().is_empty() {
            return Err("--bind must not be empty".to_string());
        }
        if !(MIN_DIM..=MAX_DIM).contains(&self.max_width) {
            return Err(format!("--width must be in {MIN_DIM}..={MAX_DIM}"));
        }
        if !(MIN_DIM..=MAX_DIM).contains(&self.max_height) {
            return Err(format!("--height must be in {MIN_DIM}..={MAX_DIM}"));
        }
        if !(1..=240).contains(&self.fps) {
            return Err("--fps must be in 1..=240".to_string());
        }
        if !(1..=100).contains(&self.quality) {
            return Err("--quality must be in 1..=100".to_string());
        }
        if self.battery > 100 {
            return Err("--battery must be in 0..=100".to_string());
        }
        if !(1..=600).contains(&self.cache_frames) {
            return Err("--cache-frames must be in 1..=600".to_string());
        }
        validate_fault(&self.fault, "--stall-after/--stall-ms")?;
        for (index, spec) in self.fault_plan.iter().enumerate() {
            validate_fault(spec, &format!("--fault-plan entry #{}", index + 1))?;
        }
        Ok(())
    }

    /// Resolution actually served for a client request: the request clamped to
    /// the configured "phone cap".
    pub fn served_size(&self, req_width: u32, req_height: u32) -> (u32, u32) {
        let w = req_width.clamp(MIN_DIM, MAX_DIM).min(self.max_width);
        let h = req_height.clamp(MIN_DIM, MAX_DIM).min(self.max_height);
        (w.max(MIN_DIM), h.max(MIN_DIM))
    }
}

fn validate_fault(spec: &FaultSpec, what: &str) -> Result<(), String> {
    if spec.stall_after.is_some() && spec.stall_ms == 0 {
        return Err(format!("{what}: a stall needs --stall-ms > 0"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Wire helpers (unit-tested, also used by the integration tests)
// ---------------------------------------------------------------------------

/// Build the 9-byte handshake: `w:be16`, `h:be16`, five zero bytes.
pub fn handshake_bytes(width: u32, height: u32) -> [u8; HANDSHAKE_LEN] {
    let mut out = [0u8; HANDSHAKE_LEN];
    out[0..2].copy_from_slice(&(width.min(u16::MAX as u32) as u16).to_be_bytes());
    out[2..4].copy_from_slice(&(height.min(u16::MAX as u32) as u16).to_be_bytes());
    out
}

/// Build the little-endian `u32` length prefix for one JPEG frame.
pub fn frame_header(len: usize) -> Option<[u8; 4]> {
    if len == 0 || len > u32::MAX as usize {
        return None;
    }
    Some((len as u32).to_le_bytes())
}

/// Build one complete `<u32le len><jpeg>` stream message.
pub fn frame_message(jpeg: &[u8]) -> Option<Vec<u8>> {
    let header = frame_header(jpeg.len())?;
    let mut out = Vec::with_capacity(4 + jpeg.len());
    out.extend_from_slice(&header);
    out.extend_from_slice(jpeg);
    Some(out)
}

/// Minimal HTTP/1.0 response for `GET /battery` (body = percentage digits).
pub fn battery_response(percent: u8) -> Vec<u8> {
    let body = percent.min(100).to_string();
    format!(
        "HTTP/1.0 200 OK\r\n\
         Content-Type: text/plain\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n{}",
        body.len(),
        body
    )
    .into_bytes()
}

/// Human-readable name for a DroidCam control code (for the server log).
pub fn ctl_code_name(code: u8) -> &'static str {
    match code {
        1 => "exposure-lock-off",
        2 => "exposure-lock-on",
        3 => "white-balance",
        4 => "exposure-value",
        6 => "zoom-in",
        7 => "zoom-out",
        8 => "auto-focus",
        9 => "led",
        10 => "hflip",
        11 => "vflip",
        _ => "unknown",
    }
}

// ---------------------------------------------------------------------------
// Request parsing
// ---------------------------------------------------------------------------

/// One request from a DroidCam client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// Open the MJPEG stream at the requested resolution.
    Video { width: u32, height: u32 },
    /// `GET /battery` HTTP request (own connection).
    Battery,
    /// `CMD /v1/ctl?<code>[=<value>]`.
    Ctl { code: u8, value: Option<String> },
    /// `CMD /v1/stop`.
    Stop,
    /// `CMD /ping`.
    Ping,
    /// `CMD /v2/audio` (not implemented in v1).
    Audio,
    /// Anything else; the whole buffer is consumed because the protocol has no
    /// delimiter we could resynchronise on.
    Unknown(String),
}

/// A parsed request plus how many bytes of the input buffer it consumed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRequest {
    pub request: Request,
    pub consumed: usize,
}

const VIDEO_PREFIX: &[u8] = b"CMD /v3/video/jpg/";
const CTL_PREFIX: &[u8] = b"CMD /v1/ctl?";
const STOP_REQUEST: &[u8] = b"CMD /v1/stop";
const PING_REQUEST: &[u8] = b"CMD /ping";
const AUDIO_REQUEST: &[u8] = b"CMD /v2/audio";
const BATTERY_PREFIX: &[u8] = b"GET /battery";

const KNOWN_PREFIXES: [&[u8]; 6] = [
    VIDEO_PREFIX,
    CTL_PREFIX,
    STOP_REQUEST,
    PING_REQUEST,
    AUDIO_REQUEST,
    BATTERY_PREFIX,
];

/// Try to parse one request from the front of `buf`.
///
/// Returns `None` when the bytes are a valid but incomplete prefix (keep
/// reading), and `Some` once a full request can be recognised. Unknown data is
/// consumed in one go: this protocol has no framing we could resynchronise on.
pub fn parse_request(buf: &[u8]) -> Option<ParsedRequest> {
    if buf.is_empty() {
        return None;
    }

    if buf.starts_with(BATTERY_PREFIX) {
        return find_subslice(buf, b"\r\n\r\n").map(|end| ParsedRequest {
            request: Request::Battery,
            consumed: end + 4,
        });
    }

    if buf.starts_with(VIDEO_PREFIX) {
        return parse_video(buf);
    }

    if buf.starts_with(CTL_PREFIX) {
        return parse_ctl(buf);
    }

    for (needle, request) in [
        (STOP_REQUEST, Request::Stop),
        (PING_REQUEST, Request::Ping),
        (AUDIO_REQUEST, Request::Audio),
    ] {
        if buf.starts_with(needle) {
            return Some(ParsedRequest {
                request,
                consumed: needle.len(),
            });
        }
    }

    if KNOWN_PREFIXES.iter().any(|known| known.starts_with(buf)) {
        // e.g. "CMD /v1/sto": wait for the rest of a known request.
        return None;
    }

    Some(ParsedRequest {
        request: Request::Unknown(String::from_utf8_lossy(buf).into_owned()),
        consumed: buf.len(),
    })
}

fn parse_video(buf: &[u8]) -> Option<ParsedRequest> {
    let rest = &buf[VIDEO_PREFIX.len()..];

    let mut w_end = 0usize;
    while w_end < rest.len() && rest[w_end].is_ascii_digit() {
        w_end += 1;
    }
    if w_end == 0 {
        // "CMD /v3/video/jpg/" alone: not enough information yet.
        return None;
    }
    if w_end >= rest.len() {
        return None; // waiting for the 'x'
    }
    if rest[w_end] != b'x' {
        return Some(unknown_all(buf));
    }

    let mut h_end = w_end + 1;
    while h_end < rest.len() && rest[h_end].is_ascii_digit() {
        h_end += 1;
    }
    if h_end == w_end + 1 {
        return None; // waiting for height digits
    }
    // The request has no terminator, so when the buffer ends right after the
    // height digits we take it as complete. dcam-proto writes the whole request
    // in one go, which is the case this server is built for.

    let width = parse_u32(&rest[..w_end])?;
    let height = parse_u32(&rest[w_end + 1..h_end])?;
    Some(ParsedRequest {
        request: Request::Video { width, height },
        consumed: VIDEO_PREFIX.len() + h_end,
    })
}

fn parse_ctl(buf: &[u8]) -> Option<ParsedRequest> {
    let rest = &buf[CTL_PREFIX.len()..];

    let mut code_end = 0usize;
    while code_end < rest.len() && rest[code_end].is_ascii_digit() {
        code_end += 1;
    }
    if code_end == 0 {
        return None; // waiting for the control code
    }
    let code = parse_u32(&rest[..code_end])?;
    if code > u8::MAX as u32 {
        return Some(unknown_all(buf));
    }
    let code = code as u8;
    let mut consumed = CTL_PREFIX.len() + code_end;

    let value = if buf.len() > consumed && buf[consumed] == b'=' {
        consumed += 1;
        // The protocol has no terminator; the value runs to the end of what the
        // client wrote. One ctl request per write is the dcam-proto behaviour.
        let value = String::from_utf8_lossy(&buf[consumed..]).into_owned();
        consumed = buf.len();
        Some(value)
    } else {
        // No '=': a bare control command. Anything after the digits belongs to
        // the next request (e.g. a second ctl command in the same buffer).
        None
    };

    Some(ParsedRequest {
        request: Request::Ctl { code, value },
        consumed,
    })
}

fn parse_u32(digits: &[u8]) -> Option<u32> {
    std::str::from_utf8(digits).ok()?.parse().ok()
}

fn unknown_all(buf: &[u8]) -> ParsedRequest {
    ParsedRequest {
        request: Request::Unknown(String::from_utf8_lossy(buf).into_owned()),
        consumed: buf.len(),
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

// ---------------------------------------------------------------------------
// JPEG bank
// ---------------------------------------------------------------------------

/// Encode one RGB frame as a JPEG.
pub fn encode_jpeg(img: &RgbImage, quality: u8) -> Result<Vec<u8>, String> {
    let (w, h) = img.dimensions();
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, quality.clamp(1, 100))
        .write_image(img.as_raw(), w, h, image::ExtendedColorType::Rgb8)
        .map_err(|e| format!("jpeg encode failed: {e}"))?;
    Ok(jpeg)
}

/// A pre-encoded animation loop for one `(size, zoom)` combination.
#[derive(Debug)]
pub struct FrameBank {
    pub frames: Vec<Vec<u8>>,
}

impl FrameBank {
    /// Render and encode `count` frames of the given pattern.
    pub fn build(
        width: u32,
        height: u32,
        pattern: Pattern,
        quality: u8,
        zoom: u32,
        count: usize,
    ) -> Result<Self, String> {
        let count = count.max(1);
        let renderer = Renderer::new(width, height, pattern, count as u32);
        let started = Instant::now();
        let mut frames = Vec::with_capacity(count);
        for index in 0..count {
            let image = renderer.render(index as u32, zoom);
            frames.push(encode_jpeg(&image, quality)?);
        }
        let total: usize = frames.iter().map(Vec::len).sum();
        println!(
            "[bank] encoded {count} frames {width}x{height} q{quality} zoom {zoom}x in {} ms ({:.2} MiB)",
            started.elapsed().as_millis(),
            total as f64 / (1024.0 * 1024.0)
        );
        Ok(Self { frames })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct BankKey {
    width: u32,
    height: u32,
    pattern: Pattern,
    quality: u8,
    zoom: u32,
}

/// Shared cache of encoded banks (one per resolution/zoom), reused across
/// connections so reconnecting clients start streaming quickly.
#[derive(Debug, Default)]
pub struct BankCache {
    banks: Mutex<HashMap<BankKey, Arc<FrameBank>>>,
}

impl BankCache {
    pub fn new() -> Self {
        Self::default()
    }

    fn bank_for(
        &self,
        width: u32,
        height: u32,
        pattern: Pattern,
        quality: u8,
        zoom: u32,
        count: usize,
    ) -> Result<Arc<FrameBank>, String> {
        let key = BankKey {
            width,
            height,
            pattern,
            quality,
            zoom,
        };

        {
            let banks = self.banks.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(bank) = banks.get(&key) {
                return Ok(bank.clone());
            }
        }

        // Build outside the lock: encoding a 1080p loop takes a moment and other
        // connections must not block on it. A duplicate build by a racing
        // connection is harmless; the first value inserted wins.
        let bank = Arc::new(FrameBank::build(
            width, height, pattern, quality, zoom, count,
        )?);
        let mut banks = self.banks.lock().unwrap_or_else(|e| e.into_inner());
        Ok(banks.entry(key).or_insert(bank).clone())
    }
}

// ---------------------------------------------------------------------------
// Stats
// ---------------------------------------------------------------------------

/// Counters printed once per second by the binary.
#[derive(Debug)]
pub struct Stats {
    started: Instant,
    /// Total accepted TCP connections.
    pub connections: AtomicU64,
    /// Connections currently open.
    pub active: AtomicU64,
    /// Frames written to clients.
    pub frames: AtomicU64,
    /// Bytes written to clients (including the 4-byte length prefix).
    pub bytes: AtomicU64,
    /// `CMD /v1/ctl?` requests received.
    pub ctl_requests: AtomicU64,
    /// `GET /battery` requests served.
    pub battery_requests: AtomicU64,
}

impl Stats {
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            connections: AtomicU64::new(0),
            active: AtomicU64::new(0),
            frames: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            ctl_requests: AtomicU64::new(0),
            battery_requests: AtomicU64::new(0),
        }
    }

    pub fn uptime(&self) -> Duration {
        self.started.elapsed()
    }
}

impl Default for Stats {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Server
// ---------------------------------------------------------------------------

/// Accept connections until `stop` becomes true, then join the worker threads.
///
/// The listener is switched to non-blocking mode, so shutdown is detected
/// within ~15 ms. Passing a listener bound to port `0` lets the caller read the
/// assigned port from `local_addr()` before calling `serve`.
pub fn serve(
    listener: TcpListener,
    cfg: Arc<Config>,
    stats: Arc<Stats>,
    stop: Arc<AtomicBool>,
) -> io::Result<()> {
    listener.set_nonblocking(true)?;
    let cache = Arc::new(BankCache::new());
    // Advances once per *video* connection (battery probes do not consume a
    // `--fault-plan` entry), so a scripted fault sequence lines up with the
    // client's reconnect attempts even if the app polls the battery in between.
    let plan_cursor = Arc::new(AtomicU64::new(0));
    let mut workers: Vec<JoinHandle<()>> = Vec::new();

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match listener.accept() {
            Ok((stream, peer)) => {
                let id = stats.connections.fetch_add(1, Ordering::Relaxed) + 1;
                stats.active.fetch_add(1, Ordering::Relaxed);
                println!("[{id}] accepted {peer}");

                let conn_cfg = cfg.clone();
                let conn_stats = stats.clone();
                let conn_stop = stop.clone();
                let conn_cache = cache.clone();
                let conn_cursor = plan_cursor.clone();
                let spawned = thread::Builder::new()
                    .name(format!("mock-conn-{id}"))
                    .spawn(move || {
                        handle_client(
                            stream,
                            peer,
                            id,
                            &conn_cfg,
                            &conn_stats,
                            &conn_stop,
                            &conn_cache,
                            &conn_cursor,
                        );
                        conn_stats.active.fetch_sub(1, Ordering::Relaxed);
                    });
                match spawned {
                    Ok(handle) => workers.push(handle),
                    Err(e) => {
                        eprintln!("[mock-phone] failed to spawn connection thread: {e}");
                        stats.active.fetch_sub(1, Ordering::Relaxed);
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                // Non-blocking accept keeps Ctrl-C shutdown prompt; 5 ms is
                // short enough that connection/handshake latency stays low.
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => {
                eprintln!("[mock-phone] accept failed: {e}");
                thread::sleep(Duration::from_millis(100));
            }
        }
        workers.retain(|handle| !handle.is_finished());
    }

    for handle in workers {
        let _ = handle.join();
    }
    Ok(())
}

fn handle_client(
    mut stream: TcpStream,
    peer: SocketAddr,
    conn: u64,
    cfg: &Config,
    stats: &Stats,
    stop: &AtomicBool,
    cache: &Arc<BankCache>,
    plan_cursor: &Arc<AtomicU64>,
) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    let mut inbuf: Vec<u8> = Vec::new();
    let mut scratch = [0u8; 1024];
    let mut zoom = 1u32;

    // A client may send control commands before opening the stream; keep
    // reading until we get a video or battery request (or the peer goes away).
    loop {
        if stop.load(Ordering::Relaxed) {
            println!("[{conn}] server shutting down");
            return;
        }
        let request = match read_request(
            &mut stream,
            &mut inbuf,
            &mut scratch,
            Duration::from_secs(5),
        ) {
            Ok(Some(request)) => request,
            Ok(None) => {
                println!("[{conn}] no complete request from {peer}, closing");
                return;
            }
            Err(e) => {
                println!("[{conn}] read error from {peer}: {e}");
                return;
            }
        };

        match request {
            Request::Video { width, height } => {
                let fault = select_fault(cfg, plan_cursor, conn);
                if !fault.is_noop() {
                    println!("[{conn}] injecting faults: {}", fault.describe());
                }
                stream_video(
                    stream, peer, conn, cfg, stats, stop, cache, width, height, inbuf, zoom, fault,
                );
                return;
            }
            Request::Battery => {
                stats.battery_requests.fetch_add(1, Ordering::Relaxed);
                let response = battery_response(cfg.battery);
                let _ = stream.write_all(&response);
                println!("[{conn}] battery request -> {}%", cfg.battery);
                return;
            }
            Request::Ctl { code, value } => {
                stats.ctl_requests.fetch_add(1, Ordering::Relaxed);
                log_ctl(conn, code, value.as_deref());
                match code {
                    6 => zoom = (zoom * 2).min(8),
                    7 => zoom = (zoom / 2).max(1),
                    _ => {}
                }
            }
            Request::Stop => {
                println!("[{conn}] stop requested");
                return;
            }
            Request::Ping => println!("[{conn}] ping"),
            Request::Audio => {
                println!("[{conn}] audio request ignored (v1 has no audio)");
                return;
            }
            Request::Unknown(text) => {
                println!("[{conn}] unknown request {text:?} from {peer}");
                return;
            }
        }
    }
}

/// Read until a complete request can be parsed or `timeout` expires.
fn read_request(
    stream: &mut TcpStream,
    inbuf: &mut Vec<u8>,
    scratch: &mut [u8],
    timeout: Duration,
) -> io::Result<Option<Request>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(parsed) = parse_request(inbuf) {
            inbuf.drain(..parsed.consumed);
            return Ok(Some(parsed.request));
        }
        if inbuf.len() > MAX_REQUEST_BYTES {
            return Ok(None);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        stream.set_read_timeout(Some(remaining.min(Duration::from_millis(250))))?;
        match stream.read(scratch) {
            Ok(0) => return Ok(None),
            Ok(n) => inbuf.extend_from_slice(&scratch[..n]),
            Err(e) if is_timeout(&e) => {}
            Err(e) => return Err(e),
        }
    }
}

/// Pick the fault spec for this video connection: the per-connection plan entry
/// if one is configured, otherwise the global fault flags.
fn select_fault(cfg: &Config, plan_cursor: &Arc<AtomicU64>, conn: u64) -> FaultSpec {
    if cfg.fault_plan.is_empty() {
        return cfg.fault;
    }
    let index = plan_cursor.fetch_add(1, Ordering::Relaxed) as usize;
    let fallback = *cfg.fault_plan.last().expect("fault plan is non-empty");
    let spec = cfg.fault_plan.get(index).copied().unwrap_or(fallback);
    println!(
        "[{conn}] fault plan entry #{} of {}: {}",
        index + 1,
        cfg.fault_plan.len(),
        spec.describe()
    );
    spec
}

/// Push frames for one video connection until the peer disconnects, the frame
/// limit is reached, the server stops, or a control command ends the stream.
///
/// `fault` can delay the handshake, pause the stream, corrupt JPEG payloads or
/// abort the connection with a TCP RST to exercise client recovery paths.
#[allow(clippy::too_many_arguments)]
fn stream_video(
    mut stream: TcpStream,
    peer: SocketAddr,
    conn: u64,
    cfg: &Config,
    stats: &Stats,
    stop: &AtomicBool,
    cache: &Arc<BankCache>,
    req_width: u32,
    req_height: u32,
    mut inbuf: Vec<u8>,
    mut zoom: u32,
    fault: FaultSpec,
) {
    let (width, height) = cfg.served_size(req_width, req_height);
    if (width, height) != (req_width, req_height) {
        println!(
            "[{conn}] requested {req_width}x{req_height}, serving {width}x{height} (phone cap)"
        );
    }

    // Fault: delay the handshake, like a phone whose camera takes a while to
    // start. A client should dimension this for a slow phone, not its
    // steady-state frame timeout.
    if fault.slow_start_ms > 0 {
        println!(
            "[{conn}] injected slow start: handshake delayed {} ms",
            fault.slow_start_ms
        );
        if sleep_cancellable(stop, Duration::from_millis(fault.slow_start_ms)) {
            println!("[{conn}] server shutting down during slow start");
            return;
        }
    }

    if let Err(e) = stream.write_all(&handshake_bytes(width, height)) {
        println!("[{conn}] handshake write failed: {e}");
        return;
    }

    // Fault: drop immediately after the handshake (before any frame is sent).
    if fault.drop_after == Some(0) {
        drop_with_rst(stream, conn, 0);
        return;
    }

    let mut bank = match cache.bank_for(
        width,
        height,
        cfg.pattern,
        cfg.quality,
        zoom,
        cfg.cache_frames,
    ) {
        Ok(bank) => bank,
        Err(e) => {
            println!("[{conn}] could not build frame bank: {e}");
            return;
        }
    };

    println!(
        "[{conn}] video {width}x{height} @ {} fps, jpeg q{}, pattern={} (peer {peer})",
        cfg.fps,
        cfg.quality,
        cfg.pattern.name()
    );

    let garbage_payloads = if fault.garbage_frames > 0 {
        build_garbage_payloads(&bank)
    } else {
        Vec::new()
    };

    let frame_duration = Duration::from_secs_f64(1.0 / f64::from(cfg.fps.max(1)));
    let _ = stream.set_read_timeout(Some(Duration::from_millis(1)));
    let mut scratch = [0u8; 4096];
    let mut out: Vec<u8> = Vec::with_capacity(256 * 1024);
    let mut sent: u64 = 0;
    let mut next = Instant::now();
    // Fault counters.
    let mut garbage_sent: u64 = 0;
    let mut next_garbage_at: u64 = GARBAGE_EVERY;
    let mut stall_done = false;
    // A zoom change re-encodes the frame bank (~1 s for 720p); do that on a
    // helper thread and keep streaming the old bank in the meantime so camera
    // controls never freeze the stream.
    let mut pending_bank: Option<Receiver<Result<Arc<FrameBank>, String>>> = None;

    loop {
        if stop.load(Ordering::Relaxed) {
            println!("[{conn}] server shutting down after {sent} frames");
            return;
        }

        // Fault: hard drop (RST, not a graceful FIN).
        if let Some(after) = fault.drop_after {
            if sent >= after {
                drop_with_rst(stream, conn, sent);
                return;
            }
        }

        // Fault: pause the stream (Wi-Fi hiccup), then resume on the same
        // connection. Frames sent before the stall stay queued in the socket.
        if let Some(after) = fault.stall_after {
            if !stall_done && sent >= after {
                stall_done = true;
                println!(
                    "[{conn}] injected stall: no frames for {} ms after {sent} frames",
                    fault.stall_ms
                );
                if sleep_cancellable(stop, Duration::from_millis(fault.stall_ms)) {
                    println!("[{conn}] server shutting down during stall");
                    return;
                }
                println!("[{conn}] stall over, resuming stream");
                next = Instant::now();
            }
        }

        // Adopt a freshly rebuilt zoom bank once it is ready.
        if let Some(receiver) = &pending_bank {
            match receiver.try_recv() {
                Ok(Ok(new_bank)) => {
                    bank = new_bank;
                    println!("[{conn}] zoom {zoom}x bank ready, streaming it");
                    pending_bank = None;
                }
                Ok(Err(e)) => {
                    println!("[{conn}] zoom bank rebuild failed: {e}");
                    pending_bank = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => pending_bank = None,
            }
        }

        // 1. Handle anything the client sent since the last frame (controls).
        match stream.read(&mut scratch) {
            Ok(0) => {
                println!("[{conn}] client closed after {sent} frames");
                return;
            }
            Ok(n) => inbuf.extend_from_slice(&scratch[..n]),
            Err(e) if is_timeout(&e) => {}
            Err(e) => {
                println!("[{conn}] read error after {sent} frames: {e}");
                return;
            }
        }
        while let Some(parsed) = parse_request(&inbuf) {
            inbuf.drain(..parsed.consumed);
            match parsed.request {
                Request::Ctl { code, value } => {
                    stats.ctl_requests.fetch_add(1, Ordering::Relaxed);
                    log_ctl(conn, code, value.as_deref());
                    let new_zoom = match code {
                        6 => (zoom * 2).min(8),
                        7 => (zoom / 2).max(1),
                        _ => zoom,
                    };
                    if new_zoom != zoom {
                        zoom = new_zoom;
                        println!("[{conn}] zoom -> {zoom}x (re-encoding bank in background)");
                        let (sender, receiver) = mpsc::channel();
                        let bank_cache = cache.clone();
                        let builder = {
                            let pattern = cfg.pattern;
                            let quality = cfg.quality;
                            let count = cfg.cache_frames;
                            move || {
                                bank_cache.bank_for(width, height, pattern, quality, zoom, count)
                            }
                        };
                        match thread::Builder::new()
                            .name(format!("mock-zoom-{conn}"))
                            .spawn(move || {
                                let _ = sender.send(builder());
                            }) {
                            Ok(_) => pending_bank = Some(receiver),
                            Err(e) => println!("[{conn}] cannot spawn zoom rebuild: {e}"),
                        }
                    }
                }
                Request::Stop => {
                    println!("[{conn}] stop requested, closing after {sent} frames");
                    return;
                }
                Request::Battery => {
                    stats.battery_requests.fetch_add(1, Ordering::Relaxed);
                    let _ = stream.write_all(&battery_response(cfg.battery));
                    println!("[{conn}] battery request -> {}%", cfg.battery);
                }
                Request::Ping => println!("[{conn}] ping"),
                Request::Video { width, height } => {
                    println!("[{conn}] duplicate video request {width}x{height} ignored");
                }
                Request::Audio => println!("[{conn}] audio request ignored (v1 has no audio)"),
                Request::Unknown(text) => println!("[{conn}] unknown request {text:?}"),
            }
        }
        if inbuf.len() > MAX_REQUEST_BYTES {
            println!("[{conn}] request buffer overflow, closing");
            return;
        }

        // 2. Enforce the per-connection frame limit.
        if cfg.max_frames != 0 && sent >= cfg.max_frames {
            println!("[{conn}] sent {sent} frames (--frames limit), closing");
            return;
        }

        // 3. Pick the payload: a real banked JPEG or an injected garbage frame.
        //    Garbage frames still have a valid length prefix; only the payload
        //    is corrupt, so this exercises the decoder path.
        let garbage_due = fault.garbage_frames > 0
            && garbage_sent < fault.garbage_frames
            && sent >= next_garbage_at
            && !garbage_payloads.is_empty();
        let payload: &[u8] = if garbage_due {
            garbage_sent += 1;
            next_garbage_at = sent + GARBAGE_EVERY;
            &garbage_payloads[(garbage_sent as usize - 1) % garbage_payloads.len()]
        } else {
            &bank.frames[(sent % bank.frames.len() as u64) as usize]
        };

        out.clear();
        match frame_header(payload.len()) {
            Some(header) => out.extend_from_slice(&header),
            None => {
                println!("[{conn}] frame too large, closing");
                return;
            }
        }
        out.extend_from_slice(payload);
        if let Err(e) = stream.write_all(&out) {
            println!("[{conn}] write failed after {sent} frames: {e}");
            return;
        }
        sent += 1;
        stats.frames.fetch_add(1, Ordering::Relaxed);
        stats.bytes.fetch_add(out.len() as u64, Ordering::Relaxed);
        if garbage_due {
            println!(
                "[{conn}] injected garbage frame {garbage_sent}/{} ({} bytes)",
                fault.garbage_frames,
                payload.len()
            );
        }

        // 4. Pace to the configured rate. Pillow-case: if we fell far behind
        //    (e.g. after building the bank), restart the schedule instead of
        //    bursting frames.
        next += frame_duration;
        let now = Instant::now();
        if next > now {
            thread::sleep(next - now);
        } else if now.duration_since(next) > Duration::from_millis(250) {
            next = now;
        }
    }
}

/// Corrupt JPEG payloads injected by `--garbage-frames`: a JPEG cut down to its
/// header (valid SOI, no image data) and a fake JPEG with a valid SOI marker
/// followed by nonsense. Both are rejected by any conforming decoder.
fn build_garbage_payloads(bank: &FrameBank) -> Vec<Vec<u8>> {
    let Some(first) = bank.frames.first() else {
        return Vec::new();
    };
    let mut payloads = Vec::new();

    // 1. A "short" JPEG: only the first bytes survive.
    let cut = first.len().min(64).max(2);
    payloads.push(first[..cut].to_vec());

    // 2. A fake JPEG: correct SOI marker, deterministic nonsense afterwards.
    let len = (first.len() / 8).clamp(16, 2048);
    let mut fake = Vec::with_capacity(len + 2);
    fake.extend_from_slice(&[0xFF, 0xD8]);
    for index in 0..len {
        fake.push(((index * 37 + 11) % 251) as u8);
    }
    payloads.push(fake);
    payloads
}

/// Sleep in small slices so Ctrl-C / server shutdown stays responsive.
/// Returns `true` if the server was stopped while sleeping.
fn sleep_cancellable(stop: &AtomicBool, duration: Duration) -> bool {
    let deadline = Instant::now() + duration;
    while !stop.load(Ordering::Relaxed) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        thread::sleep(remaining.min(Duration::from_millis(20)));
    }
    true
}

/// Arm SO_LINGER(0) and close, so the peer sees a TCP RST instead of a FIN.
fn drop_with_rst(stream: TcpStream, conn: u64, sent: u64) {
    let armed = rst::set_rst_on_close(&stream);
    drop(stream);
    println!("[{conn}] injected drop: RST after {sent} frames (SO_LINGER armed={armed})");
}

fn log_ctl(conn: u64, code: u8, value: Option<&str>) {
    match value {
        Some(value) => println!("[{conn}] ctl {code} ({}) = {value}", ctl_code_name(code)),
        None => println!("[{conn}] ctl {code} ({})", ctl_code_name(code)),
    }
}

fn is_timeout(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
    )
}

// ---------------------------------------------------------------------------
// SO_LINGER(0) helper: close with RST instead of FIN
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod rst {
    use std::net::TcpStream;
    use std::os::windows::io::AsRawSocket;

    #[repr(C)]
    struct Linger {
        onoff: u16,
        linger: u16,
    }

    // winsock2.h / ws2tcpip.h: SOL_SOCKET = 0xffff, SO_LINGER = 0x0080.
    const SOL_SOCKET: i32 = 0xffff;
    const SO_LINGER: i32 = 0x0080;

    #[link(name = "ws2_32")]
    extern "system" {
        fn setsockopt(
            socket: usize,
            level: i32,
            optname: i32,
            optval: *const u8,
            optlen: i32,
        ) -> i32;
    }

    /// Arm `SO_LINGER { l_onoff: 1, l_linger: 0 }` so the next `close()` sends
    /// an RST instead of a graceful FIN. Returns false if setsockopt failed.
    pub fn set_rst_on_close(stream: &TcpStream) -> bool {
        let linger = Linger {
            onoff: 1,
            linger: 0,
        };
        // SAFETY: `stream` keeps the socket handle valid for the duration of the
        // call; setsockopt only reads size_of::<Linger>() bytes from a stack
        // value that outlives the FFI call. Option values are winsock constants.
        let rc = unsafe {
            setsockopt(
                stream.as_raw_socket() as usize,
                SOL_SOCKET,
                SO_LINGER,
                &linger as *const Linger as *const u8,
                std::mem::size_of::<Linger>() as i32,
            )
        };
        rc == 0
    }
}

#[cfg(unix)]
mod rst {
    use std::net::TcpStream;
    use std::os::unix::io::AsRawFd;

    /// Arm `SO_LINGER { l_onoff: 1, l_linger: 0 }` so the next `close()` sends
    /// an RST instead of a graceful FIN. Returns false if setsockopt failed.
    pub fn set_rst_on_close(stream: &TcpStream) -> bool {
        let linger = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        // SAFETY: `stream` keeps the fd valid for the call; setsockopt only
        // reads `size_of::<linger>()` bytes from a stack value that outlives
        // the FFI call. SOL_SOCKET/SO_LINGER are libc constants for the target.
        let rc = unsafe {
            libc::setsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                &linger as *const libc::linger as *const libc::c_void,
                std::mem::size_of::<libc::linger>() as libc::socklen_t,
            )
        };
        rc == 0
    }
}

#[cfg(not(any(windows, unix)))]
mod rst {
    use std::net::TcpStream;

    /// RST injection is not implemented on this platform; the connection
    /// closes gracefully.
    pub fn set_rst_on_close(_stream: &TcpStream) -> bool {
        false
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_video_request() {
        let parsed = parse_request(b"CMD /v3/video/jpg/1280x720").expect("complete request");
        assert_eq!(
            parsed.request,
            Request::Video {
                width: 1280,
                height: 720
            }
        );
        assert_eq!(parsed.consumed, b"CMD /v3/video/jpg/1280x720".len());
    }

    #[test]
    fn waits_for_partial_requests() {
        for partial in [
            &b"CMD"[..],
            b"CMD /v3/video/jpg/",
            b"CMD /v3/video/jpg/1280",
            b"CMD /v3/video/jpg/1280x",
            b"GET /bat",
            b"CMD /v1/ctl",
            b"CMD /v1/ctl?",
        ] {
            assert_eq!(parse_request(partial), None, "partial {partial:?}");
        }
    }

    #[test]
    fn parses_ctl_requests() {
        let parsed = parse_request(b"CMD /v1/ctl?6").expect("zoom");
        assert_eq!(
            parsed.request,
            Request::Ctl {
                code: 6,
                value: None
            }
        );

        let parsed = parse_request(b"CMD /v1/ctl?3=daylight").expect("wb");
        assert_eq!(
            parsed.request,
            Request::Ctl {
                code: 3,
                value: Some("daylight".to_string())
            }
        );
        assert_eq!(parsed.consumed, b"CMD /v1/ctl?3=daylight".len());
    }

    #[test]
    fn parses_battery_request() {
        let parsed = parse_request(b"GET /battery HTTP/1.0\r\n\r\n").expect("battery");
        assert_eq!(parsed.request, Request::Battery);
        assert_eq!(parsed.consumed, 25);
    }

    #[test]
    fn parses_stop_ping_audio_and_unknown() {
        assert_eq!(
            parse_request(b"CMD /v1/stop").unwrap().request,
            Request::Stop
        );
        assert_eq!(parse_request(b"CMD /ping").unwrap().request, Request::Ping);
        assert_eq!(
            parse_request(b"CMD /v2/audio").unwrap().request,
            Request::Audio
        );
        match parse_request(b"WHATEVER").unwrap().request {
            Request::Unknown(text) => assert_eq!(text, "WHATEVER"),
            other => panic!("expected unknown, got {other:?}"),
        }
    }

    #[test]
    fn consumes_requests_one_by_one() {
        let mut buf = b"CMD /v1/ctl?6CMD /v1/stop".to_vec();
        let first = parse_request(&buf).expect("first");
        assert_eq!(
            first.request,
            Request::Ctl {
                code: 6,
                value: None
            }
        );
        buf.drain(..first.consumed);
        assert_eq!(parse_request(&buf).unwrap().request, Request::Stop);
    }

    #[test]
    fn handshake_is_big_endian() {
        let raw = handshake_bytes(1280, 720);
        assert_eq!(&raw[0..2], &[0x05, 0x00]);
        assert_eq!(&raw[2..4], &[0x02, 0xd0]);
        assert_eq!(&raw[4..9], &[0, 0, 0, 0, 0]);
        // Cross-check against the real client's parser.
        let parsed = dcam_proto::protocol::Handshake::parse(raw);
        assert_eq!((parsed.width, parsed.height), (1280, 720));
        assert!(parsed.is_plausible());
        assert_eq!(parsed.tail(), [0; 5]);
    }

    #[test]
    fn frame_framing_is_little_endian() {
        assert_eq!(frame_header(0), None);
        assert_eq!(frame_header(0x1234), Some([0x34, 0x12, 0x00, 0x00]));
        let message = frame_message(b"\xFF\xD8hello").expect("message");
        assert_eq!(&message[..4], &[7, 0, 0, 0]);
        assert_eq!(&message[4..], b"\xFF\xD8hello");
    }

    #[test]
    fn battery_response_is_parseable_by_client() {
        let response = battery_response(87);
        let text = String::from_utf8(response.clone()).expect("utf8");
        assert!(text.starts_with("HTTP/1.0 200 OK\r\n"));
        assert!(text.contains("Content-Length: 2\r\n"));
        assert!(text.ends_with("\r\n\r\n87"));
        // Cross-check against the real client's parser.
        assert_eq!(dcam_proto::protocol::parse_battery(&response), Some(87));
    }

    #[test]
    fn served_size_is_capped_like_a_phone() {
        let cfg = Config {
            max_width: 640,
            max_height: 480,
            ..Config::default()
        };
        assert_eq!(cfg.served_size(1280, 720), (640, 480));
        assert_eq!(cfg.served_size(320, 240), (320, 240));
        assert_eq!(cfg.served_size(0, 0), (MIN_DIM, MIN_DIM));
        assert_eq!(cfg.served_size(100_000, 100_000), (640, 480));
    }

    #[test]
    fn config_validation_rejects_bad_values() {
        assert!(Config::default().validate().is_ok());
        assert!(Config {
            bind: String::new(),
            ..Config::default()
        }
        .validate()
        .is_err());
        assert!(Config {
            max_width: 4,
            ..Config::default()
        }
        .validate()
        .is_err());
        assert!(Config {
            fps: 0,
            ..Config::default()
        }
        .validate()
        .is_err());
        assert!(Config {
            quality: 101,
            ..Config::default()
        }
        .validate()
        .is_err());
        assert!(Config {
            cache_frames: 0,
            ..Config::default()
        }
        .validate()
        .is_err());
    }

    #[test]
    fn encodes_decodable_jpegs() {
        let renderer = Renderer::new(64, 48, Pattern::Bars, 4);
        let jpeg = encode_jpeg(&renderer.render(0, 1), 60).expect("encode");
        assert_eq!(&jpeg[..2], [0xFF, 0xD8], "JPEG SOI");
        let decoded = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg)
            .expect("decode own jpeg");
        assert_eq!((decoded.width(), decoded.height()), (64, 48));
    }

    #[test]
    fn bank_caches_identical_frames() {
        let renderer = Renderer::new(64, 48, Pattern::Counter, 3);
        let bank = FrameBank::build(64, 48, Pattern::Counter, 50, 1, 3).expect("bank");
        assert_eq!(bank.frames.len(), 3);
        for (index, jpeg) in bank.frames.iter().enumerate() {
            assert_eq!(&jpeg[..2], [0xFF, 0xD8]);
            let rendered = encode_jpeg(&renderer.render(index as u32, 1), 50).expect("render");
            assert_eq!(jpeg, &rendered, "bank frame {index} is deterministic");
        }
    }

    #[test]
    fn ctl_names_cover_protocol_codes() {
        assert_eq!(ctl_code_name(6), "zoom-in");
        assert_eq!(ctl_code_name(3), "white-balance");
        assert_eq!(ctl_code_name(255), "unknown");
    }
}
