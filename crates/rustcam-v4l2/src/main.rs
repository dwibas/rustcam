//! RustCam virtual camera for Linux: `dcam-shm` consumer -> V4L2 loopback.
//!
//! This is the Linux counterpart of the Windows DirectShow filter
//! (`rustcam_vcam.dll`): the `rustcam` app publishes BGRA frames into the
//! shared-memory channel, and this process copies them into a
//! [v4l2loopback](https://github.com/umlaeute/v4l2loopback) device named
//! "RustCam Virtual Camera". Any V4L2 consumer (OBS, Zoom, Chrome, Teams,
//! `ffmpeg -f v4l2`) then sees an ordinary webcam.
//!
//! Behaviour mirrors the DirectShow filter's contract:
//! * the device format is negotiated once at startup (the producer's size
//!   when it is already running, otherwise `--width`x`--height`) and is never
//!   renegotiated mid-stream; frames of a different size are resampled
//!   (nearest neighbour) into the negotiated size,
//! * pixel format is `BGR32` when the device offers it (byte-identical to the
//!   channel's BGRA8), falling back to `RGB32` with an R/B swizzle,
//! * with no producer (or no new frame yet) the last good frame is repeated,
//!   and before the first frame an animated test pattern is served, so a
//!   capture never freezes or fails.
//!
//! ```text
//! sudo modprobe v4l2loopback devices=1 video_nr=42 \
//!     card_label="RustCam Virtual Camera"
//! rustcam-v4l2 [--device /dev/video42] [--fps 30] [--frames N] [--log-file PATH]
//! ffmpeg -f v4l2 -i /dev/video42 -frames:v 60 out.avi
//! ```
//!
//! The `rustcam` GUI spawns this binary automatically (when found next to
//! itself) while streaming with the virtual camera enabled; `--frames` and
//! `--timeout` exist for scripted verification (`scripts/verify.sh`).

