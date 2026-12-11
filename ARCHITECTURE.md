# RustCam — architecture & frozen contracts

Rust re-implementation of the DroidCam Windows client. Goal: same phone app,
same protocol, but a single native binary that is lower latency and much
lighter than the original Qt/DirectShow-client stack.

**Status: implemented and verified end-to-end** (mock phone and a real iPhone
over both Wi-Fi and USB; recorded from the DirectShow device with `ffmpeg`).
Measured results live in the README and `docs/BENCHMARKS.md`.

**Lead owns:** `crates/dcam-proto/**`, `crates/rustcam/**`, root `Cargo.toml`,
`ARCHITECTURE.md`, `README.md`, `scripts/**`.
Everything else is owned by the teammate named on the shared task board. Do not
edit files outside your scope; report conflicts to the lead instead.

```text
D:\master\droidcam_rust
├─ Cargo.toml                  workspace (lead)
├─ ARCHITECTURE.md             this file (lead)
├─ crates/
│  ├─ dcam-proto/              protocol client: TCP stream, control, battery  (lead, DONE)
│  ├─ dcam-codec/              JPEG -> RGBA/BGRA, zero-alloc                  (teammate: jpeg-codec)
│  ├─ dcam-shm/                shared-memory frame channel                    (teammate: shm-channel)
│  ├─ rustcam-vcam/            DirectShow virtual camera DLL                  (teammate: vcam-filter)
│  └─ rustcam/                 egui desktop app                              (lead)
├─ tools/
│  ├─ mock-phone/              fake DroidCam server for hardware-free tests   (teammate: mock-probe)
│  └─ probe/                   CLI: connect, decode, measure, dump PNG        (teammate: mock-probe)
└─ reference/                  third-party reference code, never built       (lead)
```

Pipeline (one direction, no queues — always drop to latest):

```text
phone --TCP--> [dcam-proto reader thread] --Latest<Frame>--> [dcam-codec decode thread]
                                                            |-> egui texture  (preview window)
                                                            |-> dcam-shm publisher -> RGB32 sample
                                                                -> rustcam-vcam (DirectShow, in consumer process)
```

---

## 1. Wire protocol (verified against dev47apps/droidcam, src/common.h + src/av.c)

Phone listens on **TCP 4747** (Wi-Fi or `adb forward tcp:4747 tcp:4747`).
Everything is little-endian except the handshake's width/height.

Video session:

```text
-> "CMD /v3/video/jpg/<w>x<h>"            exact bytes, no CR/LF
<- <9-byte handshake>                     w=be16[0..2], h=be16[2..4], 5 unknown bytes
<- repeat: <u32le len><len bytes JPEG>    len <= w*h*3, cap 96 MiB
-> "CMD /v1/ctl?<code>"                   camera controls, same socket, between frames
-> "CMD /v1/ctl?<code>=<value>"           e.g. white balance: "CMD /v1/ctl?3=daylight"
```

Control codes (`enum control_codes`): 1 exposure-lock-off, 2 exposure-lock-on,
3 white-balance(value), 4 exposure-value, 6 zoom-in, 7 zoom-out, 8 auto-focus,
9 led, 10 hflip, 11 vflip.

Battery: its own TCP connection, `GET /battery HTTP/1.0\r\n\r\n`, response body
is the percentage digits.

Audio (not implemented in v1): `CMD /v2/audio`, Speex wideband, 20 ms / 70-byte
chunks, 2 chunks per packet, on TCP 4747 or UDP 4748 (`CMD /v1/stop` ends it).

### Transports

* **TCP (Wi-Fi)** — connect to `phone:4747`.
* **Android USB** — `adb forward tcp:4747 tcp:4747`, then treat as TCP to
  `127.0.0.1`. Handled by `rustcam::usb`.
