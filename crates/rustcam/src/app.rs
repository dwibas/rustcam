//! The RustCam desktop window (egui/eframe).
//!
//! Layout: connection bar on top, live stats + virtual-camera + camera controls
//! on the left, the video preview filling the rest. Everything the UI does is
//! non-blocking except registry writes and the `adb` call, which runs on a
//! helper thread.

use std::collections::VecDeque;
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

use dcam_proto::{
    BatteryPoller, Ctl, Event, StreamConfig, Transport, RESOLUTIONS, WHITE_BALANCE_VALUES,
};
use eframe::egui;

use crate::cli::Startup;
use crate::instance::ShowSignal;
use crate::pipeline::{Pipeline, PreviewFrame};
use crate::reg;
use crate::settings::Settings;
use crate::tray::{AppTray, TrayAction};
use crate::usb;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConnState {
    Idle,
    Connecting,
    Live,
    Retrying,
}

impl ConnState {
    fn label(self) -> &'static str {
        match self {
            ConnState::Idle => "Idle",
            ConnState::Connecting => "Connecting",
            ConnState::Live => "Live",
            ConnState::Retrying => "Retrying",
        }
    }

    fn color(self) -> egui::Color32 {
        match self {
            ConnState::Idle => MUTED,
            ConnState::Connecting => WARN,
            ConnState::Live => LIVE,
            ConnState::Retrying => DANGER,
        }
    }
}

struct Session {
    /// Linux only: spawned `rustcam-v4l2` pump. Declared first so it drops
    /// (and stops the daemon) *before* the pipeline's shm producer on
    /// disconnect/exit: the daemon's consumer then decrements the reader
    /// count, letting the producer unlink the channel cleanly.
    #[allow(dead_code)]
    vcam_child: crate::vcam::VcamChild,
    pipeline: Pipeline,
    battery: Option<BatteryPoller>,
    recycle: Sender<Vec<u8>>,
    started: Instant,
    usb: bool,
    port: u16,
    /// True when *we* created the adb forward, so only then may we remove it.
    adb_forward: bool,
}

pub struct RustCamApp {
    settings: Settings,
    /// egui context cloned at construction, so worker threads can wake the GUI.
    ui_ctx: egui::Context,

    // connection form
    host_text: String,
    port_text: String,
    res_index: usize,

    session: Option<Session>,
    conn: ConnState,
    status: String,
    error: Option<(String, Instant)>,

    // preview texture
    texture: Option<egui::TextureHandle>,
    tex_size: (u32, u32),

    // rolling stats
    fps: f32,
    mbps: f32,
    dropped: u64,
    battery: Option<u8>,
    age_ms: f32,
    decode_ms: f32,
    frame_seq: u64,
    win_start: Instant,
    last_frames: u64,
    last_bytes: u64,
    last_stats_log: Instant,
    /// Rolling bitrate samples (Mbit/s) for the sparkline; newest at the back.
    bitrate_hist: VecDeque<f32>,

    // virtual camera registration
    vcam_registered: bool,
    vcam_message: Option<(String, Instant)>,
    adb_task: Option<std::sync::mpsc::Receiver<Result<String, String>>>,
    /// Runtime override from `--no-vcam`; deliberately never persisted.
    no_vcam: bool,

    // camera controls
    led_on: bool,
    exposure_locked: bool,
    zoom_level: i32,
    wb_index: usize,

    /// Set by `--exit-after`, used by the automated end-to-end test.
    exit_deadline: Option<Instant>,

    // tray / window lifecycle
    tray: Option<AppTray>,
    show_signal: Option<ShowSignal>,
    hidden_to_tray: bool,
    quitting: bool,
}