#![cfg(unix)]

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Args {
    device: Option<PathBuf>,
    width: u32,
    height: u32,
    fps: u32,
    frames: Option<u64>,
    timeout: Option<Duration>,
    test_pattern_only: bool,
    log_file: Option<PathBuf>,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            device: None,
            width: 1280,
            height: 720,
            fps: 30,
            frames: None,
            timeout: None,
            test_pattern_only: false,
            log_file: None,
        }
    }
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args::default();
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < argv.len() {
        let arg = argv[i].as_str();
        let next = |i: &mut usize| -> Result<String, String> {
            *i += 1;
            argv.get(*i)
                .cloned()
                .ok_or_else(|| format!("{arg} needs a value"))
        };
        match arg {
            "--device" | "-d" => args.device = Some(PathBuf::from(next(&mut i)?)),
            "--width" | "-w" => {
                args.width = next(&mut i)?.parse().map_err(|_| "--width: bad number")?
            }
            "--height" | "-h" => {
                args.height = next(&mut i)?.parse().map_err(|_| "--height: bad number")?
            }
            "--fps" => args.fps = next(&mut i)?.parse().map_err(|_| "--fps: bad number")?,
            "--frames" | "-n" => {
                args.frames = Some(next(&mut i)?.parse().map_err(|_| "--frames: bad number")?)
            }
            "--timeout" => {
                let s: u64 = next(&mut i)?.parse().map_err(|_| "--timeout: bad number")?;
                args.timeout = Some(Duration::from_secs(s));
            }
            "--test-pattern" => args.test_pattern_only = true,
            "--log-file" => args.log_file = Some(PathBuf::from(next(&mut i)?)),
            "--help" => {
                println!("usage: rustcam-v4l2 [--device /dev/video42] [--width W] [--height H] [--fps N] [--frames N] [--timeout SECS] [--test-pattern] [--log-file PATH]");
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
        i += 1;
    }
    if args.width == 0 || args.height == 0 || args.fps == 0 {
        return Err("--width/--height/--fps must be non-zero".into());
    }
    Ok(args)
}

// ---------------------------------------------------------------------------
// Logging (stderr + optional file; the GUI passes --log-file)
// ---------------------------------------------------------------------------

struct Logger {
    file: Option<File>,
}

impl Logger {
    fn open(path: &Option<PathBuf>) -> Self {
        let file = path.as_ref().and_then(|p| {
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            OpenOptions::new().create(true).append(true).open(p).ok()
        });
        Self { file }
    }

    fn log(&mut self, msg: String) {
        eprintln!("[rustcam-v4l2] {msg}");
        if let Some(f) = self.file.as_mut() {
            let _ = writeln!(f, "[rustcam-v4l2] {msg}");
            let _ = f.flush();
        }
    }
}

macro_rules! logln {
    ($logger:expr, $($arg:tt)*) => {
        $logger.log(format!($($arg)*))
    };
}

// ---------------------------------------------------------------------------
// V4L2 plumbing (kernel ABI structs; see linux/videodev2.h)
// ---------------------------------------------------------------------------

const V4L2_PIX_FMT_BGR32: u32 = u32::from_le_bytes(*b"BGR4");
const V4L2_PIX_FMT_RGB32: u32 = u32::from_le_bytes(*b"RGB4");
const V4L2_FIELD_NONE: u32 = 1;
const V4L2_BUF_TYPE_VIDEO_OUTPUT: u32 = 2;
const V4L2_COLORSPACE_SRGB: u32 = 7;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct V4l2PixFormat {
    width: u32,
    height: u32,
    pixelformat: u32,
    field: u32,
    bytesperline: u32,
    sizeimage: u32,
    colorspace: u32,
    priv_: u32,
    flags: u32,
    ycbcr_enc: u32,
    quantization: u32,
    xfer_func: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct V4l2Format {
    ty: u32,
    // The fmt union is 8-byte aligned in C, so it starts at offset 8, not
    // right after `type` — this padding word is load-bearing (without it
    // every pix field lands 4 bytes early and S_FMT fails with EINVAL).
    _pad_type: u32,
    // Largest union member is raw_data[200]; the kernel reads the pix
    // fields out of the same 200 bytes. Total size 208 also matters: the
    // S_FMT ioctl request word encodes sizeof(v4l2_format), and a wrong
    // size is rejected with ENOTTY.
    raw: [u8; 200],
}

impl Default for V4l2Format {
    fn default() -> Self {
        Self {
            ty: 0,
            _pad_type: 0,
            raw: [0; 200],
        }
    }
}

impl V4l2Format {
    fn pix(&mut self) -> &mut V4l2PixFormat {
        // SAFETY: the first 48 bytes of `raw` overlay `v4l2_pix_format`;
        // `raw` is 200 bytes and zero-initialised by the constructors here.
        unsafe { &mut *(self.raw.as_mut_ptr().cast::<V4l2PixFormat>()) }
    }
    fn pix_ref(&self) -> &V4l2PixFormat {
        // SAFETY: see `pix`.
        unsafe { &*(self.raw.as_ptr().cast::<V4l2PixFormat>()) }
    }
}

/// `_IOWR('V', nr, size)` for the running struct size (kernel ioctl encoding).
fn iowr(nr: u32, size_of_arg: usize) -> libc::c_ulong {
    const IOC_WRITE: libc::c_ulong = 1;
    const IOC_READ: libc::c_ulong = 2;
    ((IOC_READ | IOC_WRITE) << 30)
        | ((size_of_arg as libc::c_ulong) << 16)
        | (u32::from(b'V') as libc::c_ulong) << 8
        | nr as libc::c_ulong
}

fn ioctl(fd: i32, request: libc::c_ulong, arg: *mut libc::c_void) -> io::Result<()> {
    // SAFETY: callers pass a valid fd and a pointer to a buffer matching the
    // ioctl's argument struct (v4l2_format for both requests used here).
    let rc = unsafe { libc::ioctl(fd, request, arg) };
    if rc != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Output pixel layout the device actually negotiated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutFormat {
    /// Device takes B,G,R,X bytes per pixel: channel frames pass through.
    Bgr32,
    /// Device takes R,G,B,X bytes per pixel: swap R/B when writing.
    Rgb32,
}

#[allow(dead_code)] // `fd` mirrors the File's fd for ioctls during open
struct V4l2Output {
    file: File,
    fd: i32,
    width: u32,
    height: u32,
    format: OutFormat,
}

impl V4l2Output {
    fn open(path: &Path, want_w: u32, want_h: u32) -> io::Result<Self> {
        use std::os::unix::io::AsRawFd;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC)
            .open(path)?;
        let fd = file.as_raw_fd();

        // Try BGR32 first (zero-copy passthrough), then RGB32.
        let mut last_err: Option<io::Error> = None;
        for fourcc in [V4L2_PIX_FMT_BGR32, V4L2_PIX_FMT_RGB32] {
            let mut fmt = V4l2Format::default();
            fmt.ty = V4L2_BUF_TYPE_VIDEO_OUTPUT;
            {
                let pix = fmt.pix();
                pix.width = want_w;
                pix.height = want_h;
                pix.pixelformat = fourcc;
                pix.field = V4L2_FIELD_NONE;
                // Deliberately leave bytesperline/sizeimage zero: the kernel
                // fills them in, and v4l2loopback rejects a pre-filled
                // sizeimage that does not match its current buffer size.
                pix.colorspace = V4L2_COLORSPACE_SRGB;
            }
            match ioctl(
                fd,
                iowr(5, std::mem::size_of::<V4l2Format>()),
                (&mut fmt as *mut V4l2Format).cast(),
            ) {
                Ok(()) => {
                    let got = fmt.pix_ref();
                    let format = match got.pixelformat {
                        V4L2_PIX_FMT_BGR32 => OutFormat::Bgr32,
                        V4L2_PIX_FMT_RGB32 => OutFormat::Rgb32,
                        other => {
                            return Err(io::Error::new(
                                io::ErrorKind::Unsupported,
                                format!("device negotiated unexpected pixel format 0x{other:08x}"),
                            ));
                        }
                    };
                    if got.width == 0 || got.height == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "device returned 0x0",
                        ));
                    }
                    return Ok(Self {
                        file,
                        fd,
                        width: got.width,
                        height: got.height,
                        format,
                    });
                }
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| io::Error::from(io::ErrorKind::Unsupported)))
    }

    fn frame_bytes(&self) -> usize {
        self.width as usize * self.height as usize * 4
    }

    /// Write one BGRA frame (already sized to this device) to the loopback.
    fn write_bgra(&mut self, bgra: &[u8]) -> io::Result<()> {
        debug_assert_eq!(bgra.len(), self.frame_bytes());
        if self.format == OutFormat::Bgr32 {
            self.file.write_all(bgra)
        } else {
            // RGB32 device: swap R and B in place in a scratch-sized pass by
            // mutating a copy is wasteful; swap in chunks via a stack buffer.
            let mut buf = [0u8; 8192];
            let mut rest = bgra;
            while !rest.is_empty() {
                let n = rest.len().min(buf.len());
                buf[..n].copy_from_slice(&rest[..n]);
                for px in buf[..n].chunks_exact_mut(4) {
                    px.swap(0, 2);
                }
                self.file.write_all(&buf[..n])?;
                rest = &rest[n..];
            }
            Ok(())
        }
    }
}

