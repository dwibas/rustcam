//! `mock-phone` — a fake DroidCam phone for hardware-free testing.
//!
//! Listens on a TCP port and speaks the DroidCam v3 MJPEG wire protocol:
//! it answers `CMD /v3/video/jpg/WxH` with the 9-byte handshake followed by
//! `<u32le len><jpeg>` frames at a fixed cadence, serves `GET /battery`, and
//! logs every `CMD /v1/ctl?<code>` control it receives. Ctrl-C stops the
//! server cleanly (no orphan threads, listener closed, summary printed).
//!
//! Run `mock-phone --help` for the options and `README.md` for examples.

use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use mock_phone::pattern::{Pattern, PATTERN_NAMES};
use mock_phone::{serve, Stats};

fn main() {
    if let Err(message) = run() {
        eprintln!("mock-phone: {message}");
        std::process::exit(2);
    }
}

fn run() -> Result<(), String> {
    let cli = Cli::parse(std::env::args().skip(1))?;
    if cli.help {
        print_help();
        return Ok(());
    }
    cli.config.validate()?;

    // Finer sleep granularity so frame pacing is close to the configured fps.
    let _timer = TimerResolution::new();

    let listener = TcpListener::bind((cli.config.bind.as_str(), cli.config.port))
        .map_err(|e| format!("bind {}:{}: {e}", cli.config.bind, cli.config.port))?;
    let local = listener
        .local_addr()
        .map_err(|e| format!("cannot read local address: {e}"))?;

    println!(
        "mock-phone {} — fake DroidCam phone (MJPEG over TCP)",
        env!("CARGO_PKG_VERSION")
    );
    println!("listening on  tcp://{local}");
    println!(
        "serving cap   {}x{} @ {} fps, jpeg q{}, pattern={}",
        cli.config.max_width,
        cli.config.max_height,
        cli.config.fps,
        cli.config.quality,
        cli.config.pattern.name()
    );
    println!(
        "battery       {}%   frame limit: {}   animation loop: {} frames",
        cli.config.battery,
        if cli.config.max_frames == 0 {
            "unlimited (per connection)".to_string()
        } else {
            format!("{} frames (per connection)", cli.config.max_frames)
        },
        cli.config.cache_frames
    );
    println!("faults        {}", fault_summary(&cli.config));
    println!("press Ctrl-C to stop");

    let stop = Arc::new(AtomicBool::new(false));
    {
        let stop = stop.clone();
        ctrlc::set_handler(move || stop.store(true, Ordering::Relaxed))
            .map_err(|e| format!("cannot install Ctrl-C handler: {e}"))?;
    }

    let stats = Arc::new(Stats::new());
    let server = {
        let cfg = Arc::new(cli.config.clone());
        let stats = stats.clone();
        let stop = stop.clone();
        thread::Builder::new()
            .name("mock-phone-accept".to_string())
            .spawn(move || serve(listener, cfg, stats, stop))
            .map_err(|e| format!("cannot start accept thread: {e}"))?
    };

    // Once-per-second throughput line while streaming (and a quiet heartbeat
    // when idle). Ctrl-C sets `stop` and leaves the loop.
    let mut last_frames = 0u64;
    let mut last_bytes = 0u64;
    let mut last_at = Instant::now();
    let mut idle_since = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(100));
        if server.is_finished() {
            eprintln!("mock-phone: server stopped unexpectedly");
            break;
        }
        let now = Instant::now();
        let elapsed = now.duration_since(last_at);
        if elapsed < Duration::from_secs(1) {
            continue;
        }
        let frames = stats.frames.load(Ordering::Relaxed);
        let bytes = stats.bytes.load(Ordering::Relaxed);
        let delta_frames = frames.saturating_sub(last_frames);
        let delta_bytes = bytes.saturating_sub(last_bytes);
        let seconds = elapsed.as_secs_f64();

        if delta_frames == 0 && stats.active.load(Ordering::Relaxed) == 0 {
            if idle_since.elapsed() >= Duration::from_secs(10) {
                println!(
                    "[stats] idle — no stream ({} connections so far)",
                    stats.connections.load(Ordering::Relaxed)
                );
                idle_since = now;
            }
        } else {
            println!(
                "[stats] {:5.1} fps  {:6.2} Mbit/s | frames {frames} (+{delta_frames})  \
                 bytes {:.2} MiB | conns {} active {} ctl {} battery {}",
                delta_frames as f64 / seconds,
                (delta_bytes as f64 * 8.0 / seconds) / 1_000_000.0,
                bytes as f64 / (1024.0 * 1024.0),
                stats.connections.load(Ordering::Relaxed),
                stats.active.load(Ordering::Relaxed),
                stats.ctl_requests.load(Ordering::Relaxed),
                stats.battery_requests.load(Ordering::Relaxed),
            );
            idle_since = now;
        }
        last_frames = frames;
        last_bytes = bytes;
        last_at = now;
    }

    println!("mock-phone: shutting down");
    match server.join() {
        Ok(Ok(())) => {}
        Ok(Err(e)) => eprintln!("mock-phone: accept loop error: {e}"),
        Err(_) => eprintln!("mock-phone: accept thread panicked"),
    }
    println!(
        "[summary] uptime {:.1}s, {} connections, {} frames, {:.2} MiB streamed",
        stats.uptime().as_secs_f64(),
        stats.connections.load(Ordering::Relaxed),
        stats.frames.load(Ordering::Relaxed),
        stats.bytes.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0),
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