impl RustCamApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        startup: Startup,
        show_signal: Option<ShowSignal>,
    ) -> Self {
        style(&cc.egui_ctx);
        let mut settings = Settings::load();
        if let Some(host) = &startup.host {
            settings.host = host.clone();
        }
        if let Some(port) = startup.port {
            settings.port = port;
        }
        if let (Some(w), Some(h)) = (startup.width, startup.height) {
            settings.width = w;
            settings.height = h;
        }
        if startup.no_vcam {
            // Runtime-only: do not write this into settings.ini, otherwise a
            // scripting run would silently disable the camera for ever.
            crate::logln!("--no-vcam: virtual camera publishing suppressed for this run");
        }
        let res_index = RESOLUTIONS
            .iter()
            .position(|(w, h, _)| *w == settings.width && *h == settings.height)
            .unwrap_or(3);
        let tray = match AppTray::new(settings.close_to_tray) {
            Ok(tray) => {
                crate::logln!(
                    "tray icon created (close_to_tray={})",
                    settings.close_to_tray
                );
                Some(tray)
            }
            Err(e) => {
                crate::logln!("tray icon unavailable: {e}");
                None
            }
        };
        let mut app = Self {
            ui_ctx: cc.egui_ctx.clone(),
            host_text: settings.host.clone(),
            port_text: settings.port.to_string(),
            res_index,
            wb_index: settings.wb_index,
            vcam_registered: reg::is_registered(),
            no_vcam: startup.no_vcam,
            settings,
            session: None,
            conn: ConnState::Idle,
            status: "Ready. Enter your phone's IP and press Connect.".into(),
            error: None,
            texture: None,
            tex_size: (0, 0),
            fps: 0.0,
            mbps: 0.0,
            dropped: 0,
            battery: None,
            age_ms: 0.0,
            decode_ms: 0.0,
            frame_seq: 0,
            win_start: Instant::now(),
            last_frames: 0,
            last_bytes: 0,
            last_stats_log: Instant::now(),
            bitrate_hist: VecDeque::with_capacity(BITRATE_HISTORY),
            vcam_message: None,
            adb_task: None,
            tray,
            show_signal,
            hidden_to_tray: false,
            quitting: false,
            led_on: false,
            exposure_locked: false,
            zoom_level: 0,
            exit_deadline: startup
                .exit_after
                .map(|secs| Instant::now() + Duration::from_secs(secs)),
        };
        if startup.usb {
            app.connect_usb();
        } else if startup.autoconnect {
            app.connect();
        }
        app
    }

    fn parse_port(&self) -> u16 {
        self.port_text
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|p| *p > 0)
            .unwrap_or(dcam_proto::DEFAULT_PORT)
    }

    fn connect(&mut self) {
        self.connect_via(Transport::Tcp, false);
    }

    /// `owns_adb_forward` is true only when this app just created the adb
    /// tunnel, so disconnecting removes just our own forward.
    fn connect_via(&mut self, transport: Transport, owns_adb_forward: bool) {
        self.error = None;
        let usb = transport == Transport::IosUsb;
        let host = if usb {
            "usb".to_string()
        } else {
            self.host_text.trim().to_string()
        };
        if host.is_empty() {
            self.error = Some(("Enter the phone IP (or use USB)".into(), Instant::now()));
            return;
        }
        let (w, h, _) = RESOLUTIONS[self.res_index];
        let port = self.parse_port();
        let cfg = StreamConfig {
            host: host.clone(),
            port,
            width: w,
            height: h,
            transport,
            ..Default::default()
        };

        self.settings.host = self.host_text.trim().to_string();
        self.settings.port = port;
        self.settings.width = w;
        self.settings.height = h;
        let _ = self.settings.save();

        let target = cfg.target();
        let publish_shm = self.settings.vcam && !self.no_vcam;
        let pipeline = Pipeline::start(cfg, publish_shm);
        pipeline
            .flip
            .set(self.settings.flip_h, self.settings.flip_v);
        // Repaint on frame arrival rather than polling: this keeps the GUI at
        // the stream's framerate instead of the display's refresh rate.
        {
            let ctx = self.ui_ctx.clone();
            pipeline.set_wake(Some(Box::new(move || ctx.request_repaint())));
        }
        let recycle = pipeline.recycle();
        // Battery polling needs an IP socket; over iOS USB the phone is only
        // reachable through the tunnel, so skip it.
        let battery = if usb {
            None
        } else {
            Some(BatteryPoller::spawn(
                host.clone(),
                port,
                Duration::from_secs(30),
            ))
        };

        // Linux: feed the v4l2loopback device via the sibling daemon while
        // streaming. On Windows the DirectShow DLL reads the same channel
        // in-process, so there is nothing to spawn.
        let vcam_child = if publish_shm {
            crate::vcam::spawn_daemon()
        } else {
            crate::vcam::VcamChild::none()
        };
        self.session = Some(Session {
            pipeline,
            battery,
            recycle,
            started: Instant::now(),
            usb,
            port,
            adb_forward: owns_adb_forward,
            vcam_child,
        });
        self.conn = ConnState::Connecting;
        self.status = if usb {
            format!("Connecting over USB (usbmux, phone:{port}) ...")
        } else {
            format!("Connecting to {host}:{port} ...")
        };
        crate::logln!(
            "connect {} {}x{} vcam={} transport={:?}",
            target,
            w,
            h,
            publish_shm,
            transport
        );
        self.win_start = Instant::now();
        self.last_frames = 0;
        self.last_bytes = 0;
        self.fps = 0.0;
        self.mbps = 0.0;
        self.bitrate_hist.clear();
        self.texture = None;
        self.tex_size = (0, 0);
    }

    fn disconnect(&mut self) {
        if let Some(mut s) = self.session.take() {
            s.pipeline.stop();
            if let Some(mut b) = s.battery.take() {
                b.stop();
            }
            if s.adb_forward {
                usb::remove_forward(s.port);
            }
        }
        self.conn = ConnState::Idle;
        self.status = "Disconnected.".into();
        self.fps = 0.0;
        self.mbps = 0.0;
        self.dropped = 0;
        self.bitrate_hist.clear();
        // Release the preview texture with the stream.
        self.texture = None;
        self.tex_size = (0, 0);
        crate::logln!("disconnected");
    }

    /// USB button: iOS goes through Apple's usbmux tunnel, Android through
    /// `adb forward` + localhost. Both end up speaking the same protocol.
    fn connect_usb(&mut self) {
        if self.session.is_some() {
            self.disconnect();
        }
        self.error = None;
        if dcam_proto::usb::available() {
            crate::logln!("usb: usbmux service found, using iOS tunnel");
            self.connect_via(Transport::IosUsb, false);
            return;
        }
        let port = self.parse_port();
        let (tx, rx) = mpsc::channel();
        self.adb_task = Some(rx);
        self.status = "Bringing up adb forward ...".into();
        std::thread::Builder::new()
            .name("rustcam-adb".into())
            .spawn(move || {
                let result = usb::forward(port);
                let _ = tx.send(result);
            })
            .ok();
    }

    fn poll_adb(&mut self) {
        let Some(rx) = &self.adb_task else { return };
        match rx.try_recv() {
            Ok(Ok(msg)) => {
                self.adb_task = None;
                crate::logln!("adb: {msg}");
                self.host_text = "127.0.0.1".into();
                self.status = msg;
                // We created this forward, so disconnect() may remove it.
                self.connect_via(Transport::Tcp, true);
            }
            Ok(Err(e)) => {
                self.adb_task = None;
                crate::logln!("adb failed: {e}");
                self.error = Some((e, Instant::now()));
                self.status = "USB setup failed.".into();
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.adb_task = None;
            }
        }
    }

    /// Hide the window to the notification area (or minimise if no tray).
    fn hide_to_tray(&mut self, ctx: &egui::Context) {
        if self.tray.is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            self.hidden_to_tray = true;
            // Also stop producing preview frames and release the GPU texture:
            // the virtual camera path keeps running, which is what matters here.
            if let Some(s) = &self.session {
                s.pipeline.set_preview_wanted(false);
            }
            self.texture = None;
            self.tex_size = (0, 0);
            crate::logln!("window hidden to tray (preview paused, GPU texture released)");
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            crate::logln!("window minimised (no tray icon available)");
        }
    }

    /// Restore and focus the window.
    fn show_window(&mut self, ctx: &egui::Context) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        if let Some(s) = &self.session {
            s.pipeline.set_preview_wanted(true);
        }
        if self.hidden_to_tray {
            crate::logln!("window restored from tray");
        }
        self.hidden_to_tray = false;
    }

    /// Drain tray icon/menu events and the second-instance wake signal.
    fn poll_tray(&mut self, ctx: &egui::Context) {
        let actions = self.tray.as_ref().map(|t| t.poll()).unwrap_or_default();
        for action in actions {
            match action {
                TrayAction::Show => self.show_window(ctx),
                TrayAction::SetCloseToTray(enabled) => {
                    self.settings.close_to_tray = enabled;
                    let _ = self.settings.save();
                    crate::logln!("close-to-tray: {enabled}");
                }
                TrayAction::Quit => {
                    self.quitting = true;
                    crate::logln!("quit requested from tray");
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }

        let wake = self
            .show_signal
            .as_ref()
            .map(|signal| signal.requested())
            .unwrap_or(false);
        if wake {
            crate::logln!("another launch asked us to show the window");
            self.show_window(ctx);
        }
    }

    fn drain_events(&mut self) {
        let mut tooltip: Option<String> = None;
        let Some(s) = &mut self.session else { return };
        while let Ok(ev) = s.pipeline.events.try_recv() {
            match ev {
                Event::Connecting { attempt, target } => {
                    self.conn = if attempt == 0 {
                        ConnState::Connecting
                    } else {
                        ConnState::Retrying
                    };
                    self.status = format!("Connecting to {target} (attempt {}) ...", attempt + 1);
                    tooltip = Some("RustCam - connecting".to_string());
                }
                Event::Connected(hs) => {
                    self.conn = ConnState::Live;
                    self.status = if s.usb {
                        format!("Streaming {}x{} over USB", hs.width, hs.height)
                    } else {
                        format!(
                            "Streaming {}x{} from {}:{}",
                            hs.width, hs.height, self.host_text, self.port_text
                        )
                    };
                    tooltip = Some(format!("RustCam - streaming {}x{}", hs.width, hs.height));
                    crate::logln!(
                        "connected: {}x{} handshake tail {:02x?}",
                        hs.width,
                        hs.height,
                        hs.tail()
                    );
                    // The phone may cap the requested resolution.
                    self.settings.width = hs.width;
                    self.settings.height = hs.height;
                }
                Event::Lost(e) => {
                    if self.conn != ConnState::Idle {
                        self.conn = ConnState::Retrying;
                        self.status = format!("Stream lost: {e}");
                        tooltip = Some("RustCam - reconnecting".to_string());
                        crate::logln!("stream lost: {e}");
                    }
                }
                Event::Stopped => {}
            }
        }
        if let (Some(text), Some(tray)) = (tooltip, &self.tray) {
            tray.set_tooltip(&text);
        }
    }

    fn take_preview(&mut self, ctx: &egui::Context) {
        let frame = self
            .session
            .as_mut()
            .and_then(|s| s.pipeline.preview.take());
        let Some(frame) = frame else {
            return;
        };
        self.upload(ctx, &frame);
        self.age_ms = frame.age_ms;
        self.decode_ms = frame.decode_ms;
        self.frame_seq = frame.seq;
        if let Some(s) = &self.session {
            let _ = s.recycle.send(frame.pixels);
        }
    }

    fn upload(&mut self, ctx: &egui::Context, frame: &PreviewFrame) {
        let (w, h) = (frame.width as usize, frame.height as usize);
        if w == 0 || h == 0 || frame.pixels.len() < w * h * 4 {
            return;
        }
        let image = if frame.bgra {
            // The buffer was converted in place for DirectShow (RGB32 = BGRA).
            // Swap back to RGBA while building egui's pixels, so the pipeline
            // never needs a second full-resolution copy.
            let mut pixels = Vec::with_capacity(w * h);
            for p in frame.pixels[..w * h * 4].chunks_exact(4) {
                pixels.push(egui::Color32::from_rgba_premultiplied(
                    p[2], p[1], p[0], 255,
                ));
            }
            egui::ColorImage::new([w, h], pixels)
        } else {
            egui::ColorImage::from_rgba_unmultiplied([w, h], &frame.pixels[..w * h * 4])
        };
        let options = egui::TextureOptions::LINEAR;
        match &mut self.texture {
            Some(tex) if self.tex_size == (frame.width, frame.height) => tex.set(image, options),
            _ => {
                self.texture = Some(ctx.load_texture("rustcam-preview", image, options));
                self.tex_size = (frame.width, frame.height);
            }
        }
    }

    fn update_stats(&mut self) {
        let Some(s) = &self.session else {
            self.battery = None;
            return;
        };
        if let Some(b) = s.battery.as_ref() {
            if let Some(value) = b.poll() {
                self.battery = Some(value);
            }
        }
        let st = s.pipeline.client.stats();
        let frames = st.frames.load(std::sync::atomic::Ordering::Relaxed);
        let bytes = st.bytes.load(std::sync::atomic::Ordering::Relaxed);
        let dt = self.win_start.elapsed().as_secs_f32();
        if dt >= 0.5 {
            self.fps = (frames.saturating_sub(self.last_frames)) as f32 / dt;
            self.mbps = ((bytes.saturating_sub(self.last_bytes)) as f32 * 8.0 / 1_000_000.0) / dt;
            self.last_frames = frames;
            self.last_bytes = bytes;
            self.win_start = Instant::now();
            // Feed the bitrate sparkline; bounded so it never grows.
            if self.bitrate_hist.len() == BITRATE_HISTORY {
                self.bitrate_hist.pop_front();
            }
            self.bitrate_hist.push_back(self.mbps);
            let decoded = s
                .pipeline
                .stats
                .decoded
                .load(std::sync::atomic::Ordering::Relaxed);
            self.dropped = frames.saturating_sub(decoded);
            if self.conn == ConnState::Live
                && frames == 0
                && s.started.elapsed() > Duration::from_secs(4)
            {
                self.conn = ConnState::Retrying;
            }
            // A periodic trace in the log makes "it felt laggy" reports debuggable.
            if self.last_stats_log.elapsed() >= Duration::from_secs(10) {
                self.last_stats_log = Instant::now();
                crate::logln!(
                    "stats: {:.1} fps, {:.2} Mbit/s, decode {:.2} ms, age {:.1} ms, seq {}, dropped {}, decoded {}",
                    self.fps,
                    self.mbps,
                    self.decode_ms,
                    self.age_ms,
                    self.frame_seq,
                    self.dropped,
                    decoded
                );
            }
        }
    }

    fn send_ctl(&mut self, code: Ctl, value: Option<String>) {
        if let Some(s) = &mut self.session {
            s.pipeline.control(code, value);
        }
    }

    fn register_vcam(&mut self) {
        match reg::register() {
            Ok(()) => {
                self.vcam_registered = true;
                self.vcam_message = Some((
                    "Installed. Apps that need the camera may need a restart to see it.".into(),
                    Instant::now(),
                ));
                crate::logln!("vcam registered");
            }
            Err(e) => {
                crate::logln!("vcam registration failed: {e}");
                self.vcam_message = Some((format!("Registration failed: {e}"), Instant::now()));
            }
        }
    }

    fn unregister_vcam(&mut self) {
        match reg::unregister() {
            Ok(()) => {
                self.vcam_registered = false;
                self.vcam_message = Some(("Virtual camera removed.".into(), Instant::now()));
                crate::logln!("vcam unregistered");
            }
            Err(e) => {
                crate::logln!("vcam unregister failed: {e}");
                self.vcam_message = Some((format!("Unregister failed: {e}"), Instant::now()));
            }
        }
    }

    // ---------------------------------------------------------------- UI ----
    //
    // Layout: a single-row studio shell.
    //
    //   ┌─────────────────────────────────────────────────────────┐
    //   │ top toolbar: identity · connection · transport          │
    //   ├─────────────────────────────────────────────────────────┤
    //   │                                                         │
    //   │            hero video preview (letterboxed)             │
    //   │                                                         │
    //   ├─────────────────────────────────────────────────────────┤
    //   │ error strip (only while an error is live)               │
    //   ├─────────────────────────────────────────────────────────┤
    //   │ 6 equal bento cards: fps · bitrate · session ·          │
    //   │                      camera · vcam · quick settings     │
    //   └─────────────────────────────────────────────────────────┘
    //
    // All state, protocol calls and tray behaviour come from the methods above;
    // this section only renders them.

    fn ui_top_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            // --- identity -------------------------------------------------
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("RustCam")
                            .size(19.0)
                            .strong()
                            .color(TEXT),
                    );
                    status_pill(ui, "v0.1.0", MINT);
                });
                ui.label(
                    egui::RichText::new("Live Studio • DroidCam Client")
                        .size(11.0)
                        .color(MUTED),
                );
            });

            // --- connection controls, right aligned -----------------------
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // Right-to-left order: the primary action sits furthest right.
                let live = self.session.is_some();
                if live {
                    let resp = ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new("  Stop")
                                    .size(13.0)
                                    .strong()
                                    .color(egui::Color32::WHITE),
                            )
                            .fill(STOP_FILL)
                            .stroke(egui::Stroke::new(1.0, STOP_DOT))
                            .corner_radius(egui::CornerRadius::same(6))
                            .min_size(egui::vec2(88.0, 27.0)),
                        )
                        .on_hover_text("Disconnect the phone stream.");
                    ui.painter().circle_filled(
                        egui::pos2(resp.rect.left() + 15.0, resp.rect.center().y),
                        3.4,
                        STOP_DOT,
                    );
                    if resp.clicked() {
                        self.disconnect();
                    }
                } else {
                    let resp = ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new("Connect")
                                    .size(13.0)
                                    .strong()
                                    .color(egui::Color32::WHITE),
                            )
                            .fill(EMERALD)
                            .stroke(egui::Stroke::new(1.0, MINT))
                            .corner_radius(egui::CornerRadius::same(6))
                            .min_size(egui::vec2(88.0, 27.0)),
                        )
                        .on_hover_text("Connect to the phone over Wi-Fi.");
                    if resp.clicked() {
                        self.connect();
                    }
                }

                if ui
                    .add(
                        egui::Button::new(egui::RichText::new("USB").size(12.5).color(TEXT))
                            .fill(BTN)
                            .stroke(egui::Stroke::new(1.0, BTN_STROKE))
                            .corner_radius(egui::CornerRadius::same(6))
                            .min_size(egui::vec2(52.0, 27.0)),
                    )
                    .on_hover_text(
                        "iPhone: tunnels through Apple's usbmux service (no iTunes needed beyond \
                         the driver).\nAndroid: runs adb forward and connects to 127.0.0.1.",
                    )
                    .clicked()
                {
                    self.connect_usb();
                }

                egui::ComboBox::from_id_salt("resolution")
                    .width(145.0)
                    .selected_text(RESOLUTIONS[self.res_index].2)
                    .show_ui(ui, |ui| {
                        for (i, (_, _, label)) in RESOLUTIONS.iter().enumerate() {
                            ui.selectable_value(&mut self.res_index, i, *label);
                        }
                    });

                ui.add(
                    egui::TextEdit::singleline(&mut self.port_text)
                        .desired_width(52.0)
                        .font(egui::TextStyle::Monospace),
                )
                .on_hover_text("Phone TCP port (4747 by default).");

                ui.add(
                    egui::TextEdit::singleline(&mut self.host_text)
                        .desired_width(130.0)
                        .hint_text("192.168.1.100"),
                )
                .on_hover_text("Phone IP address as shown by the DroidCam app.");

                // Connection state words sit left of the inputs in RTL order.
                ui.label(
                    egui::RichText::new(self.conn.label())
                        .size(12.0)
                        .strong()
                        .color(self.conn.color()),
                );
            });
        });
    }

    /// Six equal-width bento cards across the bottom dock.
    fn ui_dock(&mut self, ui: &mut egui::Ui) {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.columns(6, |cols| {
            self.card_framerate(&mut cols[0]);
            self.card_bitrate(&mut cols[1]);
            self.card_session(&mut cols[2]);
            self.card_controls(&mut cols[3]);
            self.card_vcam(&mut cols[4]);
            self.card_settings(&mut cols[5]);
        });
    }

    /// Card 1 — framerate gauge + JPEG decode cost against the frame budget.
    fn card_framerate(&mut self, ui: &mut egui::Ui) {
        bento_card(ui, |ui| {
            card_header(ui, "Framerate", |ui| {
                let live = self.conn == ConnState::Live;
                let (text, color) = if live {
                    ("Optimal", LIVE)
                } else {
                    (self.conn.label(), self.conn.color())
                };
                status_pill(ui, text, color);
            });
            ui.add_space(4.0);
            ui.vertical_centered(|ui| {
                radial_gauge(ui, self.fps, 60.0, "frames per second", "fps", CYAN);
            });
            ui.add_space(2.0);
            // Decode cost as a fraction of a 30 fps frame budget (33.3 ms).
            let budget = 33.3_f32;
            ui.label(
                egui::RichText::new(format!("JPEG decode: {:.2} ms", self.decode_ms))
                    .size(10.5)
                    .color(MUTED),
            );
            progress_bar(ui, self.decode_ms / budget, CYAN);
        });
    }

    /// Card 2 — headline bitrate, rolling sparkline and frame age.
    fn card_bitrate(&mut self, ui: &mut egui::Ui) {
        bento_card(ui, |ui| {
            card_header(ui, "Bitrate & Stream", |ui| {
                let (text, color) = match (&self.session, self.conn) {
                    (Some(s), ConnState::Live) if s.usb => ("USB", LIVE),
                    (Some(_), ConnState::Live) => ("Wi-Fi", LIVE),
                    (_, state) => (state.label(), state.color()),
                };
                status_pill(ui, text, color);
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.label(
                    egui::RichText::new(format!("{:.2}", self.mbps))
                        .size(20.0)
                        .strong()
                        .color(TEXT),
                );
                ui.label(egui::RichText::new("Mbps").size(10.5).color(MUTED));
            });
            ui.add_space(2.0);
            let samples: Vec<f32> = self.bitrate_hist.iter().copied().collect();
            sparkline_chart(ui, &samples, PURPLE);
            ui.add_space(2.0);
            ui.label(
                egui::RichText::new(format!("Frame age: {:.1} ms", self.age_ms))
                    .size(10.5)
                    .color(MUTED),
            );
        });
    }

    /// Card 3 — session counters, uptime and phone battery.
    fn card_session(&mut self, ui: &mut egui::Ui) {
        bento_card(ui, |ui| {
            card_header(ui, "Session", |_ui| {});
            ui.add_space(4.0);
            kv_row(ui, "Frame #", &format!("{}", self.frame_seq));
            kv_row(ui, "Dropped", &format!("{}", self.dropped));
            kv_row(
                ui,
                "Uptime",
                &self
                    .session
                    .as_ref()
                    .map(|s| format!("{:.0}s", s.started.elapsed().as_secs_f32()))
                    .unwrap_or_else(|| "-".into()),
            );
            kv_row(
                ui,
                "Battery",
                &self
                    .battery
                    .map(|b| format!("{b}%"))
                    .unwrap_or_else(|| "-".into()),
            );
            if let Some(b) = self.battery {
                progress_bar(ui, b as f32 / 100.0, if b <= 20 { DANGER } else { LIVE });
            }
        });
    }

    /// Card 4 — camera controls, disabled whenever there is no session.
    fn card_controls(&mut self, ui: &mut egui::Ui) {
        bento_card(ui, |ui| {
            card_header(ui, "Camera Controls", |_ui| {});
            ui.add_space(2.0);
            let live = self.session.is_some();
            ui.add_enabled_ui(live, |ui| {
                ui.spacing_mut().button_padding = egui::vec2(5.0, 3.0);
                ui.spacing_mut().item_spacing = egui::vec2(4.0, 5.0);
                ui.horizontal(|ui| {
                    if compact_button(ui, "Auto Focus").clicked() {
                        self.send_ctl(Ctl::AutoFocus, None);
                    }
                    if compact_button(ui, "LED").clicked() {
                        self.led_on = !self.led_on;
                        self.send_ctl(Ctl::Led, None);
                    }
                    // Toggle-style: the pill is tinted while exposure is locked.
                    let lock_fill = if self.exposure_locked { BTN_HOVER } else { BTN };
                    let resp = ui.add(
                        egui::Button::new(
                            egui::RichText::new("Exp Lock")
                                .size(10.5)
                                .color(if self.exposure_locked { MINT } else { TEXT }),
                        )
                        .fill(lock_fill)
                        .stroke(egui::Stroke::new(
                            1.0,
                            if self.exposure_locked {
                                MINT
                            } else {
                                BTN_STROKE
                            },
                        ))
                        .corner_radius(egui::CornerRadius::same(5)),
                    );
                    if resp.clicked() {
                        self.exposure_locked = !self.exposure_locked;
                        let code = if self.exposure_locked {
                            Ctl::ExposureLockOn
                        } else {
                            Ctl::ExposureLockOff
                        };
                        self.send_ctl(code, None);
                    }
                });

                // Zoom: the phone only understands relative +/- steps, so the
                // slider translates a target value into individual commands.
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Zoom").size(10.5).color(MUTED));
                    if ui
                        .add(
                            egui::Button::new(egui::RichText::new("-").size(10.5))
                                .fill(BTN)
                                .stroke(egui::Stroke::new(1.0, BTN_STROKE))
                                .corner_radius(egui::CornerRadius::same(5))
                                .min_size(egui::vec2(16.0, 16.0)),
                        )
                        .clicked()
                    {
                        self.zoom_level -= 1;
                        self.send_ctl(Ctl::ZoomOut, None);
                    }
                    ui.spacing_mut().slider_width = 62.0;
                    let mut target = self.zoom_level as f32;
                    if ui
                        .add(
                            egui::Slider::new(&mut target, -8.0..=8.0)
                                .show_value(false)
                                .trailing_fill(false),
                        )
                        .changed()
                    {
                        // Send at most a couple of steps per frame so dragging
                        // never floods the control channel.
                        let want = target.round() as i32;
                        let delta = (want - self.zoom_level).clamp(-2, 2);
                        for _ in 0..delta.abs() {
                            let code = if delta > 0 { Ctl::ZoomIn } else { Ctl::ZoomOut };
                            self.send_ctl(code, None);
                        }
                        self.zoom_level += delta;
                    }
                    if ui
                        .add(
                            egui::Button::new(egui::RichText::new("+").size(10.5))
                                .fill(BTN)
                                .stroke(egui::Stroke::new(1.0, BTN_STROKE))
                                .corner_radius(egui::CornerRadius::same(5))
                                .min_size(egui::vec2(16.0, 16.0)),
                        )
                        .clicked()
                    {
                        self.zoom_level += 1;
                        self.send_ctl(Ctl::ZoomIn, None);
                    }
                    ui.label(
                        egui::RichText::new(format!("{}", self.zoom_level))
                            .size(10.5)
                            .monospace()
                            .color(TEXT),
                    );
                });

                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("White Balance").size(10.5).color(MUTED));
                    let mut idx = self.wb_index;
                    egui::ComboBox::from_id_salt("wb")
                        .width(96.0)
                        .selected_text(
                            egui::RichText::new(WHITE_BALANCE_VALUES[self.wb_index].0).size(10.5),
                        )
                        .show_ui(ui, |ui| {
                            for (i, (label, _)) in WHITE_BALANCE_VALUES.iter().enumerate() {
                                ui.selectable_value(&mut idx, i, *label);
                            }
                        });
                    if idx != self.wb_index {
                        self.wb_index = idx;
                        self.settings.wb_index = idx;
                        self.send_ctl(
                            Ctl::WhiteBalance,
                            Some(WHITE_BALANCE_VALUES[idx].1.to_string()),
                        );
                    }
                });
            });
        });
    }

    /// Card 5 — virtual camera registration and publish state.
    fn card_vcam(&mut self, ui: &mut egui::Ui) {
        bento_card(ui, |ui| {
            card_header(ui, "Virtual Camera", |ui| {
                let (text, color) = if self.vcam_registered {
                    ("Installed", LIVE)
                } else {
                    ("None", DIM)
                };
                status_pill(ui, text, color);
            });
            ui.add_space(4.0);
            let publishing = self.session.is_some() && self.settings.vcam && !self.no_vcam;
            let (text, color) = if publishing {
                (
                    format!("Publishing to {} (Zoom/Teams/Chrome)", reg::FRIENDLY_NAME),
                    MUTED,
                )
            } else if self.no_vcam {
                ("Disabled by --no-vcam (this run)".to_string(), WARN)
            } else {
                (
                    "Stopped — start a stream to publish frames".to_string(),
                    MUTED,
                )
            };
            ui.label(egui::RichText::new(text).size(10.5).color(color));

            // Push the action button to the bottom of the card.
            let btn_label = if self.vcam_registered {
                "Remove  ›"
            } else {
                "Install  ›"
            };
            let clicked = ui
                .with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    if let Some((msg, at)) = &self.vcam_message {
                        if at.elapsed() < Duration::from_secs(12) {
                            ui.label(egui::RichText::new(msg).size(9.5).color(WARN));
                        }
                    }
                    compact_button(ui, btn_label).clicked()
                })
                .inner;
            if clicked {
                if self.vcam_registered {
                    self.unregister_vcam();
                } else {
                    self.register_vcam();
                }
            }
        });
    }

    /// Card 6 — the persisted toggles plus the tray escape hatch.
    fn card_settings(&mut self, ui: &mut egui::Ui) {
        bento_card(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            card_header(ui, "Quick Settings", |_ui| {});

            ui.horizontal(|ui| {
                // Short label: the full sentence does not fit a bento card at
                // the minimum window width; the tooltip carries the detail.
                ui.label(egui::RichText::new("Publish").size(10.5).color(MUTED))
                    .on_hover_text("Publish frames to the virtual camera while streaming.");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if pill_toggle(ui, &mut self.settings.vcam).changed() {
                        let _ = self.settings.save();
                        crate::logln!("publish while streaming: {}", self.settings.vcam);
                    }
                });
            });

            let tray_available = self.tray.is_some();
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Minimize to tray")
                        .size(10.5)
                        .color(MUTED),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let mut on = self.settings.close_to_tray;
                    let resp = ui.add_enabled_ui(tray_available, |ui| pill_toggle(ui, &mut on));
                    if resp.inner.changed() {
                        self.settings.close_to_tray = on;
                        if let Some(tray) = &self.tray {
                            tray.set_close_to_tray(on);
                        }
                        let _ = self.settings.save();
                        crate::logln!("close-to-tray: {on}");
                    }
                });
            })
            .response
            .on_hover_text(if tray_available {
                "Closing the window keeps RustCam streaming in the notification area."
            } else {
                "Tray icon could not be created; closing quits."
            });

            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let mut fh = self.settings.flip_h;
                let mut fv = self.settings.flip_v;
                let a = ui.checkbox(&mut fh, egui::RichText::new("Mirror").size(10.5));
                let b = ui.checkbox(&mut fv, egui::RichText::new("Flip").size(10.5));
                if a.changed() || b.changed() {
                    self.settings.flip_h = fh;
                    self.settings.flip_v = fv;
                    if let Some(s) = &self.session {
                        s.pipeline.flip.set(fh, fv);
                    }
                }
            });

            // The button hugs the card bottom; the width is measured from the
            // card itself, not from inside the bottom-up layout.
            let btn_w = ui.available_width();
            ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                let tray_available = self.tray.is_some();
                if ui
                    .add_enabled(
                        tray_available,
                        egui::Button::new(
                            egui::RichText::new("Hide to Tray").size(11.0).color(TEXT),
                        )
                        .fill(BTN)
                        .stroke(egui::Stroke::new(1.0, BTN_STROKE))
                        .corner_radius(egui::CornerRadius::same(6))
                        .min_size(egui::vec2(btn_w.max(40.0), 22.0)),
                    )
                    .on_hover_text("Same as closing the window.")
                    .clicked()
                {
                    let ctx = ui.ctx().clone();
                    self.hide_to_tray(&ctx);
                }
            });
        });
    }

    /// The hero preview: rounded dark stage, letterboxed video, viewfinder
    /// overlays while streaming.
    fn ui_preview(&mut self, ui: &mut egui::Ui) {
        let frame = egui::Frame::new()
            .fill(PREVIEW_BG)
            .stroke(egui::Stroke::new(1.0, PREVIEW_BORDER))
            .corner_radius(egui::CornerRadius::same(10))
            .inner_margin(egui::Margin::same(10));
        frame.show(ui, |ui| {
            let avail = ui.available_size();
            let (stage, _) = ui.allocate_exact_size(avail, egui::Sense::hover());
            let painter = ui.painter();

            let mut video_rect = None;
            if let Some(tex) = &self.texture {
                let (tw, th) = (self.tex_size.0 as f32, self.tex_size.1 as f32);
                if tw > 0.0 && th > 0.0 {
                    let scale = (stage.width() / tw).min(stage.height() / th);
                    let size = egui::vec2(tw * scale, th * scale);
                    let draw = egui::Rect::from_center_size(stage.center(), size);
                    painter.image(
                        tex.id(),
                        draw,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        egui::Color32::WHITE,
                    );
                    video_rect = Some(draw);
                }
            } else {
                painter.rect_filled(stage, egui::CornerRadius::same(6), PREVIEW_BG);
                let (msg, sub) = if self.session.is_some() {
                    ("Waiting for video ...", None)
                } else {
                    (
                        "Not connected",
                        Some("Enter your phone IP above, or plug in USB and press USB."),
                    )
                };
                painter.text(
                    stage.center(),
                    egui::Align2::CENTER_CENTER,
                    msg,
                    egui::FontId::proportional(18.0),
                    MUTED,
                );
                if let Some(sub) = sub {
                    painter.text(
                        stage.center() + egui::vec2(0.0, 26.0),
                        egui::Align2::CENTER_CENTER,
                        sub,
                        egui::FontId::proportional(12.0),
                        DIM,
                    );
                }
            }

            // Viewfinder chrome belongs to the live video, not the empty stage.
            if let Some(draw) = video_rect {
                if self.conn == ConnState::Live {
                    paint_viewfinder(painter, draw);

                    let (w, h) = self
                        .session
                        .as_ref()
                        .map(|s| s.pipeline.size())
                        .filter(|(w, h)| *w > 0 && *h > 0)
                        .unwrap_or((self.settings.width, self.settings.height));
                    let link = if self.session.as_ref().map(|s| s.usb).unwrap_or(false) {
                        "USB"
                    } else {
                        "Wi-Fi"
                    };
                    overlay_pill(
                        ui.ctx(),
                        "overlay-live",
                        draw.left_top() + egui::vec2(14.0, 14.0),
                        Some(LIVE),
                        "Live",
                        &format!("Streaming {w}×{h} over {link}"),
                    );
                    let backend = if cfg!(windows) {
                        "DirectShow VCam"
                    } else {
                        "v4l2 VCam"
                    };
                    overlay_pill(
                        ui.ctx(),
                        "overlay-stats",
                        draw.left_bottom() + egui::vec2(14.0, -14.0 - PILL_H),
                        None,
                        &format!("{w}×{h} @ {:.0} fps", self.fps),
                        &format!("{backend} • {link}"),
                    );
                }
            }
        });
    }

    /// Transient error banner, full width directly above the dock.
    fn ui_error_strip(&mut self, ui: &mut egui::Ui) {
        let Some((msg, at)) = &self.error else { return };
        if at.elapsed() >= Duration::from_secs(15) {
            return;
        }
        let msg = msg.clone();
        egui::Frame::new()
            .fill(ERROR_BG)
            .inner_margin(egui::Margin::symmetric(14, 7))
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new(format!("⚠ {msg}"))
                        .size(11.5)
                        .color(DANGER),
                );
            });
    }
}

