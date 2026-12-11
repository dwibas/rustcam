//! Threaded MJPEG stream client.
//!
//! One reader thread owns the socket. It does three things in a bounded loop
//! so control commands never get stuck behind a blocking read:
//!
//! 1. non-blocking-ish `read` with a short timeout into a 64 KiB scratch buffer
//! 2. drain the control queue onto the same socket
//! 3. slice complete `<len:u32le><jpeg>` frames out of an accumulator and
//!    publish each one to a [`Latest`] slot (old frames are dropped, never
//!    queued), while recycling the displaced buffers back from the decoder.
//!
//! Latency therefore stays at `network + decode`, independent of how far behind
//! the display happens to be.
//!
//! Transports: plain TCP (Wi-Fi, or USB for Android after `adb forward`) and
//! the iOS usbmux tunnel (see [`crate::usb`]).
//!
//! Robustness notes (verified with the fault-injecting mock phone):
//! * the **handshake** gets its own generous timeout ([`StreamConfig::handshake_timeout`]);
//!   a slow phone must not be mistaken for a dead socket by the small streaming
//!   read timeout;
//! * reconnect backoff is exponential and only reset after a session actually
//!   produced frames, so a phone that accepts TCP but cannot stream is not
//!   hammered with connections;
//! * frame sequence numbers are global across reconnects;
//! * payloads that do not start with a JPEG SOI marker are counted and skipped
//!   without desynchronising the accumulator.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::protocol::{self, Ctl, Handshake, HANDSHAKE_LEN};
use crate::slot::Latest;
use crate::usb;
use crate::usb::TunnelStream;

const MIN_BACKOFF: Duration = Duration::from_millis(150);
const MAX_BACKOFF: Duration = Duration::from_secs(2);

/// How to reach the phone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Transport {
    /// Plain TCP: Wi-Fi, or USB on Android after `adb forward tcp:4747 tcp:4747`.
    #[default]
    Tcp,
    /// iOS over USB through Apple's usbmux service ([`crate::usb::ios_tunnel`]).
    IosUsb,
}

/// How the stream client should dial the phone.
#[derive(Debug, Clone)]
pub struct StreamConfig {
    pub host: String,
    pub port: u16,
    /// Resolution to request from the phone.
    pub width: u32,
    pub height: u32,
    pub transport: Transport,
    pub connect_timeout: Duration,
    /// Timeout for the 9-byte handshake only (phones can be slow to start).
    pub handshake_timeout: Duration,
    /// Read timeout during streaming; also the worst-case control latency.
    pub read_timeout: Duration,
    pub retry: bool,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            host: "192.168.1.100".into(),
            port: protocol::DEFAULT_PORT,
            width: 1280,
            height: 720,
            transport: Transport::Tcp,
            connect_timeout: Duration::from_secs(2),
            // iPhones in particular can take several seconds to answer the
            // video request on the first connection; a slow phone is not a
            // dead socket.
            handshake_timeout: Duration::from_secs(20),
            read_timeout: Duration::from_millis(100),
            retry: true,
        }
    }
}

