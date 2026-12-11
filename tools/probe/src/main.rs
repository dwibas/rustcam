//! `probe` — connect to a DroidCam phone (or `mock-phone`), decode the MJPEG
//! stream with `dcam-codec` and print measured stream health.
//!
//! It reports the handshake (including the raw 9 bytes), the served resolution,
//! frames/s, Mbit/s, decode latency percentiles, how long frames waited in the
//! latest-frame slot before decoding, dropped frames — and can dump decoded
//! frames to PNG. Camera controls can be sent first (`--ctl`, `--wb`) and the
//! battery endpoint queried (`--battery`).
//!
//! Exit codes: `0` = requested frame count measured, `1` = no connection or no
//! frames, `2` = stream stalled/ended before the requested frame count.
//!
//! Run `probe --help` for the options.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use dcam_codec::JpegDecoder;
use dcam_proto::{protocol, Ctl, Event, Handshake, StreamConfig, VideoClient};

const DEFAULT_HOST: &str = "127.0.0.1";
const DEFAULT_FRAMES: u64 = 120;
/// How long to wait for the TCP connection + handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long without a frame before the stream is declared stalled.
const STALL_TIMEOUT: Duration = Duration::from_secs(3);

fn main() {
    let code = match run() {
        Ok(code) => code,
        Err(message) => {
            eprintln!("probe: {message}");
            1
        }
    };
    std::process::exit(code);
}