* **iOS USB** — no TCP route to the phone exists. RustCam speaks Apple's
  **usbmux** protocol to the Apple Mobile Device Service on `127.0.0.1:27015`:
  `ListDevices` to get the attached device id, then `Connect` with
  `PortNumber = htons(4747)`; the socket becomes a byte pipe to the phone's
  port and the exact same DroidCam protocol runs over it
  (`dcam-proto/src/usb.rs`, implemented and verified against a real iPhone).
  This also gives the *only* reliable iOS connect path — over Wi-Fi an iPhone
  may answer slowly, which is why the handshake has its own generous timeout.

Both transports share everything above the socket (`Transport` enum on
`StreamConfig`; reconnect re-opens the chosen transport).

Client hardening implemented after fault-injection testing: dedicated
`handshake_timeout` (a slow phone is not a dead socket), exponential reconnect
backoff that resets only after a session really delivered frames, global frame
sequence numbers across reconnects, and JPEG SOI validation so a corrupt length
prefix is skipped instead of desynchronising the stream.

Already implemented in `dcam-proto` (do not duplicate):
`protocol::{video_request, ctl_request, battery_request, Ctl, Handshake}`,
`client::{VideoClient, StreamConfig, Event, Frame, StreamStats}`,
`slot::Latest`, `battery::BatteryPoller`.

---

## 2. `dcam-codec` contract (teammate: jpeg-codec)

```rust
pub struct JpegDecoder { /* reusable buffers, no allocation per frame */ }

impl JpegDecoder {
    pub fn new() -> Self;
    /// Decode `jpeg`, reusing internal buffers. Returns (width, height).
    /// Output pixels are RGBA8 (4 bytes/px) in `self.rgba()`.
    pub fn decode(&mut self, jpeg: &[u8]) -> Result<(u32, u32), DecodeError>;
    pub fn decode_into(&mut self, jpeg: &[u8], out: &mut [u8]) -> Result<(u32, u32), DecodeError>;
    pub fn rgba(&self) -> &[u8];
    pub fn rgb(&self) -> &[u8];              // RGB8 view if kept; may alias
}

/// Header-only dimension probe: validates SOI/EOI + limits, allocates nothing.
/// The app sizes its single frame buffer with this and then calls `decode_into`,
/// so the decoder's internal RGB/RGBA buffers are never allocated.
pub fn probe_dimensions(jpeg: &[u8]) -> Result<(u32, u32), DecodeError>;

#[derive(Debug)]
pub enum DecodeError { Corrupt(String), Unsupported(String), TooLarge { width: u32, height: u32 } }

/// RGB8 -> RGBA8 / BGRA8 (DirectShow RGB32 is B,G,R,X in memory).
pub fn rgb_to_rgba(src: &[u8], dst: &mut [u8]);
pub fn rgb_to_bgra(src: &[u8], dst: &mut [u8]);
/// In-place RGBA -> BGRA swizzle (used for the shm copy path).
pub fn rgba_to_bgra_in_place(buf: &mut [u8]);
```

Rules: single dependency `zune-jpeg` (+ `zune-core` for `ZCursor`); no `image`
in this crate (test-only dev-dependency is fine). Max dimensions 8192x8192.
Invalid JPEG must return Err, never panic. Decode must be allocation-free after
the first frame of a given size (prove it in a test with a counter or by
`Vec::capacity` staying constant). Report 720p/1080p decode timing in release.

---

## 3. `dcam-shm` contract (teammate: shm-channel) — FROZEN, others build against it

Cross-process frame channel between `rustcam` (producer) and the DirectShow DLL
(consumer). Windows named file mapping + named auto-reset event.

