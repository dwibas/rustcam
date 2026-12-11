# RustCam vs the original DroidCam client

**Read this first:** RustCam is a *desktop client* for the DroidCam phone app. It
does not replace the phone app and it does not touch the protocol on the phone
side. Both programs speak the same wire protocol to the same app, so the video
you get is the video the phone sends — the difference is in the desktop half.

This page separates **what was measured** from **what was reported** from **what
was not compared at all**. Numbers that were not measured here are labelled as
such and should not be read as a benchmark.

---

## 1. Measured footprint (RustCam)

Environment: Windows 11 x64, Ryzen 9 9950X (16 threads), 31.6 GiB RAM,
RTX 4080 SUPER, Rust 1.100 MSVC, streaming 1280x720 @ 30 fps.

| Metric | Value | How |
| --- | --- | --- |
| Private working set, streaming 720p with vcam | **56-60 MB** | Task Manager "Memory" column, sampled after 7 s steady state |
| Private working set, idle (not connected) | **41 MB** | same |
| Private working set, streaming 1080p | **73 MB** | same |
| CPU while streaming 720p | **~2-3 % of one core** (Task Manager ~0.2 %) | `Process.TotalProcessorTime` over an 8 s window |
| CPU while hidden in the tray | **~1.4 % of one core** (Task Manager ~0.09 %) | same |
| JPEG decode | **p50 1.34 ms** @ 720p, **p50 2.84 ms** @ 1080p | `tools/probe`, 180 frames |
| End-to-end into the virtual camera | 60/60 frames, 1280x720, live | `ffmpeg -f dshow` recording |
| Binaries | `rustcam.exe` **5.54 MB** + `rustcam_vcam.dll` **0.21 MB** | `dist/` |
| Working set of the whole chain | ~95-99 MB | Task Manager |

Method and raw numbers: [docs/BENCHMARKS.md](docs/BENCHMARKS.md) and
[docs/OPTIMIZATION.md](docs/OPTIMIZATION.md).

## 2. Reported footprint (original DroidCam)

These figures were **not** produced by a controlled benchmark here. They are the
author's own Task Manager reading of the official DroidCam Windows client on the
same machine, watching the same 720p stream:

| Metric | Original DroidCam (reported) |
| --- | --- |
| Memory | ~69 MB |
| CPU | 1-2 % |

Treat this as an anecdote, not a measurement. The two programs were not run in
the same session, with the same window focus, at the same instant, and DroidCam
also carries audio and other features RustCam does not implement (see §4). No
claim about "N times faster" is made anywhere in this repository, because the
only honest statement the data supports is:

> While streaming the same 720p MJPEG feed, RustCam was observed using roughly
> 10 MB less memory and a lower CPU share than the original client on this
> machine.

## 3. Same input, different desktop half

| | Original DroidCam | RustCam |
| --- | --- | --- |
| Phone app | DroidCam / DroidCamX | **the same app** |
| Wire protocol | TCP 4747, `CMD /v3/video/jpg`, MJPEG | **reimplemented from observation**, same protocol |
| Video codec | MJPEG | MJPEG only |
| Audio | supported (Speex) | **not implemented** |
| H.264 stream | available | **not implemented** |
| Virtual camera on Windows | DirectShow filter, installed | DirectShow filter, **registered per-user, no installer, no kernel driver** |
| Virtual camera on Linux | — | v4l2loopback via a sibling daemon (see [docs/LINUX.md](docs/LINUX.md)) |
| USB on iPhone | — | Apple **usbmux** tunnel (no iTunes needed beyond the driver) |
| USB on Android | adb / vendor tooling | `adb forward` |
| Install | installer, service/driver | **copy two files**, or `cargo build` |
| Source | closed | **MIT, ~9k lines of Rust** |

RustCam is deliberately narrow: it implements the one thing it does — take the
phone's MJPEG stream and publish it as a webcam — and leaves audio and H.264 out.

## 4. What was NOT compared

Listing this explicitly so the comparison above is not over-read:

* **Glass-to-glass latency** was never measured for either program. RustCam's
  internal numbers (decode time, frame age ~1-2 ms, 0 dropped frames) are
  pipeline statistics, not a camera-to-screen measurement.
* **Zoom, Teams and Chrome** were not smoke-tested with RustCam. It was verified
  with `ffmpeg` capturing from the DirectShow device; those apps enumerate
  cameras through the same `ICreateDevEnum` path.
* **Audio** was not compared, because RustCam has none.
* **Long-run stability** (hours) and **thermal behaviour** were not measured.
* **Other phones / Android** were not tested against this client; only an iPhone
  (Wi-Fi and USB) and the built-in mock phone were used.

## 5. The watermark

The `using droidcam.app` mark you see in the video is burned in by the **free
tier of the DroidCam phone app**, before the frame ever reaches the PC. It is
part of the pixel data, not an overlay drawn by the desktop client.

RustCam therefore cannot remove it, and will not try to: defeating it would mean
circumventing the developer's paid tier. If you want a clean frame, buy DroidCam
(or the Pro phone app) — or use a phone app that does not watermark, in which
case RustCam's MJPEG transport is the part worth reusing.

## 6. Trademarks and affiliation

DroidCam is a product of Dev47Apps. RustCam is an independent, unofficial client
and is **not affiliated with, endorsed by, or supported by Dev47Apps**. The name
is used only to describe what the program is compatible with. See
[README § License and attribution](README.md#license-and-attribution).