fn run() -> Result<i32, String> {
    let args = match Args::parse(std::env::args().skip(1))? {
        Some(args) => args,
        None => {
            print_help();
            return Ok(0);
        }
    };

    if args.reconnect_stress {
        return run_reconnect_stress(&args);
    }

    println!("probe: DroidCam stream measurement (dcam-proto + dcam-codec)");
    println!(
        "target:    {}:{}   request: {}x{}   frames: {}",
        args.host,
        args.port,
        args.width,
        args.height,
        if args.frames == 0 {
            "until stall".to_string()
        } else {
            args.frames.to_string()
        }
    );

    if let Some(dir) = &args.save_dir {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("create --save-dir {}: {e}", dir.display()))?;
    }

    // -- connect and wait for the phone handshake --------------------------
    let config = StreamConfig {
        host: args.host.clone(),
        port: args.port,
        width: args.width,
        height: args.height,
        connect_timeout: Duration::from_secs(3),
        handshake_timeout: HANDSHAKE_TIMEOUT,
        read_timeout: Duration::from_millis(args.read_timeout_ms.max(1)),
        retry: false,
        transport: dcam_proto::Transport::Tcp,
    };
    let spawn_started = Instant::now();
    let mut client = VideoClient::spawn(config);
    // Snapshot the network counters immediately: frames can arrive while we are
    // still waiting for the handshake / sending controls, and they are part of
    // the measured stream.
    let stats = client.stats().clone();
    let network_frames_start = stats.frames.load(Ordering::Relaxed);
    let network_bytes_start = stats.bytes.load(Ordering::Relaxed);
    let (handshake, handshake_time) = wait_for_handshake(&mut client, spawn_started)?;

    println!(
        "handshake: {}x{} in {:.1} ms   raw=[{}]   tail=[{}]",
        handshake.width,
        handshake.height,
        handshake_time.as_secs_f64() * 1000.0,
        hex(&handshake.raw),
        hex(&handshake.tail())
    );
    if (handshake.width, handshake.height) != (args.width, args.height) {
        println!(
            "note:      phone capped the request {}x{} -> {}x{} (trusting handshake)",
            args.width, args.height, handshake.width, handshake.height
        );
    }

    // -- optional camera controls + battery --------------------------------
    let mut controls: Vec<String> = Vec::new();
    for name in &args.ctls {
        let ctl = parse_ctl(name)?;
        client.control(ctl, None);
        controls.push(format!("{} ({})", ctl.name(), ctl as u8));
    }
    if let Some(wb) = &args.wb {
        let known = protocol::WHITE_BALANCE_VALUES
            .iter()
            .any(|(_, value)| *value == wb.as_str());
        if !known {
            let values: Vec<&str> = protocol::WHITE_BALANCE_VALUES
                .iter()
                .map(|(_, value)| *value)
                .collect();
            return Err(format!(
                "--wb {wb:?} is not a known white balance value ({})",
                values.join(", ")
            ));
        }
        client.control(Ctl::WhiteBalance, Some(wb.clone()));
        controls.push(format!("white-balance=({wb})"));
    }
    if !controls.is_empty() {
        println!("ctl sent:  {}", controls.join(", "));
    }
    if args.battery {
        match poll_battery(&args.host, args.port) {
            Some(percent) => println!("battery:   {percent}%"),
            None => println!("battery:   unavailable (no reply within 2 s)"),
        }
    }

    // -- measure -----------------------------------------------------------
    let frames_slot = client.frames().clone();
    let mut decoder = JpegDecoder::new();
    let mut seen_version: u64 = 0;
    let mut processed: u64 = 0;
    let mut decode_errors: u64 = 0;
    let mut saved: u64 = 0;
    let mut decode_ms: Vec<f64> = Vec::with_capacity(args.frames.min(100_000) as usize);
    let mut age_ms: Vec<f64> = Vec::with_capacity(args.frames.min(100_000) as usize);
    let mut frame_bytes: Vec<usize> = Vec::new();
    let mut decoded_size = (handshake.width, handshake.height);
    let mut first_received: Option<Instant> = None;
    let mut last_received: Option<Instant> = None;
    let mut last_progress = Instant::now();
    let mut stream_ended: Option<String> = None;

    let stream_started = Instant::now();

    loop {
        if args.frames != 0 && processed >= args.frames {
            break;
        }
        if let Some(reason) = &stream_ended {
            println!("stream ended early: {reason}");
            break;
        }
        if last_progress.elapsed() >= STALL_TIMEOUT {
            println!(
                "stream stalled: no decoded frame for {} ms",
                STALL_TIMEOUT.as_millis()
            );
            break;
        }

        // Drain lifecycle events without blocking so a disconnect is noticed
        // immediately instead of after the stall timeout.
        while let Ok(event) = client.events().try_recv() {
            match event {
                Event::Lost(reason) => stream_ended = Some(reason),
                Event::Stopped => {
                    if stream_ended.is_none() {
                        stream_ended = Some("reader thread stopped".to_string());
                    }
                }
                Event::Connecting { .. } | Event::Connected(_) => {}
            }
        }
        if stream_ended.is_some() {
            continue;
        }

        let wait = STALL_TIMEOUT
            .saturating_sub(last_progress.elapsed())
            .min(Duration::from_millis(200));
        let Some((version, frame)) = frames_slot.take_newer(seen_version, wait) else {
            continue;
        };
        seen_version = version;

        let received_at = frame.received_at;
        let age = received_at.elapsed();
        let decode_started = Instant::now();
        let decoded = decoder.decode(&frame.data);
        let decode_time = decode_started.elapsed();

        match decoded {
            Ok((width, height)) => {
                decoded_size = (width, height);
                decode_ms.push(decode_time.as_secs_f64() * 1000.0);
                age_ms.push(age.as_secs_f64() * 1000.0);
                frame_bytes.push(frame.data.len());
                processed += 1;
                last_progress = Instant::now();
                first_received.get_or_insert(received_at);
                last_received = Some(received_at);

                if let Some(dir) = &args.save_dir {
                    let path = dir.join(format!("frame_{processed:06}.png"));
                    save_png(&decoder, width, height, &path)?;
                    saved += 1;
                }
            }
            Err(err) => {
                decode_errors += 1;
                last_progress = Instant::now();
                eprintln!("decode error on frame #{processed}: {err}");
            }
        }
    }

    let wall = stream_started.elapsed();
    let network_frames = stats
        .frames
        .load(Ordering::Relaxed)
        .saturating_sub(network_frames_start);
    let network_bytes = stats
        .bytes
        .load(Ordering::Relaxed)
        .saturating_sub(network_bytes_start);
    let bad_frames = stats.bad_frames.load(Ordering::Relaxed);
    let reconnects = stats.reconnects.load(Ordering::Relaxed);
    client.stop();

    // -- optional PNG of the last frame ------------------------------------
    if let Some(out) = &args.out {
        if processed == 0 {
            eprintln!("probe: no frame decoded, not writing --out");
        } else {
            save_png(&decoder, decoded_size.0, decoded_size.1, out)?;
            println!("saved:     {} (last frame)", out.display());
        }
    }

    // -- report ------------------------------------------------------------
    println!();
    println!("--- measurements -------------------------------------------------");
    if processed == 0 {
        println!(
            "result:    FAILED — no frames decoded ({} arrived from the network)",
            network_frames
        );
        return Ok(1);
    }

    let span = match (first_received, last_received) {
        (Some(first), Some(last)) if processed > 1 => last.saturating_duration_since(first),
        _ => wall,
    };
    let span_secs = span.as_secs_f64().max(f64::EPSILON);
    let fps = if processed > 1 {
        (processed - 1) as f64 / span_secs
    } else {
        0.0
    };
    // Bitrate over the active streaming window (frames received back to back),
    // not over `wall`: `wall` includes the phone's first-frame setup delay, which
    // would understate the steady-state rate.
    let mbit_per_second = (network_bytes as f64 * 8.0 / span_secs) / 1_000_000.0;
    let mean_frame_bytes = mean(&frame_bytes.iter().map(|&b| b as f64).collect::<Vec<_>>());

    sort_percentiles(&mut decode_ms);
    sort_percentiles(&mut age_ms);
    let decode_p50 = percentile(&decode_ms, 0.50);
    let decode_p95 = percentile(&decode_ms, 0.95);
    let decode_mean = mean(&decode_ms);
    let decode_max = decode_ms.last().copied().unwrap_or(0.0);
    let age_p50 = percentile(&age_ms, 0.50);
    let age_p95 = percentile(&age_ms, 0.95);

    println!(
        "frames:    {processed} processed, {network_frames} received ({} dropped), \
         {decode_errors} decode errors, {bad_frames} bad frames, {reconnects} reconnects",
        network_frames.saturating_sub(processed + decode_errors)
    );
    println!(
        "resolution: {}x{} (decoded) / {}x{} (handshake)",
        decoded_size.0, decoded_size.1, handshake.width, handshake.height
    );
    if decoded_size != (handshake.width, handshake.height) {
        println!("WARNING:    decoded size differs from the handshake size");
    }
    println!(
        "fps:       {fps:.1}  ({processed} frames over {:.2} s, wall {:.2} s)",
        span.as_secs_f64(),
        wall.as_secs_f64()
    );
    println!(
        "bitrate:   {mbit_per_second:.2} Mbit/s  ({:.2} MiB over {:.2} s streaming, avg frame {:.1} KiB)",
        network_bytes as f64 / (1024.0 * 1024.0),
        span.as_secs_f64(),
        mean_frame_bytes / 1024.0
    );
    println!(
        "decode ms: p50 {decode_p50:.2}   p95 {decode_p95:.2}   mean {decode_mean:.2}   max {decode_max:.2}"
    );
    println!(
        "frame age: p50 {age_p50:.2} ms   p95 {age_p95:.2} ms   (receive -> decode start, i.e. queue delay)"
    );
    if saved > 0 {
        println!("saved:     {saved} PNG frames");
    }

    let met_quota = args.frames == 0 || processed >= args.frames;
    if met_quota {
        println!("result:    OK — measured {processed} frames");
        Ok(0)
    } else {
        println!(
            "result:    PARTIAL — {processed}/{} requested frames before the stream ended",
            args.frames
        );
        Ok(2)
    }
}