```rust
pub const MAGIC: u32 = 0x5253_5643;   // "RSVC"
pub const VERSION: u32 = 1;
pub const MAP_NAME: &str   = r"Local\RustCam.Frame.v1";
pub const EVENT_NAME: &str = r"Local\RustCam.Frame.v1.ready";
pub const HEADER_SIZE: usize = 4096;
pub const SLOT_COUNT: u32 = 3;
pub const FORMAT_BGRA8: u32 = 1;

#[repr(C)]
pub struct Header {                 // all of this lives in the shared mapping
    pub magic: u32,                 // 0
    pub version: u32,               // 4
    pub width: u32,                 // 8
    pub height: u32,                // 12
    pub stride: u32,                // 16  = width * 4
    pub format: u32,                // 20  FORMAT_BGRA8 (DirectShow RGB32)
    pub fps: u32,                   // 24  nominal
    pub slot_count: u32,            // 28  = 3
    pub slot_stride: u64,           // 32  = align_up(16 + stride*height, 64)
    pub slots_offset: u64,          // 40  = HEADER_SIZE
    pub seq: AtomicU64,             // 48  published frame counter
    pub latest: AtomicU32,          // 56  index of newest complete slot
    pub readers: AtomicU32,         // 60  consumers currently attached
    pub write_ms: AtomicU64,        // 64  Instant-of-publish, for diagnostics
    pub _reserved: [u64; 503],      // 72 -> 4096
}

#[repr(C)]
pub struct SlotHeader {             // at slots_offset + i*slot_stride
    pub seq: AtomicU64,             // odd = write in progress, else frame_seq<<1
    pub ts_ms: u64,                 // producer clock, ms
}
// pixels start at +16, stride*height bytes, rows top-down, B,G,R,X order
```

Producer (owns create):

```rust
pub struct Producer { /* handles + mapped view */ }
impl Producer {
    pub fn create(width: u32, height: u32, fps: u32) -> io::Result<Self>;
    pub fn header(&self) -> &Header;
    /// Pixel buffer must be exactly stride*height bytes (BGRA8).
    pub fn publish(&self, bgra: &[u8]) -> io::Result<()>;
    pub fn frame_bytes(&self) -> usize;
}
impl Drop for Producer { /* unmap, close, dispose event */ }
```

Consumer (filter DLL):

```rust
pub struct Consumer { /* handles + mapped view */ }
pub struct FrameInfo { pub width: u32, pub height: u32, pub stride: u32, pub seq: u64, pub ts_ms: u64 }

impl Consumer {
    pub fn open() -> io::Result<Self>;          // Err if producer absent
    pub fn header(&self) -> &Header;
    pub fn frame_bytes(&self) -> usize;
    /// Wait up to timeout_ms for the publish event.
    pub fn wait(&self, timeout_ms: u32) -> bool;
    /// Copy newest frame into dst (len >= frame_bytes). None = no new frame
    /// since the last successful call. Retries on a torn slot.
    pub fn read_latest(&mut self, dst: &mut [u8]) -> Option<FrameInfo>;
}
```

Requirements: producer must be safe if the consumer disappears mid-copy
(seqlock retry loop, bounded attempts, never trust `latest` without range
check); consumer must tolerate a producer that restarts. Unit tests:
header/layout constants, publish→read round-trip, torn-write retry logic
(simulate by writing an odd seq), multi-slot rotation, no allocation in
`publish`/`read_latest` after construction. Windows only (`#[cfg(windows)]`),
pure Rust via `windows` crate; no C deps.

---

## 4. `rustcam-vcam` contract (teammate: vcam-filter)

In-process DirectShow **source filter** DLL, `sources` push style, registered
as a video input device so Zoom/Teams/OBS/Chrome/ffmpeg can pick
**"RustCam Virtual Camera"**.

* `crate-type = ["cdylib", "rlib"]`, name `rustcam_vcam.dll`.
* Exports: `DllGetClassObject`, `DllCanUnloadNow`, `DllRegisterServer`,
  `DllUnregisterServer` (`extern "system"`, `#[no_mangle]`).
* CLSID: `{7C4F1A20-3C2B-4C61-9ABC-91F0A2D5E001}`
  (`CLSID_RustCamVirtualCamera`). Also expose it from a
  `pub fn register_per_user(dll_path: &Path)`, `pub fn unregister_per_user()`
  helper module so the app can register without elevation (HKCU\
  Software\Classes\CLSID\{...}\InprocServer32 + `...\CLSID\{category}\Instance\{...}`). Category: {860BB310-5D01-11d0-BD3B-00A0C911CE86}
  (CLSID_VideoInputDeviceCategory). FriendlyName "RustCam Virtual Camera".