impl eframe::App for RustCamApp {
    /// Non-UI work also runs while the window is hidden in the tray: eframe
    /// calls `logic` instead of `ui` for a hidden viewport.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_tray(ctx);
        self.poll_adb();
        self.drain_events();
        self.update_stats();
        if let Some(deadline) = self.exit_deadline {
            if Instant::now() >= deadline {
                self.quitting = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        if self.hidden_to_tray {
            // Keep servicing tray clicks and the second-instance wake signal.
            ctx.request_repaint_after(Duration::from_millis(150));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        // The close button hides to the tray unless the user turned that off.
        if ctx.input(|i| i.viewport().close_requested()) {
            if self.settings.close_to_tray && self.tray.is_some() && !self.quitting {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.hide_to_tray(&ctx);
                let _ = self.settings.save();
            } else {
                crate::logln!("closing app");
            }
        }

        if let Some(deadline) = self.exit_deadline {
            if Instant::now() >= deadline {
                crate::logln!("--exit-after reached");
            }
        }

        self.take_preview(&ctx);

        // 1) Top toolbar.
        egui::Panel::top("top")
            .frame(egui::Frame::new().fill(TOPBAR))
            .show(ui, |ui| {
                egui::Frame::new()
                    .inner_margin(egui::Margin::symmetric(14, 9))
                    .show(ui, |ui| self.ui_top_bar(ui));
                hairline(ui, BORDER_SOFT);
            });

        // 2) Bottom dock — declared before the error strip so the strip stacks
        //    directly above it.
        egui::Panel::bottom("dock")
            .exact_size(DOCK_H)
            .frame(egui::Frame::new().fill(TOPBAR))
            .show(ui, |ui| {
                hairline(ui, BORDER_SOFT);
                egui::Frame::new()
                    .inner_margin(egui::Margin::symmetric(14, 12))
                    .show(ui, |ui| self.ui_dock(ui));
            });

        // 3) Error strip.
        let error_active = self
            .error
            .as_ref()
            .map(|(_, at)| at.elapsed() < Duration::from_secs(15))
            .unwrap_or(false);
        if error_active {
            egui::Panel::bottom("error")
                .frame(egui::Frame::new().fill(ERROR_BG))
                .show(ui, |ui| self.ui_error_strip(ui));
        }

        // 4) Hero preview.
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(CANVAS)
                    .inner_margin(egui::Margin::symmetric(14, 12)),
            )
            .show(ui, |ui| self.ui_preview(ui));

        // Frames wake the GUI as they arrive (see `Pipeline::set_wake`); this
        // timer only refreshes status/battery and covers a stalled stream.
        ctx.request_repaint_after(Duration::from_millis(250));
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        let _ = self.settings.save();
    }
}

// -------------------------------------------------------------- palette ----

/// Canvas behind every panel.
const CANVAS: egui::Color32 = egui::Color32::from_rgb(0x0B, 0x0C, 0x0F);
/// Toolbar and dock chrome.
const TOPBAR: egui::Color32 = egui::Color32::from_rgb(0x0E, 0x10, 0x14);
/// Bento card surface.
const CARD: egui::Color32 = egui::Color32::from_rgb(0x13, 0x15, 0x1A);
const CARD_STROKE: egui::Color32 = egui::Color32::from_rgb(0x23, 0x26, 0x2E);
/// Sunken inputs and dropdowns.
const INPUT_BG: egui::Color32 = egui::Color32::from_rgb(0x0D, 0x0F, 0x13);
const BTN: egui::Color32 = egui::Color32::from_rgb(0x1A, 0x1D, 0x24);
const BTN_HOVER: egui::Color32 = egui::Color32::from_rgb(0x24, 0x28, 0x32);
const BTN_STROKE: egui::Color32 = egui::Color32::from_rgb(0x2C, 0x31, 0x3D);
/// Primary "Stop" action.
const STOP_FILL: egui::Color32 = egui::Color32::from_rgb(0x3A, 0x18, 0x1E);
const STOP_DOT: egui::Color32 = egui::Color32::from_rgb(0xDC, 0x35, 0x45);
/// Primary "Connect" action.
const EMERALD: egui::Color32 = egui::Color32::from_rgb(0x10, 0xB9, 0x81);
const LIVE: egui::Color32 = egui::Color32::from_rgb(0x22, 0xC5, 0x5E);
const MINT: egui::Color32 = egui::Color32::from_rgb(0x34, 0xD3, 0x99);
const CYAN: egui::Color32 = egui::Color32::from_rgb(0x38, 0xBD, 0xF8);
const PURPLE: egui::Color32 = egui::Color32::from_rgb(0xA7, 0x8B, 0xFA);
const WARN: egui::Color32 = egui::Color32::from_rgb(0xF5, 0x9E, 0x0B);
const DANGER: egui::Color32 = egui::Color32::from_rgb(0xEF, 0x44, 0x44);
const TEXT: egui::Color32 = egui::Color32::from_rgb(0xF3, 0xF4, 0xF6);
const MUTED: egui::Color32 = egui::Color32::from_rgb(0x8B, 0x92, 0xA5);
const DIM: egui::Color32 = egui::Color32::from_rgb(0x5A, 0x61, 0x73);
/// Gauge / progress tracks and switch off-state.
const TRACK: egui::Color32 = egui::Color32::from_rgb(0x23, 0x26, 0x2E);
const SWITCH_OFF: egui::Color32 = egui::Color32::from_rgb(0x2A, 0x2E, 0x38);
const PREVIEW_BG: egui::Color32 = egui::Color32::from_rgb(0x09, 0x0A, 0x0D);
const PREVIEW_BORDER: egui::Color32 = egui::Color32::from_rgb(0x22, 0x25, 0x2A);
const ERROR_BG: egui::Color32 = egui::Color32::from_rgb(0x26, 0x12, 0x16);
const BORDER_SOFT: egui::Color32 = egui::Color32::from_rgb(0x1F, 0x22, 0x2A);

/// Dock height: six cards plus margins and the hairline.
const DOCK_H: f32 = 186.0;
/// Overlay pill height, used to place the bottom-left pill.
const PILL_H: f32 = 24.0;
/// Sparkline history depth (~25 s at the 0.5 s stats window).
const BITRATE_HISTORY: usize = 50;

// -------------------------------------------------------------- widgets ----

/// A bento card: obsidian surface, hairline border, generous radius.
fn bento_card(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(CARD)
        .stroke(egui::Stroke::new(1.0, CARD_STROKE))
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.set_min_height(122.0);
            add(ui);
        });
}