/// Find the loopback device whose card label is `label` (scan
/// `/sys/class/video4linux/video*/name`), falling back to any device whose
/// label mentions "loopback". Returns `/dev/videoN`.
fn find_device(prefer_label: &str) -> Option<PathBuf> {
    let sys = Path::new("/sys/class/video4linux");
    let entries = std::fs::read_dir(sys).ok()?;
    let mut fallback: Option<PathBuf> = None;
    for entry in entries.flatten() {
        let name_path = entry.path().join("name");
        let Ok(label) = std::fs::read_to_string(&name_path) else {
            continue;
        };
        let label = label.trim();
        let file_name = entry.file_name();
        let Some(index) = file_name.to_str().and_then(|n| n.strip_prefix("video")) else {
            continue;
        };
        let dev = PathBuf::from(format!("/dev/video{index}"));
        if label == prefer_label {
            return Some(dev);
        }
        if fallback.is_none() && label.to_ascii_lowercase().contains("loopback") {
            fallback = Some(dev);
        }
    }
    fallback
}

// ---------------------------------------------------------------------------
// Frame helpers (pure; unit-tested below)
// ---------------------------------------------------------------------------

/// Animated test pattern (used before the first producer frame): moving
/// gradient + a sweeping white bar, so consecutive frames always differ.
fn test_pattern(dst: &mut [u8], width: u32, height: u32, tick: u64) {
    let w = width as usize;
    let h = height as usize;
    debug_assert_eq!(dst.len(), w * h * 4);
    let bar = ((tick * 16) as usize) % w.max(1);
    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) * 4;
            let (mut r, mut g, mut b) = (
                ((x * 255) / w.max(1)) as u8,
                ((y * 255) / h.max(1)) as u8,
                128u8,
            );
            if x.abs_diff(bar) < 3 || x.abs_diff(bar.wrapping_add(w)) < 3 {
                r = 255;
                g = 255;
                b = 255;
            }
            dst[i] = b;
            dst[i + 1] = g;
            dst[i + 2] = r;
            dst[i + 3] = 255;
        }
    }
}