* Output pin media type: `MEDIATYPE_Video`, `MEDIASUBTYPE_RGB32`,
  `FORMAT_VideoInfo`, 30 fps, `biBitCount = 32`, `biCompression = BI_RGB`.
* Advertised sizes: 640x480, 960x540, 1280x720, 1920x1080. Default = whatever
  the shm header says (if `dcam-shm::Consumer::open()` succeeds); else
  1280x720 test pattern. If the app's frame size differs from the negotiated
  media type, letterbox-or-crop into the negotiated size (nearest neighbour is
  fine); never renegotiate mid-stream.
* Threading model "Both"; class factory increments the DLL lock count; no
  global mutable state outside the filter instance.
* Frame path: `Consumer::wait(50)`; copy `read_latest` into
  `IMemSample::GetPointer`; if no producer/new frame, repeat the previous
  buffer; fill `SetActualDataLength`, `SetSyncPoint(true)`, `SetTime` from a
  monotonic clock offset at `Run()`.
* Unload safety: `DllCanUnloadNow` returns S_FALSE while any object is alive.

Dependencies allowed: `windows` 0.101 (Win32_Media_DirectShow,
Win32_System_Com, Win32_System_Com_StructuredStorage, Win32_System_Registry,
Win32_System_Memory, Win32_System_Threading, Win32_Foundation, Win32_Graphics_Gdi),
`dcam-shm`.

Acceptance: `cargo build -p rustcam-vcam --release`; register the DLL; then
`ffmpeg -list_devices true -f dshow -i dummy` lists the device, and
`ffmpeg -f dshow -i video="RustCam Virtual Camera" -frames:v 30 -y out.avi`
produces 30 frames of the test pattern. Document the exact commands in
`crates/rustcam-vcam/README.md`.

---

## 5. `rustcam` app (lead)

Single-window egui/eframe "studio" shell, dark obsidian theme, three bands:

1. **Top toolbar** (`Panel::top`): wordmark + version pill + subtitle, then the
   connection row (IP, port, resolution, USB, Connect/Stop) right-aligned, with
   the connection state word (`Idle`/`Connecting`/`Live`/`Retrying`) coloured by
   state.
2. **Hero preview** (`CentralPanel`): rounded near-black stage with the letterboxed
   video. While streaming it adds viewfinder corner brackets and two translucent
   pills (live badge + resolution/link, and resolution @ fps + backend + link).
3. **Bottom dock** (`Panel::bottom`, `DOCK_H`): six equal bento cards in one row
   (`ui.columns(6)`): Framerate (radial gauge + decode bar), Bitrate & Stream
   (headline + sparkline), Session (counters + battery), Camera Controls (focus,
   LED, exposure lock, zoom, white balance), Virtual Camera (install/remove,
   publish state), Quick Settings (publish, minimize-to-tray, mirror/flip, hide).

A transient error strip (`Panel::bottom`, `#261216` / `#EF4444`) sits directly
above the dock while `error` is younger than 15 s. Palette constants and the
custom painter widgets (`radial_gauge`, `sparkline_chart`, `pill_toggle`,
`status_pill`, `bento_card`, `progress_bar`, `paint_viewfinder`, `overlay_pill`)
live at the bottom of `app.rs`; no image assets or icon fonts are used. Default
window 1240x760, minimum 1040x620.

Pipeline: `dcam-proto` reader thread → `Latest<Frame>` → one decode thread →
(`Latest<PreviewFrame>` for the GUI **and** `dcam-shm` producer for the filter).
Nothing queues; a slow consumer loses frames instead of adding latency.
Registration is delegated to `rustcam_vcam::register_per_user` so the app and
the DLL can never disagree about registry keys.