/// Card title on the left, optional badge pushed to the right.
fn card_header(ui: &mut egui::Ui, title: &str, right: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal(|ui| {
        // Truncation keeps a long title from colliding with the badge when the
        // card is narrow (the six cards share one row).
        ui.add(
            egui::Label::new(egui::RichText::new(title).size(12.0).strong().color(TEXT)).truncate(),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), right);
    });
}

/// Muted key on the left, monospace value on the right.
fn kv_row(ui: &mut egui::Ui, key: &str, value: &str) {
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(key).size(10.5).color(MUTED));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                egui::RichText::new(value)
                    .size(11.0)
                    .monospace()
                    .color(TEXT),
            );
        });
    });
}

/// Small secondary button used inside cards.
fn compact_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(egui::RichText::new(text).size(10.5).color(TEXT))
            .fill(BTN)
            .stroke(egui::Stroke::new(1.0, BTN_STROKE))
            .corner_radius(egui::CornerRadius::same(5)),
    )
}

/// Rounded badge with a coloured dot, tinted fill and matching border.
fn status_pill(ui: &mut egui::Ui, text: &str, color: egui::Color32) {
    egui::Frame::new()
        .fill(tint(color, 0.15))
        .stroke(egui::Stroke::new(1.0, tint(color, 0.38)))
        .corner_radius(egui::CornerRadius::same(9))
        .inner_margin(egui::Margin {
            left: 6,
            right: 7,
            top: 1,
            bottom: 1,
        })
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.horizontal(|ui| {
                let (dot, _) = ui.allocate_exact_size(egui::vec2(5.0, 5.0), egui::Sense::hover());
                ui.painter().circle_filled(dot.center(), 2.5, color);
                ui.label(egui::RichText::new(text).size(9.5).color(color));
            });
        });
}