struct Cli {
    config: mock_phone::Config,
    help: bool,
}

impl Cli {
    fn parse(mut args: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut config = mock_phone::Config::default();
        let mut help = false;

        while let Some(arg) = args.next() {
            match arg.as_str() {
                "-h" | "--help" => help = true,
                "--port" => config.port = parse_value(&mut args, "--port")?,
                "--bind" => config.bind = next_value(&mut args, "--bind")?,
                "--width" => config.max_width = parse_value(&mut args, "--width")?,
                "--height" => config.max_height = parse_value(&mut args, "--height")?,
                "--fps" => config.fps = parse_value(&mut args, "--fps")?,
                "--quality" => config.quality = parse_value(&mut args, "--quality")?,
                "--frames" => config.max_frames = parse_value(&mut args, "--frames")?,
                "--battery" => config.battery = parse_value(&mut args, "--battery")?,
                "--cache-frames" => config.cache_frames = parse_value(&mut args, "--cache-frames")?,
                "--pattern" => {
                    let value = next_value(&mut args, "--pattern")?;
                    config.pattern = Pattern::parse_name(&value).ok_or_else(|| {
                        format!(
                            "--pattern {value:?} is not one of: {}",
                            PATTERN_NAMES.join(", ")
                        )
                    })?;
                }
                "--drop-after" => {
                    config.fault.drop_after = Some(parse_value(&mut args, "--drop-after")?)
                }
                "--stall-after" => {
                    config.fault.stall_after = Some(parse_value(&mut args, "--stall-after")?)
                }
                "--stall-ms" => config.fault.stall_ms = parse_value(&mut args, "--stall-ms")?,
                "--slow-start-ms" => {
                    config.fault.slow_start_ms = parse_value(&mut args, "--slow-start-ms")?
                }
                "--garbage-frames" => {
                    config.fault.garbage_frames = parse_value(&mut args, "--garbage-frames")?
                }
                "--fault-plan" => {
                    let value = next_value(&mut args, "--fault-plan")?;
                    config.fault_plan = mock_phone::parse_fault_plan(&value)?;
                }
                other => {
                    return Err(format!("unknown argument {other:?} (try --help)"));
                }
            }
        }

        Ok(Self { config, help })
    }
}

fn next_value(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    args.next().ok_or_else(|| format!("{flag} needs a value"))
}

fn parse_value<T: std::str::FromStr>(
    args: &mut impl Iterator<Item = String>,
    flag: &str,
) -> Result<T, String> {
    let value = next_value(args, flag)?;
    value
        .parse()
        .map_err(|_| format!("{flag} has an invalid value: {value:?}"))
}

