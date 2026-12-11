# RustCam — a Rust DroidCam client for Windows and Linux

[![latest release](https://img.shields.io/github/v/release/dwibas/rustcam?label=download)](https://github.com/dwibas/rustcam/releases/latest)
[![license: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)
[![platform: Windows x64 + Linux](https://img.shields.io/badge/platform-Windows%20x64%20%7C%20Linux-lightgrey)](#download)

Use your iPhone or Android phone as a webcam, like DroidCam, but with a native
Rust client and a virtual camera (DirectShow on Windows, v4l2loopback on
Linux) that any app can pick up. **Linux:** see [docs/LINUX.md](docs/LINUX.md).

An unofficial, independent client — **not affiliated with Dev47Apps**. It uses
the DroidCam phone app's existing protocol; the desktop half is reimplemented in
Rust and released under the MIT license.

![RustCam streaming from a phone](docs/app-screenshot.png)

## Download

No build required for Windows x64 — grab the latest release:

**[⬇ RustCam v0.1.0 for Windows x64](https://github.com/dwibas/rustcam/releases/latest)**
(`rustcam-0.1.0-win64.zip`, 2.9 MB — contains `rustcam.exe`, `rustcam_vcam.dll`
and the docs)

```powershell
# after extracting the zip
.\rustcam.exe --register-vcam    # per-user DirectShow registration, no admin needed
.\rustcam.exe                   # then connect and pick "RustCam Virtual Camera"
```

Windows SmartScreen will warn because the binaries are unsigned — choose
*More info → Run anyway*, or build it yourself (below). Linux users build from
source: `./scripts/build.sh` (see [docs/LINUX.md](docs/LINUX.md)).

```text
iPhone / Android  ──Wi-Fi or USB──►  rustcam.exe  ──shared memory──►  rustcam_vcam.dll
     (DroidCam phone app)               5.5 MB                        0.2 MB
                                                                            │
                                                              Zoom / Teams / Chrome / OBS / ffmpeg
```

* **Same phone app.** Nothing to install on the phone beyond DroidCam; RustCam
  speaks its wire protocol (TCP 4747, v3 MJPEG stream, control codes, battery).
* **Verified with a real iPhone over both Wi-Fi and USB**, and end-to-end into a
  recording made by `ffmpeg` from the virtual camera.
* **Low latency, low overhead.** One reader thread + one decoder thread, no
  queues: when the pipeline falls behind, the stale frame is dropped instead of
  building a lag buffer. Typically **~30 fps, ~1.5 ms JPEG decode, 0 dropped
  frames, ~2-3 % of one CPU core** at 720p.
* **Small and driver-free.** `rustcam.exe` (5.5 MB) + `rustcam_vcam.dll`
  (0.2 MB). No Qt, no .NET, no installer, no kernel driver. The virtual camera
  is a user-mode DirectShow filter registered per-user (no admin prompt).
* **Runs in the background.** Closing the window can keep RustCam streaming in
  the system tray (default on, toggleable in the app and from the tray menu);
  launching RustCam again restores the running window instead of starting a
  second copy.
* **A single-row studio UI.** Dark bento layout: toolbar, hero preview with
  viewfinder overlays, and six live cards along the bottom (framerate gauge,
  bitrate sparkline, session counters, camera controls, virtual camera, quick
  settings). Everything is drawn with `egui::Painter` shapes — no image assets,
  no icon fonts.

## RustCam vs the original DroidCam client

Both programs drive the **same phone app** over the **same protocol** — RustCam
replaces only the desktop side. Footprint while streaming the same 1280x720 @ 30
fps feed on one machine (Windows 11, Ryzen 9 9950X):

| | Original DroidCam¹ | RustCam (measured)² |
| --- | --- | --- |
| Memory (Task Manager) | ~69 MB (reported) | **56-60 MB** |
| CPU (Task Manager) | 1-2 % (reported) | **~0.2 %** |
| JPEG decode | not measured | **p50 1.34 ms** @ 720p |
| Dropped frames | not measured | **0** |
| Install | installer + driver | **copy 2 files** (per-user DirectShow filter, no kernel driver) |
| Binaries | — | **5.54 MB + 0.21 MB** |
| Audio | supported | **not implemented** |
| H.264 | available | **not implemented** |
| Source | closed | **MIT, Rust** |

¹ Not a controlled benchmark: the author's own Task Manager reading of the
official client on the same machine, watching the same stream. ² Sampled after a
7 s steady state; see [docs/BENCHMARKS.md](docs/BENCHMARKS.md).

What that does **not** mean: no glass-to-glass latency was ever measured for
either program, Zoom/Teams/Chrome were not individually smoke-tested (RustCam was
verified with `ffmpeg` against the same DirectShow device), and audio — which
RustCam lacks entirely — makes the two programs unequal in scope. Full honesty
list, including what was not compared at all, is in
**[COMPARISON.md](COMPARISON.md)**.

> **The `using droidcam.app` watermark** is burned into the video by the free
> tier of the phone app, before it reaches the PC. RustCam cannot remove it and
> will not try: that would mean circumventing the developer's paid tier. Buy
> DroidCam for a clean frame, or use a phone app that does not watermark.

## Quick start

Prereqs: Rust stable (MSVC toolchain) to build; a phone with the DroidCam app.

```powershell
# build both binaries into dist\
pwsh -File scripts\build.ps1

# install the virtual camera for the current user (no elevation), then run the app
dist\rustcam.exe --register-vcam
dist\rustcam.exe
```

1. Open DroidCam on the phone (note the IP / keep it in Wi-Fi mode).
2. Type the IP into RustCam → **Connect** (or press **USB** for a cabled phone).
3. In Zoom/Teams/Chrome/OBS pick **RustCam Virtual Camera**.

`--unregister-vcam` removes the registration again.

### Linux

```bash
./scripts/build.sh        # → dist/rustcam + dist/rustcam-v4l2
sudo modprobe v4l2loopback devices=1 video_nr=42 card_label="RustCam Virtual Camera"
./dist/rustcam --register-vcam
./dist/rustcam
```

Full instructions (prerequisites, persistent module/udev setup, iOS `usbmuxd`
and Android `adb` notes): [docs/LINUX.md](docs/LINUX.md). The GUI spawns the
sibling `rustcam-v4l2` daemon automatically while streaming; pick
**RustCam Virtual Camera** (`/dev/video42`) in your app. No tray icon on
Linux — closing the window quits.

## Connecting

| Phone | Transport | How |
| --- | --- | --- |
| iPhone | Wi-Fi | Enter the IP shown in the DroidCam app. |
| iPhone | USB | Plug in + press **USB**. RustCam tunnels through Apple's usbmux service (`127.0.0.1:27015`) — only the Apple Mobile Device driver is needed, not iTunes. |
| Android | Wi-Fi | Enter the IP. |
| Android | USB | Enable *USB debugging*, install `adb` (platform-tools), press **USB** → `adb forward tcp:4747 tcp:4747`. |

The app auto-reconnects with exponential backoff when Wi-Fi drops, and the
virtual camera keeps serving the last frames (then an animated test pattern) so
the consuming app never freezes. Command-line flags for scripting/tests:

```text
--host IP --port N --width W --height H   preset the connection
--autoconnect                             connect on launch
--usb                                     connect over USB on launch
--no-vcam                                 do not publish to the virtual camera
--exit-after SECONDS                      quit after N seconds
--register-vcam / --unregister-vcam       registry work only, then exit
```

## Background mode (tray)

**Close button minimizes to tray** is on by default — toggle it in the app's
*Window* section or from the tray menu. Closing the window then keeps RustCam
streaming; the tray menu can **Show RustCam** / **Quit**, and left-clicking the
tray icon restores the window. Launching `rustcam.exe` again while it is hidden
also restores it (only one instance runs — it owns the shared-memory channel).

> Windows 11 puts new tray icons in the hidden-icons overflow (`^`) by default.
> Drag the RustCam camera icon onto the taskbar to pin it, or toggle it in
> *Settings → Personalization → Taskbar → Other system tray icons*.

## Performance (measured on this machine)

Windows 11 x64, Rust 1.100 MSVC, NVIDIA RTX 4080 SUPER, an iPhone running
DroidCam, 1280x720:

| Path | Result |
| --- | --- |
| iPhone over USB → app → virtual camera → `ffmpeg` recording | 60/60 frames, 1280x720, live (frames differ) |
| App while streaming (iPhone USB, 720p) | 30 fps, decode 1.3-2.0 ms, frame age ~1.5 ms, 0 dropped |
| App CPU | ~2-3 % of one core while streaming (Task Manager: ~0.2 %), ~0.1 % idle |
| App memory (Task Manager "Memory" = private working set) | **~56-60 MB** streaming 720p, ~41 MB idle, ~56 MB while hidden in the tray; total working set ~95-99 MB |
| iPhone over Wi-Fi | 28-30 fps, 25-36 Mbit/s, decode p50 1.84 ms |
| JPEG decode (`dcam-codec`, release) | 720p: 0.76 ms · 1080p: 1.56 ms (`decode_into` fast path) |
| Virtual camera without any producer | animated test pattern, so capture never fails |
| Binary footprint | `rustcam.exe` 5.5 MB + `rustcam_vcam.dll` 0.2 MB |

Task Manager percentages are per 16-thread CPU; the "of one core" figures are
`Process.TotalProcessorTime` deltas. Memory design and the before/after numbers
are in [docs/OPTIMIZATION.md](docs/OPTIMIZATION.md); the head-to-head with the
original client is in [COMPARISON.md](COMPARISON.md).

Full benchmark method and raw numbers: [docs/BENCHMARKS.md](docs/BENCHMARKS.md).

## Architecture

| crate | role |
| --- | --- |
| `crates/dcam-proto` | wire protocol: video session, camera controls, battery, iOS usbmux USB tunnel |
| `crates/dcam-codec` | JPEG → RGBA, allocation-stable after the first frame |
| `crates/dcam-shm` | triple-buffered BGRA shared-memory channel with seqlock, no tearing |
| `crates/rustcam-vcam` | DirectShow push-source filter (`IBaseFilter` + `IPin` + `IAMStreamConfig` + `IKsPropertySet`) — Windows |
| `crates/rustcam-v4l2` | Linux virtual camera daemon: `dcam-shm` consumer → v4l2loopback device |
| `crates/rustcam` | the desktop app (egui), pipeline, registry install |
| `tools/mock-phone` | fake phone with fault injection for tests without hardware |
| `tools/probe`, `tools/shm-source` | stream measurement CLI, synthetic frame publisher |

Design notes and the frozen cross-crate contracts live in
[ARCHITECTURE.md](ARCHITECTURE.md).

## Testing without a phone

```powershell
pwsh -File scripts\verify.ps1     # mock phone -> probe -> shm -> DirectShow -> ffmpeg
# Linux: ./scripts/verify.sh       # mock phone -> probe -> shm -> v4l2loopback -> ffmpeg

# or by hand:
cargo run -p mock-phone -- --fps 30                  # fake DroidCam server
cargo run -p probe -- --host 127.0.0.1 --frames 300  # latency/bitrate/decode stats
cargo run -p shm-source -- --width 1280 --height 720 # feed the virtual camera
ffmpeg -f dshow -i video="RustCam Virtual Camera" -frames:v 60 -y out.avi
# Linux: ffmpeg -f v4l2 -i /dev/video42 -frames:v 60 -y out.avi
```

`mock-phone` can inject faults (`--drop-after`, `--stall-after`,
`--slow-start-ms`, `--garbage-frames`, `--fault-plan`) to exercise the
reconnection and error paths; `probe --reconnect-stress` asserts the client
actually recovers.

## Limitations

* **No audio yet.** DroidCam streams Speex wideband audio and exposes a virtual
  microphone; that is not implemented (video only).
* **MJPEG only.** The phone's optional H.264 stream (`/v3/video/avc/...`) is not
  decoded; RustCam uses the classic MJPEG v3 stream.
* **x64 only.** The virtual-camera filter/daemon and app build for x86_64.
* **Linux has no tray icon** (close = quit/minimise) and its camera device is
  system-wide once the v4l2loopback module is loaded (see docs/LINUX.md).
* **iOS over USB** requires the Apple Mobile Device driver (usbmux). Android
  over USB requires `adb` on PATH.
* Registration is per-user. A machine-wide install works with
  `regsvr32 rustcam_vcam.dll` from an elevated shell (the DLL exports the
  standard `DllRegisterServer`).
* The virtual camera has been verified with `ffmpeg`; Zoom/Teams/Chrome use the
  same `ICreateDevEnum` device path but have not been smoke-tested here.

## License and attribution

MIT — see [LICENSE](LICENSE). Copyright © 2026 dwibas.

**Not affiliated with Dev47Apps.** DroidCam is a product of Dev47Apps; RustCam is
an independent, unofficial client built against the protocol its phone app
exposes, and is not endorsed or supported by them. The DroidCam name appears here
only to describe compatibility.

Third-party crates keep their own licenses (MIT/Apache-2.0); see `Cargo.lock`. No
DroidCam binaries, installers or assets are redistributed in this repository.

If you find this useful and you use the DroidCam app, consider buying a licence —
it is the thing that actually removes the watermark.