/// iOS-style switch. Returns the response so callers can react to `.changed()`.
fn pill_toggle(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    let (rect, mut resp) = ui.allocate_exact_size(egui::vec2(32.0, 17.0), egui::Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let fill = if *on { LIVE } else { SWITCH_OFF };
    let painter = ui.painter();
    painter.rect_filled(rect, egui::CornerRadius::same(9), fill);
    let knob_x = if *on {
        rect.right() - 8.5
    } else {
        rect.left() + 8.5
    };
    painter.circle_filled(
        egui::pos2(knob_x, rect.center().y),
        6.5,
        egui::Color32::WHITE,
    );
    resp
}

/// 270° arc gauge with the value centred inside the ring.
fn radial_gauge(
    ui: &mut egui::Ui,
    value: f32,
    max: f32,
    label: &str,
    unit: &str,
    color: egui::Color32,
) -> egui::Response {
    const SEGMENTS: usize = 56;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(58.0, 58.0), egui::Sense::hover());
    let centre = rect.center();
    let radius = 22.0;
    let thickness = 5.0;
    // Start bottom-left and sweep clockwise 270°, leaving a gap at the bottom.
    let start = 135f32.to_radians();
    let sweep = 270f32.to_radians();
    let frac = if max > 0.0 {
        (value / max).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let arc = |from: f32, to: f32| -> Vec<egui::Pos2> {
        (0..=SEGMENTS)
            .map(|i| {
                let t = i as f32 / SEGMENTS as f32;
                let a = from + (to - from) * t;
                centre + egui::vec2(a.cos(), a.sin()) * radius
            })
            .collect()
    };
    let painter = ui.painter();
    painter.add(egui::Shape::line(
        arc(start, start + sweep),
        egui::Stroke::new(thickness, TRACK),
    ));
    if frac > 0.002 {
        painter.add(egui::Shape::line(
            arc(start, start + sweep * frac),
            egui::Stroke::new(thickness, color),
        ));
    }
    painter.text(
        centre + egui::vec2(0.0, -3.0),
        egui::Align2::CENTER_CENTER,
        format!("{value:.0}"),
        egui::FontId::proportional(17.0),
        TEXT,
    );
    painter.text(
        centre + egui::vec2(0.0, 12.0),
        egui::Align2::CENTER_CENTER,
        unit,
        egui::FontId::proportional(9.0),
        MUTED,
    );
    resp.on_hover_text(format!("{label}: {value:.1} {unit}"))
}

/// Filled area sparkline over a rolling sample buffer.
fn sparkline_chart(ui: &mut egui::Ui, samples: &[f32], stroke: egui::Color32) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 36.0), egui::Sense::hover());
    let painter = ui.painter();
    if samples.len() < 2 || rect.width() < 8.0 {
        return;
    }
    let peak = samples.iter().copied().fold(0.0_f32, f32::max).max(0.5);
    let top = rect.top() + 3.0;
    let base = rect.bottom() - 2.0;
    let step = rect.width() / (samples.len() - 1) as f32;
    let fill = tint(stroke, 0.20);

    let points: Vec<egui::Pos2> = samples
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let x = rect.left() + step * i as f32;
            let y = base - (v / peak).clamp(0.0, 1.0) * (base - top);
            egui::pos2(x, y)
        })
        .collect();

    // Area under the curve as thin columns: always convex, never self-crossing.
    for (i, p) in points.iter().enumerate() {
        let x0 = rect.left() + step * i as f32 - step * 0.5;
        let x1 = x0 + step;
        painter.rect_filled(
            egui::Rect::from_min_max(
                egui::pos2(x0.max(rect.left()), p.y),
                egui::pos2(x1.min(rect.right()), base),
            ),
            egui::CornerRadius::ZERO,
            fill,
        );
    }
    painter.add(egui::Shape::line(points, egui::Stroke::new(1.5, stroke)));
}