// ---------------------------------------------------------------------------
// Handshake / battery
// ---------------------------------------------------------------------------

/// Wait for the phone handshake, tolerating up to [`HANDSHAKE_TIMEOUT`].
fn wait_for_handshake(
    client: &mut VideoClient,
    since: Instant,
) -> Result<(Handshake, Duration), String> {
    let mut last_lost: Option<String> = None;
    while since.elapsed() < HANDSHAKE_TIMEOUT {
        match client.events().recv_timeout(Duration::from_millis(100)) {
            Ok(Event::Connected(handshake)) => return Ok((handshake, since.elapsed())),
            Ok(Event::Lost(reason)) => last_lost = Some(reason),
            Ok(Event::Stopped) => {
                return Err(match last_lost {
                    Some(reason) => format!("connection failed: {reason}"),
                    None => "connection closed before the handshake".to_string(),
                });
            }
            Ok(Event::Connecting { .. }) => {}
            Err(_) => {}
        }
    }
    Err(format!(
        "no handshake within {} s",
        HANDSHAKE_TIMEOUT.as_secs()
    ))
}

/// One-shot `GET /battery` query (the poller spawns its own socket).
fn poll_battery(host: &str, port: u16) -> Option<u8> {
    let poller = dcam_proto::BatteryPoller::spawn(host.to_string(), port, Duration::from_secs(30));
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Some(percent) = poller.poll() {
            return Some(percent);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

// ---------------------------------------------------------------------------
// Controls / PNG
// ---------------------------------------------------------------------------

fn parse_ctl(name: &str) -> Result<Ctl, String> {
    Ok(match name.trim().to_ascii_lowercase().as_str() {
        "exposure-lock-off" | "exp-lock-off" => Ctl::ExposureLockOff,
        "exposure-lock-on" | "exp-lock-on" => Ctl::ExposureLockOn,
        "zoom-in" | "zoomin" => Ctl::ZoomIn,
        "zoom-out" | "zoomout" => Ctl::ZoomOut,
        "auto-focus" | "autofocus" | "af" => Ctl::AutoFocus,
        "led" => Ctl::Led,
        "hflip" | "h-flip" => Ctl::HorizontalFlip,
        "vflip" | "v-flip" => Ctl::VerticalFlip,
        other => {
            return Err(format!(
                "unknown --ctl {other:?}; supported: zoom-in, zoom-out, af, led, \
                 hflip, vflip, exp-lock-on, exp-lock-off (white balance: use --wb)"
            ));
        }
    })
}

fn save_png(decoder: &JpegDecoder, width: u32, height: u32, path: &Path) -> Result<(), String> {
    let expected = width as usize * height as usize * 4;
    let rgba = decoder.rgba();
    if rgba.len() < expected {
        return Err(format!(
            "decoder RGBA buffer too small for {width}x{height}: {} < {expected}",
            rgba.len()
        ));
    }
    let image = image::RgbaImage::from_raw(width, height, rgba[..expected].to_vec())
        .ok_or_else(|| format!("invalid frame dimensions {width}x{height}"))?;
    image
        .save(path)
        .map_err(|e| format!("cannot save {}: {e}", path.display()))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Small math helpers
// ---------------------------------------------------------------------------

fn sort_percentiles(values: &mut [f64]) {
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
}

fn percentile(sorted: &[f64], fraction: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let index = (((sorted.len() - 1) as f64) * fraction).round() as usize;
    sorted[index.min(sorted.len() - 1)]
}

fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        0.0
    } else {
        values.iter().sum::<f64>() / values.len() as f64
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------
// Reconnect-stress mode
// ---------------------------------------------------------------------------

/// One client session (between a `Connected` and the next `Lost`).
struct StressEpisode {
    index: u64,
    handshake: (u32, u32),
    connected_at: Instant,
    first_frame_at: Option<Instant>,
    frames: u64,
    lost_at: Option<Instant>,
    lost_reason: Option<String>,
    recovery: Option<Duration>,
    prev_frame_at: Option<Instant>,
    stalls: u64,
}

impl StressEpisode {
    fn new(index: u64, handshake: (u32, u32)) -> Self {
        Self {
            index,
            handshake,
            connected_at: Instant::now(),
            first_frame_at: None,
            frames: 0,
            lost_at: None,
            lost_reason: None,
            recovery: None,
            prev_frame_at: None,
            stalls: 0,
        }
    }
}

/// `--reconnect-stress`: run the real `dcam_proto::VideoClient` (retry enabled)
/// against a mock phone whose `--fault-plan` injects RST drops, stalls, slow
/// handshakes and garbage frames, and report one line per client session plus
/// per-break recovery times.
fn run_reconnect_stress(args: &Args) -> Result<i32, String> {
    println!("probe: reconnect-stress mode (dcam-proto VideoClient, retry=true)");
    println!(
        "target:    {}:{}   request: {}x{}   total frames: {}   max reconnects: {}",
        args.host, args.port, args.width, args.height, args.frames, args.max_reconnects
    );
    println!(
        "timeouts:  read {} ms, connect 3 s   deadline {} s   stall threshold {} ms",
        args.read_timeout_ms, args.deadline_secs, args.stall_threshold_ms
    );
    println!("faults injected by mock-phone, for example:");
    println!(
        "  mock-phone --fps 30 --fault-plan \
         \"drop:30,drop:20,stall:15:900+drop:60,garbage:8+drop:60,none\""
    );
    println!();

    let config = StreamConfig {
        host: args.host.clone(),
        port: args.port,
        width: args.width,
        height: args.height,
        connect_timeout: Duration::from_secs(3),
        handshake_timeout: HANDSHAKE_TIMEOUT,
        read_timeout: Duration::from_millis(args.read_timeout_ms.max(1)),
        retry: true,
        transport: dcam_proto::Transport::Tcp,
    };
    let mut client = VideoClient::spawn(config);
    let events = client.take_events();
    let frames_slot = client.frames().clone();
    let stats = client.stats().clone();
    let frames_at_start = stats.frames.load(Ordering::Relaxed);
    let bytes_at_start = stats.bytes.load(Ordering::Relaxed);

    let started = Instant::now();
    let deadline = started + Duration::from_secs(args.deadline_secs.max(1));
    let stall_threshold = Duration::from_millis(args.stall_threshold_ms.max(1));

    let mut decoder = JpegDecoder::new();
    let mut episodes: Vec<StressEpisode> = Vec::new();
    let mut current: Option<usize> = None;
    let mut seen_version = 0u64;
    let mut total_frames = 0u64;
    let mut decode_errors = 0u64;
    let mut seq_resets = 0u64;
    let mut last_seq: Option<u64> = None;
    let mut stalls: Vec<(u64, u64, Duration)> = Vec::new();
    let mut last_activity = Instant::now();
    let mut client_died: Option<String> = None;
    let mut stop_reason = "deadline reached";
    let mut connect_attempts = 0u64;
    let mut lost_before_session = 0u64;

    loop {
        // 1. Drain client lifecycle events.
        loop {
            match events.try_recv() {
                Ok(Event::Connecting { attempt, target }) => {
                    connect_attempts += 1;
                    println!(
                        "[{}] connecting (attempt {attempt}) -> {target}",
                        elapsed_tag(started)
                    );
                }
                Ok(Event::Connected(handshake)) => {
                    let index = episodes.len() as u64 + 1;
                    println!(
                        "[{}] episode {index}: connected {}x{}",
                        elapsed_tag(started),
                        handshake.width,
                        handshake.height
                    );
                    episodes.push(StressEpisode::new(
                        index,
                        (handshake.width, handshake.height),
                    ));
                    current = Some(episodes.len() - 1);
                }
                Ok(Event::Lost(reason)) => {
                    if let Some(index) = current {
                        let episode = &mut episodes[index];
                        episode.lost_at = Some(Instant::now());
                        episode.lost_reason = Some(reason.clone());
                        println!(
                            "[{}] episode {}: lost after {} frames: {reason}",
                            elapsed_tag(started),
                            episode.index,
                            episode.frames
                        );
                    } else {
                        lost_before_session += 1;
                        println!(
                            "[{}] lost before a session was established: {reason}",
                            elapsed_tag(started)
                        );
                    }
                }
                Ok(Event::Stopped) => {
                    client_died = Some(
                        "reader thread stopped (should not happen with retry=true)".to_string(),
                    );
                    break;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    client_died =
                        Some("event channel closed (reader thread panicked?)".to_string());
                    break;
                }
            }
        }
        if client_died.is_some() {
            break;
        }

        // 2. Consume frames from the latest-frame slot.
        if let Some((version, frame)) =
            frames_slot.take_newer(seen_version, Duration::from_millis(20))
        {
            seen_version = version;
            let now = Instant::now();
            last_activity = now;
            total_frames += 1;

            let mut first_frame_episode = None;
            if let Some(index) = current {
                let episode = &mut episodes[index];
                episode.frames += 1;
                if episode.first_frame_at.is_none() {
                    episode.first_frame_at = Some(now);
                    first_frame_episode = Some(index);
                }
                if let Some(previous) = episode.prev_frame_at {
                    let gap = now.duration_since(previous);
                    if gap > stall_threshold {
                        episode.stalls += 1;
                        stalls.push((episode.index, episode.frames, gap));
                        println!(
                            "[{}] episode {}: frame gap {} ms after {} frames (stall survived, no reconnect)",
                            elapsed_tag(started),
                            episode.index,
                            gap.as_millis(),
                            episode.frames
                        );
                    }
                }
                episode.prev_frame_at = Some(now);
            }

            if let Some(index) = first_frame_episode {
                let episode = &episodes[index];
                let time_to_first = episode
                    .first_frame_at
                    .map(|t| t.duration_since(episode.connected_at))
                    .unwrap_or_default();
                println!(
                    "[{}] episode {}: streaming (first frame {} ms after connect)",
                    elapsed_tag(started),
                    episode.index,
                    time_to_first.as_millis()
                );
                if index > 0 {
                    if let Some(lost_at) = episodes[index - 1].lost_at {
                        let recovery = now.duration_since(lost_at);
                        episodes[index - 1].recovery = Some(recovery);
                        println!(
                            "[{}] recovery after episode {}: {:.1} ms from loss to first frame",
                            elapsed_tag(started),
                            episodes[index - 1].index,
                            recovery.as_secs_f64() * 1000.0
                        );
                    }
                }
            }

            if let Some(previous_seq) = last_seq {
                if frame.seq <= previous_seq {
                    seq_resets += 1;
                }
            }
            last_seq = Some(frame.seq);

            if let Err(error) = decoder.decode(&frame.data) {
                decode_errors += 1;
                if decode_errors <= 10 {
                    println!(
                        "[{}] decode error #{decode_errors} skipped: {error}",
                        elapsed_tag(started)
                    );
                }
            }
        }

        // 3. Completion / failure checks.
        let reconnects = episodes
            .iter()
            .filter(|episode| episode.lost_at.is_some())
            .count() as u64;
        if total_frames >= args.frames && reconnects >= 1 {
            stop_reason = "frame target reached";
            break;
        }
        if reconnects >= args.max_reconnects {
            stop_reason = "max reconnects reached before the frame target";
            break;
        }
        if Instant::now() >= deadline {
            stop_reason = "deadline reached";
            break;
        }
        if last_activity.elapsed() > Duration::from_secs(5) {
            stop_reason = "stuck: no frame for 5 s (possible deadlock)";
            break;
        }
    }

    let wall = started.elapsed();
    let network_frames = stats
        .frames
        .load(Ordering::Relaxed)
        .saturating_sub(frames_at_start);
    let network_bytes = stats
        .bytes
        .load(Ordering::Relaxed)
        .saturating_sub(bytes_at_start);
    let bad_frames = stats.bad_frames.load(Ordering::Relaxed);
    client.stop();

    // 4. Report.
    println!();
    println!("--- reconnect-stress report --------------------------------------");
    for episode in &episodes {
        let state = match (&episode.lost_reason, episode.recovery) {
            (Some(reason), Some(recovery)) => format!(
                "lost: {reason} -> recovered in {:.1} ms",
                recovery.as_secs_f64() * 1000.0
            ),
            (Some(reason), None) => format!("lost: {reason} -> NO RECOVERY"),
            (None, _) => "still streaming at end of run".to_string(),
        };
        println!(
            "episode {:>2}: {:>4}x{:<4} {:>4} frames   first frame {:>5} ms after connect   {}{}",
            episode.index,
            episode.handshake.0,
            episode.handshake.1,
            episode.frames,
            episode
                .first_frame_at
                .map(|t| t.duration_since(episode.connected_at).as_millis())
                .unwrap_or(0),
            state,
            if episode.stalls > 0 {
                format!(", {} stall(s)", episode.stalls)
            } else {
                String::new()
            }
        );
    }
    for (index, frames_before, gap) in &stalls {
        println!(
            "stall: episode {index}, {:.1} ms frame gap after {frames_before} frames (no reconnect)",
            gap.as_secs_f64() * 1000.0
        );
    }
    let lost_episodes = episodes
        .iter()
        .filter(|episode| episode.lost_at.is_some())
        .count() as u64;
    let max_recovery = episodes
        .iter()
        .filter_map(|episode| episode.recovery)
        .max()
        .unwrap_or_default();
    println!(
        "reconnects: {lost_episodes} session break(s), pre-session losses: {lost_before_session}, \
         connect attempts: {connect_attempts}"
    );
    println!(
        "frames:     {total_frames}   decode errors: {decode_errors}   stalls: {}   seq resets: {seq_resets}",
        stalls.len()
    );
    println!(
        "network:    {network_frames} frames, {:.2} MiB, bad_frames {bad_frames}",
        network_bytes as f64 / (1024.0 * 1024.0)
    );
    println!(
        "wall:       {:.2} s   (stop: {stop_reason})",
        wall.as_secs_f64()
    );

    let died = client_died.is_some();
    let stuck = stop_reason.starts_with("stuck");
    let no_recovery = episodes.iter().skip(1).any(|episode| episode.frames == 0);
    let recovered = !died && total_frames > 0 && lost_episodes >= 1 && !no_recovery && !stuck;

    if died {
        println!(
            "panic/deadlock: FAILED — {}",
            client_died.as_deref().unwrap_or("unknown")
        );
    } else if stuck {
        println!("panic/deadlock: possible deadlock — no frames for 5 s");
    } else if decode_errors > 0 {
        println!(
            "panic/deadlock: none observed; {decode_errors} corrupt frame(s) were logged and skipped"
        );
    } else {
        println!("panic/deadlock: none observed");
    }

    if !died && total_frames >= args.frames && lost_episodes == 0 {
        println!(
            "result:     NO FAULTS OBSERVED — reached the frame target with 0 reconnects; \
             start mock-phone with --fault-plan to exercise recovery"
        );
        return Ok(2);
    }
    if recovered && total_frames >= args.frames {
        println!(
            "result:     OK — client recovered after {lost_episodes} break(s), \
             max loss-to-frame recovery {:.1} ms, no panic/deadlock",
            max_recovery.as_secs_f64() * 1000.0
        );
        Ok(0)
    } else if died || total_frames == 0 {
        println!(
            "result:     FAILED — client never recovered ({total_frames} frames, \
             {lost_episodes} session break(s), {lost_before_session} pre-session losses \
             after {connect_attempts} connect attempts)"
        );
        Ok(1)
    } else {
        println!(
            "result:     PARTIAL — {total_frames}/{} frames, {lost_episodes} break(s), \
             stop: {stop_reason}",
            args.frames
        );
        Ok(2)
    }
}

fn elapsed_tag(start: Instant) -> String {
    format!("+{:7.3}s", start.elapsed().as_secs_f64())
}

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Args {
    host: String,
    port: u16,
    width: u32,
    height: u32,
    frames: u64,
    out: Option<PathBuf>,
    save_dir: Option<PathBuf>,
    ctls: Vec<String>,
    wb: Option<String>,
    battery: bool,
    reconnect_stress: bool,
    read_timeout_ms: u64,
    max_reconnects: u64,
    deadline_secs: u64,
    stall_threshold_ms: u64,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            host: DEFAULT_HOST.to_string(),
            port: protocol::DEFAULT_PORT,
            width: 1280,
            height: 720,
            frames: DEFAULT_FRAMES,
            out: None,
            save_dir: None,
            ctls: Vec::new(),
            wb: None,
            battery: false,
            reconnect_stress: false,
            read_timeout_ms: 100,
            max_reconnects: 6,
            deadline_secs: 30,
            stall_threshold_ms: 400,
        }
    }
}

impl Args {
    /// `Ok(None)` means `--help` was requested.
    fn parse(mut argv: impl Iterator<Item = String>) -> Result<Option<Self>, String> {
        let mut args = Args::default();
        while let Some(arg) = argv.next() {
            match arg.as_str() {
                "-h" | "--help" => return Ok(None),
                "--host" => args.host = next_value(&mut argv, "--host")?,
                "--port" => args.port = parse_value(&mut argv, "--port")?,
                "--width" => args.width = parse_value(&mut argv, "--width")?,
                "--height" => args.height = parse_value(&mut argv, "--height")?,
                "--frames" => args.frames = parse_value(&mut argv, "--frames")?,
                "--out" => args.out = Some(PathBuf::from(next_value(&mut argv, "--out")?)),
                "--save-dir" => {
                    args.save_dir = Some(PathBuf::from(next_value(&mut argv, "--save-dir")?))
                }
                "--ctl" => {
                    let value = next_value(&mut argv, "--ctl")?;
                    // Validate now so a typo fails before we connect.
                    parse_ctl(&value)?;
                    args.ctls.push(value);
                }
                "--wb" => args.wb = Some(next_value(&mut argv, "--wb")?),
                "--battery" => args.battery = true,
                "--reconnect-stress" => args.reconnect_stress = true,
                "--read-timeout-ms" => {
                    args.read_timeout_ms = parse_value(&mut argv, "--read-timeout-ms")?
                }
                "--max-reconnects" => {
                    args.max_reconnects = parse_value(&mut argv, "--max-reconnects")?
                }
                "--deadline-secs" => {
                    args.deadline_secs = parse_value(&mut argv, "--deadline-secs")?
                }
                "--stall-threshold-ms" => {
                    args.stall_threshold_ms = parse_value(&mut argv, "--stall-threshold-ms")?
                }
                other => return Err(format!("unknown argument {other:?} (try --help)")),
            }
        }
        if args.host.is_empty() {
            return Err("--host must not be empty".to_string());
        }
        for (flag, value) in [("--width", args.width), ("--height", args.height)] {
            if !(16..=8192).contains(&value) {
                return Err(format!("{flag} must be in 16..=8192"));
            }
        }
        if args.read_timeout_ms == 0 {
            return Err("--read-timeout-ms must be > 0".to_string());
        }
        if args.deadline_secs == 0 {
            return Err("--deadline-secs must be > 0".to_string());
        }
        Ok(Some(args))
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
        "probe — measure a DroidCam (or mock-phone) MJPEG stream

USAGE:
    probe [OPTIONS]

OPTIONS:
    --host <HOST>       phone address (default 127.0.0.1)
    --port <PORT>       TCP port (default 4747)
    --width <W>         requested stream width, 16..=8192 (default 1280)
    --height <H>        requested stream height, 16..=8192 (default 720)
    --frames <N>        frames to measure, 0 = until the stream stalls (default 120)
    --out <PATH>        write the last decoded frame as a PNG
    --save-dir <DIR>    write every decoded frame as <DIR>/frame_NNNNNN.png
    --ctl <CMD>         send a camera control before measuring (repeatable):
                        zoom-in, zoom-out, af, led, hflip, vflip,
                        exp-lock-on, exp-lock-off
    --wb <VALUE>        send white balance (auto, incandescent, fluorescent,
                        daylight, cloudy-daylight, shade, twilight, ...)
    --battery           query GET /battery and report the percentage
    --read-timeout-ms <MS>  stream read timeout (default 100; also bounds the
                        handshake wait and control-command latency)
    -h, --help          print this help

STRESS MODE:
    --reconnect-stress  run the real dcam-proto client (retry enabled) against
                        a mock-phone configured with --fault-plan, then report
                        one line per session, per-break recovery times, stall
                        observations, decode errors and seq resets
    --max-reconnects <N>  stop after N observed reconnects (default 6)
    --deadline-secs <N>   overall stress-run deadline (default 30)
    --stall-threshold-ms <MS>  frame gap counted as an observed stall (default 400)

    Example (two terminals):
      mock-phone --fps 30 --fault-plan \"drop:30,drop:20,stall:15:900+drop:60,garbage:8+drop:60,none\"
      probe --reconnect-stress --frames 220

EXIT CODES:
    0  measured the requested number of frames
    1  no connection, or no frames decoded
    2  stream stalled / ended before the requested frame count, or a stress run
       ended without reaching its target (no faults observed also exits 2)"
    );
}