fn print_help() {
    println!(
        "mock-phone — fake DroidCam phone (MJPEG-over-TCP) for hardware-free tests

USAGE:
    mock-phone [OPTIONS]

OPTIONS:
    --port <PORT>         TCP port to listen on (default 4747, 0 = ephemeral)
    --bind <ADDR>         bind address (default 127.0.0.1; 0.0.0.0 for LAN)
    --width <W>           maximum stream width served (default 1280)
    --height <H>          maximum stream height served (default 720)
    --fps <FPS>           frame rate pushed, 1..=240 (default 30)
    --quality <Q>         JPEG quality of the frames, 1..=100 (default 75)
    --frames <N>          frames per connection, 0 = unlimited (default 0)
    --pattern <NAME>      test pattern: bars | counter (default bars)
    --battery <PCT>       battery percentage reported, 0..=100 (default 87)
    --cache-frames <N>    pre-encoded animation loop length, 1..=600 (default 60)
    -h, --help            print this help

FAULT INJECTION (default: none):
    --drop-after <N>      close the connection with a TCP RST after N frames
                          (0 = drop right after the handshake, i.e. no frames)
    --stall-after <N>     stop sending for --stall-ms after N frames, then resume
    --stall-ms <MS>       length of the injected stall (needs --stall-after)
    --slow-start-ms <MS>  delay the 9-byte handshake by MS milliseconds
    --garbage-frames <N>  inject N corrupt/short JPEGs (every 6th frame)
    --fault-plan <LIST>   comma-separated per-connection faults, one entry per
                          video connection (battery probes do not consume one);
                          the last entry sticks. Each entry is `none` or
                          clauses joined with '+': drop:N, stall:N:MS, slow:MS,
                          garbage:N. Example:
                            --fault-plan \"drop:40,drop:25,stall:20:900+drop:80,garbage:8+drop:80,none\"
                          --fault-plan overrides the individual fault flags.

The client's requested resolution (\"CMD /v3/video/jpg/WxH\") is clamped to
--width/--height like a real phone capping the stream; the 9-byte handshake
reports the size actually served. Camera controls are logged and zoom-in /
zoom-out re-render the pattern at 2x/4x/... up to 8x."
    );
}

/// One-line description of the configured fault injection for the banner.
fn fault_summary(config: &mock_phone::Config) -> String {
    if !config.fault_plan.is_empty() {
        let entries: Vec<String> = config
            .fault_plan
            .iter()
            .enumerate()
            .map(|(index, spec)| format!("#{} {}", index + 1, spec.describe()))
            .collect();
        return format!(
            "plan of {} video connection(s): {}",
            config.fault_plan.len(),
            entries.join(" -> ")
        );
    }
    config.fault.describe()
}

// ---------------------------------------------------------------------------
// Windows timer resolution
// ---------------------------------------------------------------------------

/// Windows' default Sleep granularity is ~15.6 ms, which would make a 30 fps
/// pacing loop drift badly. Raise it to 1 ms for the lifetime of the process.
#[cfg(windows)]
struct TimerResolution;

#[cfg(windows)]
impl TimerResolution {
    fn new() -> Self {
        // SAFETY: timeBeginPeriod/timeEndPeriod are process-global WinMM calls
        // that take only an integer; each begin is balanced by end in Drop.
        unsafe {
            timeBeginPeriod(1);
        }
        Self
    }
}

#[cfg(windows)]
impl Drop for TimerResolution {
    fn drop(&mut self) {
        // SAFETY: balances the timeBeginPeriod(1) in new().
        unsafe {
            timeEndPeriod(1);
        }
    }
}

#[cfg(windows)]
#[allow(non_snake_case)]
#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(period: u32) -> u32;
    fn timeEndPeriod(period: u32) -> u32;
}

#[cfg(not(windows))]
struct TimerResolution;

#[cfg(not(windows))]
impl TimerResolution {
    fn new() -> Self {
        Self
    }
}