/// Thin rounded progress track + fill.
fn progress_bar(ui: &mut egui::Ui, frac: f32, color: egui::Color32) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 4.0), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, egui::CornerRadius::same(2), TRACK);
    let filled = width * frac.clamp(0.0, 1.0);
    if filled > 1.0 {
        painter.rect_filled(
            egui::Rect::from_min_size(rect.left_top(), egui::vec2(filled, 4.0)),
            egui::CornerRadius::same(2),
            color,
        );
    }
}

/// Semi-transparent L brackets inset from the video corners.
fn paint_viewfinder(painter: &egui::Painter, draw: egui::Rect) {
    let inset = 14.0;
    let arm = 22.0;
    let stroke = egui::Stroke::new(1.5, egui::Color32::from_white_alpha(102));
    let (l, r) = (draw.left() + inset, draw.right() - inset);
    let (t, b) = (draw.top() + inset, draw.bottom() - inset);
    // top-left
    painter.line_segment([egui::pos2(l, t), egui::pos2(l + arm, t)], stroke);
    painter.line_segment([egui::pos2(l, t), egui::pos2(l, t + arm)], stroke);
    // top-right
    painter.line_segment([egui::pos2(r, t), egui::pos2(r - arm, t)], stroke);
    painter.line_segment([egui::pos2(r, t), egui::pos2(r, t + arm)], stroke);
    // bottom-left
    painter.line_segment([egui::pos2(l, b), egui::pos2(l + arm, b)], stroke);
    painter.line_segment([egui::pos2(l, b), egui::pos2(l, b - arm)], stroke);
    // bottom-right
    painter.line_segment([egui::pos2(r, b), egui::pos2(r - arm, b)], stroke);
    painter.line_segment([egui::pos2(r, b), egui::pos2(r, b - arm)], stroke);
}