impl StreamConfig {
    pub fn target(&self) -> String {
        match self.transport {
            Transport::Tcp => format!("{}:{}", self.host, self.port),
            Transport::IosUsb => format!("USB -> phone:{}", self.port),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Event {
    Connecting { attempt: u32, target: String },
    Connected(Handshake),
    Lost(String),
    Stopped,
}

/// One compressed frame, still JPEG.
#[derive(Debug)]
pub struct Frame {
    pub data: Vec<u8>,
    pub seq: u64,
    pub received_at: Instant,
}

impl Frame {
    pub fn len(&self) -> usize {
        self.data.len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
}

/// Counters shared with the UI thread.
#[derive(Debug, Default)]
pub struct StreamStats {
    pub frames: AtomicU64,
    pub bytes: AtomicU64,
    pub reconnects: AtomicU64,
    pub bad_frames: AtomicU64,
}

#[derive(Debug)]
struct CtlCommand {
    code: Ctl,
    value: Option<String>,
}

/// Handle to a running stream client. Dropping it stops the reader thread.
pub struct VideoClient {
    frames: Arc<Latest<Frame>>,
    events: Option<Receiver<Event>>,
    ctl_tx: Sender<CtlCommand>,
    recycle_tx: Sender<Vec<u8>>,
    stats: Arc<StreamStats>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl VideoClient {
    pub fn spawn(cfg: StreamConfig) -> Self {
        let frames = Arc::new(Latest::new());
        let stats = Arc::new(StreamStats::default());
        let stop = Arc::new(AtomicBool::new(false));
        let (event_tx, events) = mpsc::channel();
        let (ctl_tx, ctl_rx) = mpsc::channel();
        let (recycle_tx, recycle_rx) = mpsc::channel();

        let join = {
            let frames = frames.clone();
            let stats = stats.clone();
            let stop = stop.clone();
            thread::Builder::new()
                .name("dcam-stream".into())
                .spawn(move || run(cfg, stop, frames, stats, event_tx, ctl_rx, recycle_rx))
                .expect("spawn stream thread")
        };

        Self {
            frames,
            events: Some(events),
            ctl_tx,
            recycle_tx,
            stats,
            stop,
            join: Some(join),
        }
    }

    pub fn frames(&self) -> &Arc<Latest<Frame>> {
        &self.frames
    }

    /// Borrow the event receiver (panics if it was already taken).
    pub fn events(&self) -> &Receiver<Event> {
        self.events.as_ref().expect("event receiver already taken")
    }

    /// Move the event receiver out; call once, after/before spawn.
    pub fn take_events(&mut self) -> Receiver<Event> {
        self.events.take().expect("event receiver already taken")
    }

    pub fn stats(&self) -> &Arc<StreamStats> {
        &self.stats
    }

    /// Hand a consumed compressed buffer back for reuse.
    pub fn recycle(&self) -> Sender<Vec<u8>> {
        self.recycle_tx.clone()
    }

    /// Queue a camera control command; delivered on the stream socket.
    pub fn control(&self, code: Ctl, value: Option<String>) {
        let _ = self.ctl_tx.send(CtlCommand { code, value });
    }

    pub fn is_stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.join.take() {
            let _ = h.join();
        }
    }
}

impl Drop for VideoClient {
    fn drop(&mut self) {
        self.stop();
    }
}

fn resolve(cfg: &StreamConfig) -> io::Result<SocketAddr> {
    let host = cfg.host.trim();
    let target = if host.contains(':') && !host.starts_with('[') {
        host.to_string()
    } else {
        format!("{host}:{}", cfg.port)
    };
    let mut addrs = target.to_socket_addrs()?;
    addrs
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::AddrNotAvailable, "no address resolved"))
}

fn connect(cfg: &StreamConfig) -> io::Result<usb::TunnelStream> {
    match cfg.transport {
        Transport::Tcp => {
            let addr = resolve(cfg)?;
            TcpStream::connect_timeout(&addr, cfg.connect_timeout).map(TunnelStream::Tcp)
        }
        Transport::IosUsb => usb::ios_tunnel(cfg.port, cfg.connect_timeout),
    }
}

fn sleep_checking(stop: &AtomicBool, mut d: Duration) {
    let step = Duration::from_millis(20);
    while !d.is_zero() && !stop.load(Ordering::Relaxed) {
        let s = d.min(step);
        thread::sleep(s);
        d -= s;
    }
}

fn send_event(tx: &Sender<Event>, ev: Event) -> bool {
    tx.send(ev).is_ok()
}

fn run(
    cfg: StreamConfig,
    stop: Arc<AtomicBool>,
    frames: Arc<Latest<Frame>>,
    stats: Arc<StreamStats>,
    events: Sender<Event>,
    ctl_rx: Receiver<CtlCommand>,
    recycle_rx: Receiver<Vec<u8>>,
) {
    let mut attempt: u32 = 0;
    let mut backoff = MIN_BACKOFF;
    let mut seq: u64 = 0;
    let mut first = true;

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if first {
            first = false;
        } else {
            stats.reconnects.fetch_add(1, Ordering::Relaxed);
        }
        if !send_event(
            &events,
            Event::Connecting {
                attempt,
                target: cfg.target(),
            },
        ) {
            break;
        }

        let stream = match connect(&cfg) {
            Ok(s) => s,
            Err(e) => {
                attempt = attempt.saturating_add(1);
                if !send_event(&events, Event::Lost(format!("connect: {e}"))) {
                    break;
                }
                if !cfg.retry {
                    break;
                }
                sleep_checking(&stop, backoff);
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
        };

        match session(
            &cfg,
            &stop,
            &frames,
            &stats,
            &events,
            &ctl_rx,
            &recycle_rx,
            stream,
            &mut seq,
        ) {
            Ok(frames_in_session) => {
                if frames_in_session > 0 {
                    // A session that actually delivered frames proves the link
                    // is healthy: reset the retry pressure.
                    attempt = 0;
                    backoff = MIN_BACKOFF;
                } else {
                    attempt = attempt.saturating_add(1);
                    sleep_checking(&stop, backoff);
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
                if stop.load(Ordering::Relaxed) || !cfg.retry {
                    break;
                }
            }
            Err(e) => {
                if !send_event(&events, Event::Lost(e.to_string())) {
                    break;
                }
                if !cfg.retry {
                    break;
                }
                attempt = attempt.saturating_add(1);
                sleep_checking(&stop, backoff);
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
    }

    let _ = send_event(&events, Event::Stopped);
}

#[allow(clippy::too_many_arguments)]
fn session(
    cfg: &StreamConfig,
    stop: &AtomicBool,
    frames: &Latest<Frame>,
    stats: &StreamStats,
    events: &Sender<Event>,
    ctl_rx: &Receiver<CtlCommand>,
    recycle_rx: &Receiver<Vec<u8>>,
    mut stream: usb::TunnelStream,
    seq: &mut u64,
) -> io::Result<u64> {
    stream.set_nodelay(true)?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    // The phone may take a moment to answer the video request; never let the
    // small streaming read timeout decide the handshake.
    stream.set_read_timeout(Some(cfg.handshake_timeout))?;

    stream.write_all(protocol::video_request(cfg.width, cfg.height).as_bytes())?;

    let mut hs_raw = [0u8; HANDSHAKE_LEN];
    stream.read_exact(&mut hs_raw)?;
    let handshake = Handshake::parse(hs_raw);
    if !handshake.is_plausible() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("implausible handshake {handshake:?}"),
        ));
    }
    if !send_event(events, Event::Connected(handshake)) {
        return Ok(0);
    }

    // Streaming phase: short reads so control commands and the stop flag are
    // never starved.
    stream.set_read_timeout(Some(cfg.read_timeout))?;

    let max_frame = protocol::max_frame_bytes(handshake.width, handshake.height);
    let mut scratch = vec![0u8; 64 * 1024];
    let mut acc: Vec<u8> = Vec::with_capacity(256 * 1024);
    let mut spare: Option<Vec<u8>> = None;
    let delivered: u64 = 0;

    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(delivered);
        }

        match stream.read(&mut scratch) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
            Ok(n) => acc.extend_from_slice(&scratch[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(e),
        }

        // Control commands ride the same socket, between frame reads.
        loop {
            match ctl_rx.try_recv() {
                Ok(cmd) => {
                    let req = protocol::ctl_request(cmd.code, cmd.value.as_deref());
                    if let Err(e) = stream.write_all(req.as_bytes()) {
                        return Err(e);
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(delivered),
            }
        }

        // Take recycled buffers from the decoder.
        while let Ok(buf) = recycle_rx.try_recv() {
            spare = Some(buf);
        }

        // Slice out every complete frame currently sitting in the accumulator.
        let mut off = 0usize;
        while acc.len() >= off + 4 {
            let len =
                u32::from_le_bytes([acc[off], acc[off + 1], acc[off + 2], acc[off + 3]]) as usize;
            if len == 0 || len > max_frame {
                stats.bad_frames.fetch_add(1, Ordering::Relaxed);
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("bad frame length {len} (max {max_frame})"),
                ));
            }
            if acc.len() < off + 4 + len {
                break;
            }
            let payload = &acc[off + 4..off + 4 + len];
            // A real DroidCam frame always starts with JPEG SOI. Anything else
            // is a corrupt length prefix: skip it but stay aligned.
            if len < 4 || payload[0] != 0xFF || payload[1] != 0xD8 {
                stats.bad_frames.fetch_add(1, Ordering::Relaxed);
                off += 4 + len;
                continue;
            }

            let mut buf = spare.take().unwrap_or_default();
            buf.clear();
            buf.extend_from_slice(payload);

            *seq = seq.wrapping_add(1);
            stats.frames.fetch_add(1, Ordering::Relaxed);
            stats.bytes.fetch_add(len as u64, Ordering::Relaxed);
            let banner = Frame {
                data: buf,
                seq: *seq,
                received_at: Instant::now(),
            };
            if let Some(old) = frames.publish(banner) {
                spare = Some(old.data);
            }
            off += 4 + len;
        }

        if off > 0 {
            acc.copy_within(off.., 0);
            let new_len = acc.len() - off;
            acc.truncate(new_len);
        }

        // A wildly out-of-sync accumulator means the stream is corrupt.
        if acc.len() > max_frame + 4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "stream desynchronised",
            ));
        }
    }
}