Controls are all live: auto-focus, LED, exposure lock, zoom (+/- and a slider
that translates an absolute target into the phone's relative step commands) and
white balance are sent as `CMD /v1/ctl` codes; mirror/flip are applied
client-side in the pipeline.

Statistics (fps, Mbit/s, JPEG decode ms, frame age, frame sequence, dropped
frames, uptime, phone battery) are computed from the reader thread counters on a
0.5 s window, and the bitrate ring buffer (`VecDeque`, 50 samples) feeds the
sparkline.

Memory design (see [docs/OPTIMIZATION.md](docs/OPTIMIZATION.md)): exactly **one**
full-resolution buffer circulates between decoder and GUI. The decoder writes
RGBA into it, converts it in place to BGRA for DirectShow (`rgba_to_bgra_in_place`),
publishes it to shared memory, then hands the same buffer to the preview slot;
the GUI uploads it and sends it back. Frame dimensions are learned with
`dcam_codec::probe_dimensions` (a marker scan) so `JpegDecoder::decode_into` is
the only decode path — the codec's internal RGB/RGBA buffers are never
allocated. While the window is hidden in the tray the decoder skips preview
frames entirely and the app releases the GPU texture; the virtual camera path
keeps running. The GUI repaints when a frame is published (`Pipeline::set_wake`)
instead of polling the clock.

Window/tray lifecycle: the app can hide to the notification area instead of
quitting (`close_to_tray`, persisted; tray menu can restore or quit). While the
viewport is hidden eframe calls `App::logic` instead of `App::ui`, so all
non-rendering work (stream events, battery, statistics, tray polling) lives in
`logic` and a 150 ms heartbeat keeps tray clicks serviced. Only one instance may
run: it holds a file lock and a named Win32 event, so a second launch signals the
running instance to restore its window and exits — the shared-memory channel has
exactly one producer by design.

CLI (scripting/testing): `--host --port --width --height --autoconnect --usb
--no-vcam --exit-after --register-vcam --unregister-vcam`.

---

## 6. Environment & conventions

* Windows 11 x64, Rust 1.100.0 MSVC, `cargo` on PATH
  (`%USERPROFILE%\.cargo\bin`), VS 2022 Build Tools installed, ffmpeg on PATH.
* No elevated shell: prefer HKCU registration. Do not require admin.
* **Use your own target dir** to avoid cargo lock contention:
  `$env:CARGO_TARGET_DIR = "D:\master\droidcam_rust\target\<your-agent-name>"`.
* Keep `unsafe` confined to FFI/COM/OS modules with `// SAFETY:` comments.
* No new dependencies without a one-line justification in your report.
* Run `cargo fmt` on your own files only (`cargo fmt -p <crate>`).
* Tests: `cargo test -p <crate>`. Do not run workspace-wide builds that need
  other teammates' unfinished crates; build your package (plus its deps).
* Report back to the lead with: files changed, commands run + results, measured
  numbers, open risks. Use `send_message` with `agent: "lead"`.

---

## 7. Verification status (what was actually proven)

All of the following were executed on the development machine, not inferred:

| Check | Result |
| --- | --- |
| Real iPhone, Wi-Fi, `probe` | handshake 1280x720, 28.3 fps, 25.2 Mbit/s, decode p50 1.84 ms, 0 decode errors |
| Real iPhone, **USB (usbmux)** | inverted: tunnel established, 1280x720 streaming ~30 fps, ~14-36 Mbit/s, app log clean |
| App over USB, 720p | 30 fps, ~19 Mbit/s (content-dependent), decode 1.3-2.0 ms, frame age 1.5 ms, 0 dropped |
| App over Wi-Fi, 720p | 30 fps, ~15 Mbit/s (mock), decode 1.25-1.4 ms, 0 dropped |
| App over mock, 1080p | 30 fps, ~27 Mbit/s, decode 2.3 ms, 0 dropped |
| Wi-Fi drop mid-stream | client reconnects in ~250-290 ms measured; app resumes streaming |
| Mock fault injection | 4 forced RSTs recovered, 900 ms stall survived without reconnect, 8 corrupt JPEGs skipped, no panic/deadlock |
| DirectShow enumeration | `ffmpeg -list_devices` lists "RustCam Virtual Camera" (OBS/NVIDIA filters unaffected) |
| DirectShow capture | `ffmpeg -f dshow -i video="RustCam Virtual Camera" -frames:v 60` → 1280x720, 60 frames |
| **Full chain** | real iPhone (USB) → app → shared memory → filter → `ffmpeg` recording; extracted frames differ (live video) |
| Test pattern fallback | capture works with no producer at all (animated pattern), so consumers never freeze |
| Per-user registration | `rustcam.exe --register-vcam` from `dist\` (HKCU, no elevation), device appears, capture works |
| Codec benchmark | 720p 0.76 ms/frame, 1080p 1.56 ms/frame (`decode_into`, release) |
| Footprint (after memory pass) | `rustcam.exe` 5.5 MB, `rustcam_vcam.dll` 0.2 MB, 56-60 MB private working set streaming 720p (41 MB idle), ~95-99 MB total working set, ~2-3 % of one core (Task Manager ~0.2 %) |

Known gaps: audio (Speex) and the optional H.264 stream are not implemented;
x64 only; no `ISpecifyPropertyPages`; Zoom/Teams/Chrome share ffmpeg's device
enumeration path but were not smoke-tested individually.

Original DroidCam was **not** benchmarked on this machine, so no comparative
numbers are claimed beyond binary size and the absence of a kernel driver.


---

## 8. Linux port

The same crates run natively on Linux; only the platform edges differ:

| Concern | Windows | Linux |
| --- | --- | --- |
| `dcam-shm` transport | Named file mapping + auto-reset event | `shm_open`/`mmap` in `/dev/shm` + named POSIX semaphore (drained before posting to emulate auto-reset); objects are grow-only and named per-uid (`/local.rustcam.frame.v1.<uid>`, mirroring `Local\` session scope). Layout/seqlock are byte-identical (`ffi_unix.rs` shares the slot/header code with `ffi.rs`). |
| Virtual camera consumer | `rustcam_vcam.dll` DirectShow filter in the capturing app | `rustcam-v4l2` daemon process spawned by the GUI while streaming; sets `BGR32` (else `RGB32`) on a v4l2loopback node via `VIDIOC_S_FMT` (`V4L2_BUF_TYPE_VIDEO_OUTPUT`), writes BGRA frames, serves test pattern/repeat-last like the filter. |
| Registration | HKCU DirectShow keys via `rustcam_vcam::register_per_user` | Load `v4l2loopback` with `card_label="RustCam Virtual Camera"` (`modprobe`/`sudo -n`); `--unregister-vcam` is `rmmod`. System-wide, not per-user. |
| iOS USB | Apple Mobile Device Service TCP `127.0.0.1:27015` | `usbmuxd` Unix socket `/var/run/usbmuxd` (same plist protocol); `dcam-proto::usb::TunnelStream` abstracts both. |
| Tray / single-instance | `tray-icon` + named Win32 event | No tray (stub: close quits/minimises); single-instance wake via per-uid named semaphore. |
| Config/logs | `%APPDATA%\RustCam` | `$XDG_CONFIG_HOME/RustCam` or `~/.config/RustCam`. |

Verified on Linux (Ubuntu, kernel 7.0, Wayland): workspace tests pass;
`scripts/verify.sh` mock→probe→shm→v4l2loopback→ffmpeg passes (60 live
1280×720 frames); and the full chain with a real iPhone over USB
(usbmuxd) → GUI → shm → `rustcam-v4l2` → `/dev/video42` → ffmpeg frame was
inspected and is live, correctly coloured video. `rustcam-vcam` (DirectShow)
is a compile stub on Unix so workspace builds succeed there.