/// Translucent floating pill drawn over the video (egui Area, so it never
/// disturbs the preview layout).
fn overlay_pill(
    ctx: &egui::Context,
    id: &str,
    pos: egui::Pos2,
    dot: Option<egui::Color32>,
    bold: &str,
    rest: &str,
) {
    egui::Area::new(egui::Id::unique(id))
        .order(egui::Order::Foreground)
        .interactable(false)
        .fixed_pos(pos)
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(egui::Color32::from_rgba_unmultiplied(0x0E, 0x10, 0x14, 200))
                .stroke(egui::Stroke::new(1.0, SWITCH_OFF))
                .corner_radius(egui::CornerRadius::same(11))
                .inner_margin(egui::Margin {
                    left: 9,
                    right: 10,
                    top: 4,
                    bottom: 4,
                })
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.horizontal(|ui| {
                        if let Some(color) = dot {
                            let (r, _) =
                                ui.allocate_exact_size(egui::vec2(6.0, 6.0), egui::Sense::hover());
                            ui.painter().circle_filled(r.center(), 3.0, color);
                        }
                        ui.label(
                            egui::RichText::new(bold)
                                .size(11.0)
                                .strong()
                                .color(egui::Color32::WHITE),
                        );
                        if !rest.is_empty() {
                            ui.label(egui::RichText::new(rest).size(11.0).color(MUTED));
                        }
                    });
                });
        });
}