/// Nearest-neighbour resample of a BGRA frame into `dst` (exact target size).
fn resample_bgra(src: &[u8], sw: u32, sh: u32, dst: &mut [u8], dw: u32, dh: u32) {
    debug_assert_eq!(dst.len(), dw as usize * dh as usize * 4);
    if sw == dw && sh == dh {
        dst.copy_from_slice(&src[..dst.len()]);
        return;
    }
    for y in 0..dh {
        let sy = ((y as u64 * sh as u64) / dh.max(1) as u64) as usize;
        for x in 0..dw {
            let sx = ((x as u64 * sw as u64) / dw.max(1) as u64) as usize;
            let s = (sy * sw as usize + sx) * 4;
            let d = (y as usize * dw as usize + x as usize) * 4;
            dst[d..d + 4].copy_from_slice(&src[s..s + 4]);
        }
    }
}

// ---------------------------------------------------------------------------
// Signals
// ---------------------------------------------------------------------------

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn install_signal_handlers() {
    // SAFETY: `on_signal` only sets an atomic flag; async-signal-safe enough.
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
    }
}

// ---------------------------------------------------------------------------
// Main loop
// ---------------------------------------------------------------------------

fn run(args: Args, logger: &mut Logger) -> io::Result<u64> {
    install_signal_handlers();

    // --- open the loopback device -------------------------------------------
    let device = match &args.device {
        Some(p) => p.clone(),
        None => find_device("RustCam Virtual Camera").ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "no v4l2loopback device found: load it with `sudo modprobe v4l2loopback \
                 devices=1 video_nr=42 card_label=\"RustCam Virtual Camera\"` \
                 or pass --device",
            )
        })?,
    };

    // --- attach to the producer if it is already there (initial geometry) --
    let mut consumer: Option<dcam_shm::Consumer> = if args.test_pattern_only {
        None
    } else {
        dcam_shm::Consumer::open().ok().inspect(|c| {
            logln!(
                logger,
                "attached to shm channel {}x{}",
                c.header().width,
                c.header().height
            );
        })
    };
    let (want_w, want_h) = match &consumer {
        Some(c) => (c.header().width, c.header().height),
        None => (args.width, args.height),
    };

    let mut output = V4l2Output::open(&device, want_w, want_h).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!(
                "{}: {e} (is v4l2loopback loaded? are you in the 'video' group?)",
                device.display()
            ),
        )
    })?;
    logln!(
        logger,
        "device {} {}x{} format={:?}",
        device.display(),
        output.width,
        output.height,
        output.format
    );

    let period = Duration::from_millis((1000.0 / args.fps as f32).max(1.0) as u64);
    let started = Instant::now();
    let mut last_good: Vec<u8> = vec![0; output.frame_bytes()];
    let mut have_frame = false;
    let mut written: u64 = 0;
    let mut tick: u64 = 0;
    let mut pattern_buf = vec![0u8; output.frame_bytes()];
    let mut scratch = vec![0u8; output.frame_bytes()];
    let mut src_buf: Vec<u8> = Vec::new();
    let mut last_open_try = Instant::now() - Duration::from_secs(1);
    let mut last_open_log = Instant::now() - Duration::from_secs(60);

    while !STOP.load(Ordering::Relaxed) {
        if let Some(limit) = args.frames {
            if written >= limit {
                break;
            }
        }
        if let Some(t) = args.timeout {
            if started.elapsed() >= t {
                logln!(logger, "timeout reached after {written} frames");
                break;
            }
        }
        let frame_started = Instant::now();

        // --- obtain the next frame to write --------------------------------
        let mut got_new = false;
        if !args.test_pattern_only {
            if consumer.is_none() && last_open_try.elapsed() >= Duration::from_millis(500) {
                // Retried at most twice a second while no producer is there,
                // and logged sparingly: a missing producer is the normal
                // idle state, not an error condition worth spamming over.
                last_open_try = Instant::now();
                match dcam_shm::Consumer::open() {
                    Ok(c) => {
                        logln!(
                            logger,
                            "attached to shm channel {}x{}",
                            c.header().width,
                            c.header().height
                        );
                        consumer = Some(c);
                    }
                    Err(ref e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => {
                        if last_open_log.elapsed() >= Duration::from_secs(10) {
                            last_open_log = Instant::now();
                            logln!(logger, "shm open failed (retrying): {e}");
                        }
                    }
                }
            }
            if let Some(c) = consumer.as_mut() {
                c.wait(50);
                // Size the scratch from the live header, not our cached one.
                let need = c.frame_bytes();
                if src_buf.len() < need {
                    src_buf.resize(need, 0);
                }
                if let Some(info) = c.read_latest(&mut src_buf) {
                    resample_bgra(
                        &src_buf[..info.frame_bytes()],
                        info.width,
                        info.height,
                        &mut scratch,
                        output.width,
                        output.height,
                    );
                    last_good.copy_from_slice(&scratch);
                    have_frame = true;
                    got_new = true;
                }
            }
        }

        if !got_new && !have_frame {
            test_pattern(&mut pattern_buf, output.width, output.height, tick);
            last_good.copy_from_slice(&pattern_buf);
        }

        // --- write (pace to --fps) ------------------------------------------
        match output.write_bgra(&last_good) {
            Ok(()) => {
                written += 1;
                tick += 1;
            }
            Err(e) => {
                // `EPIPE`/`ECONNRESET` here usually mean the loopback device
                // went away (module unloaded); anything else is fatal enough
                // that retrying a stream of writes would just spam.
                logln!(
                    logger,
                    "write to {} failed after {written} frames: {e}",
                    device.display()
                );
                return Err(e);
            }
        }

        let elapsed = frame_started.elapsed();
        if elapsed < period {
            std::thread::sleep(period - elapsed);
        }
    }

    logln!(logger, "stopping after {written} frames");
    Ok(written)
}

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("rustcam-v4l2: {e}");
            std::process::exit(2);
        }
    };
    let mut logger = Logger::open(&args.log_file);
    match run(args, &mut logger) {
        Ok(_) => {}
        Err(e) => {
            logln!(logger, "fatal: {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pattern_changes_and_is_bgra_sized() {
        let (w, h) = (64u32, 8u32);
        let mut a = vec![0u8; (w * h * 4) as usize];
        let mut b = a.clone();
        test_pattern(&mut a, w, h, 0);
        test_pattern(&mut b, w, h, 1);
        assert_ne!(a, b, "consecutive pattern frames must differ");
        assert!(a.chunks_exact(4).all(|p| p[3] == 255));
    }

    #[test]
    fn resample_identity_and_downscale() {
        // 2x1: red, green (BGRA)
        let src: [u8; 8] = [0, 0, 255, 255, 0, 255, 0, 255];
        let mut dst = vec![0u8; 8];
        resample_bgra(&src, 2, 1, &mut dst, 2, 1);
        assert_eq!(dst, src);
        // Downscale 2x1 -> 1x1 picks the left pixel.
        let mut one = vec![0u8; 4];
        resample_bgra(&src, 2, 1, &mut one, 1, 1);
        assert_eq!(one, [0, 0, 255, 255]);
        // Upscale 1x1 -> 2x2 replicates.
        let mut big = vec![0u8; 16];
        resample_bgra(&src[..4], 1, 1, &mut big, 2, 2);
        assert!(big.chunks_exact(4).all(|p| p == &[0, 0, 255, 255]));
    }

    #[test]
    fn ioctl_encoding_matches_kernel() {
        // _IOWR('V', 5, sizeof(v4l2_format)=208) == 0xC0D05605.
        assert_eq!(std::mem::size_of::<V4l2Format>(), 208);
        assert_eq!(std::mem::size_of::<V4l2PixFormat>(), 48);
        assert_eq!(iowr(5, 208), 0xC0D0_5605);
    }

    #[test]
    fn fourcc_byte_order() {
        assert_eq!(V4L2_PIX_FMT_BGR32.to_le_bytes(), *b"BGR4");
        assert_eq!(V4L2_PIX_FMT_RGB32.to_le_bytes(), *b"RGB4");
    }
}