/// 1px full-bleed divider inside a panel.
fn hairline(ui: &mut egui::Ui, color: egui::Color32) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 1.0), egui::Sense::hover());
    ui.painter()
        .rect_filled(rect, egui::CornerRadius::ZERO, color);
}

/// Alpha-tinted version of a palette colour.
fn tint(color: egui::Color32, alpha: f32) -> egui::Color32 {
    egui::Color32::from_rgba_unmultiplied(
        color.r(),
        color.g(),
        color.b(),
        (alpha.clamp(0.0, 1.0) * 255.0) as u8,
    )
}

fn style(ctx: &egui::Context) {
    use egui::FontFamily::{Monospace, Proportional};
    use egui::TextStyle::{Body, Button, Heading, Monospace as MonoStyle, Small};

    // The studio look is dark-only; never follow the OS light theme.
    ctx.set_theme(egui::Theme::Dark);

    ctx.style_mut_of(egui::Theme::Dark, |style| {
        style.text_styles = [
            (Heading, egui::FontId::new(19.0, Proportional)),
            (Body, egui::FontId::new(13.0, Proportional)),
            (Button, egui::FontId::new(13.0, Proportional)),
            (Small, egui::FontId::new(11.0, Proportional)),
            (MonoStyle, egui::FontId::new(12.0, Monospace)),
        ]
        .into();
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(10.0, 5.0);
        style.spacing.interact_size.y = 22.0;
        style.spacing.slider_width = 62.0;
        style.spacing.combo_width = 96.0;

        let mut v = egui::Visuals::dark();
        v.panel_fill = CANVAS;
        v.window_fill = TOPBAR;
        v.extreme_bg_color = INPUT_BG;
        v.faint_bg_color = CARD;
        v.override_text_color = Some(TEXT);
        v.window_stroke = egui::Stroke::new(1.0, CARD_STROKE);
        v.selection.bg_fill = egui::Color32::from_rgb(0x1E, 0x3A, 0x5E);
        v.selection.stroke = egui::Stroke::new(1.0, CYAN);

        v.widgets.noninteractive.bg_fill = CARD;
        v.widgets.noninteractive.weak_bg_fill = CARD;
        v.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, CARD_STROKE);
        v.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, MUTED);
        v.widgets.noninteractive.corner_radius = egui::CornerRadius::same(10);

        v.widgets.inactive.bg_fill = BTN;
        v.widgets.inactive.weak_bg_fill = BTN;
        v.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, BTN_STROKE);
        v.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, TEXT);
        v.widgets.inactive.corner_radius = egui::CornerRadius::same(6);

        v.widgets.hovered.bg_fill = BTN_HOVER;
        v.widgets.hovered.weak_bg_fill = BTN_HOVER;
        v.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, DIM);
        v.widgets.hovered.fg_stroke = egui::Stroke::new(1.0, egui::Color32::WHITE);
        v.widgets.hovered.corner_radius = egui::CornerRadius::same(6);

        v.widgets.active.bg_fill = BTN_HOVER;
        v.widgets.active.weak_bg_fill = BTN_HOVER;
        v.widgets.active.bg_stroke = egui::Stroke::new(1.0, CYAN);
        v.widgets.active.fg_stroke = egui::Stroke::new(1.0, egui::Color32::WHITE);
        v.widgets.active.corner_radius = egui::CornerRadius::same(6);

        let active = v.widgets.active;
        v.widgets.open = active;

        style.visuals = v;
    });
}
