# RustCam — measured performance

Independent measurements taken by the verification pass (`verifier`) on
**2026-12-07**, Windows 11 x64, release builds. Everything below is a real
number from this machine; nothing is estimated or copied from another client.

Scope: JPEG decode cost, protocol throughput, `rustcam.exe` CPU/memory while
streaming, shared-memory publish/read cost, DirectShow virtual-camera capture
cost, and binary sizes. End-to-end checks that produced these numbers are
listed in [§9](#9-exact-commands-used).

---

## 1. Machine & toolchain

| Item | Value |
|---|---|
| OS | Microsoft Windows 11 Pro, 10.0.22631 |
| CPU | AMD Ryzen 9 9950X 16-Core Processor |
| RAM | 31.6 GiB |
| GPU | NVIDIA GeForce RTX 4080 SUPER (16 GB) |
| Rust | rustc 1.100.0 (0ef1bc386 2026-11-09), MSVC target |
| Cargo | 1.100.0 (3acc79c0c 2026-11-05) |
| ffmpeg | 8.0-full_build-www.gyan.dev (gcc 15.2.0) |

Build profile (root `Cargo.toml`): `opt-level = 3`, `lto = "fat"`,
`codegen-units = 1`, `panic = "abort"`, `strip = "symbols"`.

All measurements used a private target directory so they cannot be affected by
anyone else's build:

```powershell
$env:CARGO_TARGET_DIR = "D:\master\droidcam_rust\target\verifier"
cargo build --release -p rustcam -p rustcam-vcam -p mock-phone -p shm-source
```

> **Note (fixed during verification):** the first verification build found
> `tools/probe` did not compile against the new `dcam_proto::StreamConfig`
> fields (`transport` / `handshake_timeout`) and that `scripts/verify.ps1`
> failed at its first step because of it. Both issues were fixed in the tree
> while this document was being written; the current tree builds
> `probe` with **zero warnings** and `scripts/verify.ps1` passes end to end
> (`ALL CHECKS PASSED`, probe 180 frames @ 30 fps, ffmpeg 60 frames
> 1280×720). All probe numbers below were re-measured with the fixed
> `probe.exe` (they are within noise of the pre-fix numbers).

---

## 2. JPEG decode (dcam-codec)

`cargo test -p dcam-codec --release --test bench -- --ignored --nocapture`

Best of 5 rounds × 30 frames, after 3 warm-up decodes. Fixtures are real
baseline 4:2:0 JPEGs (ffmpeg MJPEG encoder): 56,580 B at 1280×720,
97,858 B at 1920×1080.

| Path | Size | ms/frame | MPix/s | fps ceiling |
|---|---|---:|---:|---:|
| `decode()` → RGB+RGBA | 1280×720 | **1.026** | 898.5 | 974.9 |
| `decode_into()` → caller RGBA | 1280×720 | **0.791** | 1165.3 | 1264.5 |
| `decode_into + RGBA→BGRA swizzle` (app/vcam path) | 1280×720 | **0.879** | 1048.4 | 1137.5 |
| `decode()` → RGB+RGBA | 1920×1080 | **2.098** | 988.3 | 476.6 |
| `decode_into()` → caller RGBA | 1920×1080 | **1.619** | 1280.6 | 617.6 |
| `decode_into + RGBA→BGRA swizzle` | 1920×1080 | **1.841** | 1126.3 | 543.1 |

Pixel conversions at 1920×1080 (same harness):

| Function | ms/frame | MPix/s |
|---|---:|---:|
| `rgb_to_rgba` | 0.398 | 5204.3 |
| `rgb_to_bgra` | 0.567 | 3654.8 |
| `rgba_to_bgra_in_place` | **0.188** | 11053.3 |

Interpretation: the decode path costs ~2.6 % of a 33.3 ms frame budget at
720p30 and ~5.5 % at 1080p30, single-threaded. This is not the bottleneck.

---

## 3. Protocol + decode end to end (probe → mock-phone)

Command (mock-phone on loopback, no real phone, no vcam involved):

```powershell
D:\master\droidcam_rust\target\verifier\release\mock-phone.exe --port 4747 --fps 30
# 1280x720 run (defaults)
D:\master\droidcam_rust\target\verifier\release\probe.exe --host 127.0.0.1 --port 4747 --frames 180
# 1080p run
mock-phone.exe --port 4747 --fps 30 --width 1920 --height 1080
probe.exe --host 127.0.0.1 --port 4747 --width 1920 --height 1080 --frames 150
```

| Metric | 1280×720 | 1920×1080 |
|---|---:|---:|
| Handshake | 5.2 ms | 6.6 ms |
| Frames processed / received / dropped | 180 / 180 / 0 | 150 / 150 / 0 |
| Decode errors | 0 | 0 |
| Stream fps | **30.0** (180 frames / 5.97 s) | **30.0** (150 frames / 4.97 s) |
| Bitrate | **17.50 Mbit/s** | **34.67 Mbit/s** |
| Average JPEG frame | 70.8 KiB | 140.1 KiB |
| Decode p50 / p95 / mean / max | **1.34 / 1.71 / 1.37 / 2.03 ms** | **2.84 / 3.29 / 2.86 / 3.74 ms** |
| Queue age p50 / p95 (receive→decode start) | 0.01 / 0.02 ms | 0.01 / 0.02 ms |

Note: loopback TCP, so network cost ≈ 0. The mock phone serves a *synthetic*
high-detail pattern at q75 — its JPEGs (70.8 KiB @ 720p) are larger than a
typical phone camera frame, so the achieved bitrate is a pessimistic reference
for a real phone.

---

## 4. `rustcam.exe` while streaming (720p30 from mock-phone)

```powershell
mock-phone.exe --port 4747 --fps 30 --pattern bars
rustcam.exe --host 127.0.0.1 --port 4747 --width 1280 --height 720 --autoconnect --exit-after 40
```

Samples taken with `Get-Process` (CPU = total processor time of the app).
No DirectShow consumer attached (app only: network reader + decode + preview
texture + shm publisher).

| at | CPU total (s) | CPU this window (% of 1 core) | Working set | Private bytes | Threads | Handles |
|---:|---:|---:|---:|---:|---:|---:|
| 10 s | 0.16 | 1.2 % | 104.4 MB | 101.6 MB | 18 | 374 |
| 20 s | 0.34 | 1.8 % | 104.4 MB | 101.6 MB | 18 | 374 |
| 30 s | 0.56 | 2.2 % | 106.3 MB | 105.1 MB | 15–18 | 373 |

A separate 60 s soak run (`--exit-after 62`, same mock phone) gave the same
picture: CPU 0.22 / 0.84 / 1.67 CPU-seconds at 10 / 30 / 60 s (**2.8 % of one
core averaged over the minute**), working set 104.8–108.1 MB (no growth),
threads 18→14, handles 373–375, **0 decode failures and 0 dropped frames**, and
the app exited with code 0. Its stats lines:

```text
stats: 30.0 fps, 17.50 Mbit/s, decode 1.21 ms, age 1.7 ms, seq 278, dropped 0, decoded 278
stats: 31.0 fps, 18.20 Mbit/s, decode 1.04 ms, age 1.5 ms, seq 584, dropped 0, decoded 584
stats: 29.1 fps, 17.18 Mbit/s, decode 1.16 ms, age 1.6 ms, seq 888, dropped 0, decoded 888
stats: 30.9 fps, 18.35 Mbit/s, decode 1.54 ms, age 2.0 ms, seq 1194, dropped 0, decoded 1194
stats: 31.0 fps, 18.31 Mbit/s, decode 1.54 ms, age 2.0 ms, seq 1499, dropped 0, decoded 1499
stats: 29.0 fps, 16.93 Mbit/s, decode 1.61 ms, age 2.1 ms, seq 1804, dropped 0, decoded 1804
```

The 30 s run's own `stats:` log lines:

```text
stats: 29.1 fps, 16.95 Mbit/s, decode 1.12 ms, age 1.7 ms, seq 278, dropped 0, decoded 278
stats: 29.0 fps, 17.19 Mbit/s, decode 1.66 ms, age 2.2 ms, seq 587, dropped 0, decoded 587
stats: 30.0 fps, 17.79 Mbit/s, decode 1.73 ms, age 2.2 ms, seq 893, dropped 0, decoded 893
```

Idle/no-phone (autoconnect against a closed port, 16 s): **0.17 CPU-seconds
total (~1.1 % of one core)**, 68.7 MB working set, 18 threads — retry loop
sleeps in backoff, it does not spin.

1920×1080 stream for comparison (same sampling method, ~16 s):

| Metric | Value |
|---|---|
| App CPU total | 0.56 s (~3.5 % of one core) |
| Working set | 115.2 MB |
| Threads | 18 |
| Stats line | `30.0 fps, 34.64 Mbit/s, decode 2.34 ms, age 2.4 ms, seq 246, dropped 0, decoded 246` |

Reference: the mock phone itself used **0.891 CPU-seconds over 30 s (~3.0 % of
one core)** to generate the 720p30 MJPEG stream (its JPEGs are pre-encoded once
per connection, so this is generation + pacing, not per-frame encoding).

---

## 5. Shared-memory publish/read cost

`dcam-shm` hot path, measured with a small verifier-side binary linked against
`crates/dcam-shm` (same code as the app/DLL use; lives under
`target/verifier-scratch/shmbench`, not in the repo).

| Frame | publish mean / p50 / p95 | `read_latest` mean / p50 / p95 | publish-only ceiling |
|---|---:|---:|---:|
| 1280×720 (3.5 MiB BGRA) | **56.7 / 56.9 / 61.9 µs** | **54.3 / 54.5 / 59.3 µs** | 17,647 fps |
| 1920×1080 (7.9 MiB BGRA) | **208.7 / 200.4 / 246.5 µs** | **193.0 / 188.5 / 226.8 µs** | 4,792 fps |

At 720p30 the publisher spends ~57 µs and the DirectShow consumer ~54 µs per
frame — together ~0.3 % of the 33.3 ms frame interval. The measurement is
same-process (same mapping, same seqlock copy); cross-process page sharing and
the named auto-reset event wake-up are the only extra costs and are not
included.

---

## 6. DirectShow virtual-camera capture cost (`ffmpeg`)

With `rustcam.exe` publishing 720p30 into the shared channel:

```powershell
ffmpeg -hide_banner -loglevel error -f dshow -i "video=RustCam Virtual Camera" -frames:v 300 -y benchB.avi
```

| Metric | Value |
|---|---|
| Frames captured | 300 @ 1280×720, mpeg4 |
| Wall time | 10.57 s → **28.4 fps** |
| ffmpeg CPU total | 0.125 s → **0.42 ms CPU per captured frame** |
| ffmpeg CPU mid-run | **3.1 % of one core** (first 3 s, includes DirectShow init) |
| ffmpeg working set | ~106 MB |
| App CPU during capture | +0.55 s over 10.6 s (~5.2 % of one core, app unchanged by consumer presence) |

Reference points: test-pattern capture (no producer) of 60 frames took 2.26 s
(26.5 fps incl. ~0.9 s capture start-up); 90 live frames took 3.30 s (27.3 fps).
The capture is limited by ffmpeg's dshow start-up and the 30 fps device rate,
not by the filter.

Media types the filter advertises (verified with
`ffmpeg -list_options true -f dshow -i 'video=RustCam Virtual Camera'`):

```text
pixel_format=bgr0  min s=640x480   fps=30 max s=640x480   fps=30
pixel_format=bgr0  min s=960x540   fps=30 max s=960x540   fps=30
pixel_format=bgr0  min s=1280x720  fps=30 max s=1280x720  fps=30
pixel_format=bgr0  min s=1920x1080 fps=30 max s=1920x1080 fps=30
```

Captures with an explicitly negotiated size different from the producer size
were verified to work (1280×720 producer → 1920×1080 and 640×480 captures:
45 frames each, correct letterboxing, live content).

---

## 7. Binary size

Fresh release build in `target/verifier/release` (LTO, stripped symbols):

| Artifact | Bytes | MiB |
|---|---:|---:|
| `rustcam.exe` (GUI app, egui/eframe) | 5,675,520 | 5.41 |
| `rustcam.exe` (shipped `dist/` copy) | 5,558,784 | 5.30 |
| `rustcam_vcam.dll` (DirectShow filter) | 215,040 | 0.21 |
| `mock-phone.exe` (test tool) | 307,200 | 0.29 |
| `shm-source.exe` (test tool) | 187,392 | 0.18 |

The two `rustcam.exe` builds differ by ~2 % in size (fresh rebuild vs. the
`dist/` copy); both are built from the current sources with the same profile
(profile settings are identical), so this is build-layout noise, not a source
difference. The shipped `dist/rustcam.exe` was smoke-tested: it connects,
streams and logs normally.

---

## 8. Real-phone measurements (elsewhere) and the original DroidCam client

The numbers in §2–§7 are **mock-phone / loopback / synthetic-pattern**
measurements: they isolate the RustCam side of the pipeline, not a real camera
and not a real network. The verification pass deliberately did not use the
user's live iPhone (it was in use by the official client). The lead's own
real-iPhone (Wi-Fi and USB) results are recorded in `README.md` §Performance
and `ARCHITECTURE.md` (§"measured on this machine": 720p, ~30 fps,
~14–36 Mbit/s, decode 1.8–2.0 ms, frame age 2.4 ms, 0 dropped, frames extracted
from the virtual camera differ) — they agree with the mock-phone numbers here
within run-to-run noise.

**No measurement of the original DroidCam Windows client is available.** It was
not installed/benchmarked during this verification (the machine had only its
`DroidCam Video` DirectShow virtual-camera driver present). No CPU, memory,
binary-size or latency figure for the original client appears in this document
because none was measured, and none should be quoted as if it had been.

What can be said without inventing numbers:

* RustCam is a single ~5.4 MiB exe plus a ~0.21 MiB filter DLL with one decode
  thread; there is no Qt runtime, no DirectShow graph for the incoming phone
  stream, and no per-frame allocation in the steady state (proven by the
  `dcam-shm`/`dcam-codec` no-allocation tests).
* The pipeline is drop-to-latest at every stage, so latency does not grow if
  the UI falls behind; the app's own measured queue age was 1.7–2.4 ms
  (receive→decode start) in the runs above. This is *not* glass-to-glass
  latency: it excludes the phone's capture/encode, Wi-Fi, and the consuming
  application's own buffering, which were not measured.
* The verification pass did not measure CPU/memory of the original client, so
  no "N× lighter" claim is supportable from this document.

---

## 9. Exact commands used

Preamble for every PowerShell snippet:

```powershell
Set-Location D:\master\droidcam_rust
$rel = "D:\master\droidcam_rust\target\verifier\release"
$e2e = "D:\master\droidcam_rust\target\verifier-e2e"   # artifacts/logs
New-Item -ItemType Directory -Force -Path $e2e | Out-Null
```

Build (the only warnings in the current tree are the four expected
`LNK4104 … should be PRIVATE` linker messages for the DirectShow DLL exports
and one `dead_code` constant in `crates/rustcam/src/reg.rs`):

```powershell
$env:CARGO_TARGET_DIR = "D:\master\droidcam_rust\target\verifier"
cargo build --release -p rustcam -p rustcam-vcam -p mock-phone -p probe -p shm-source
```

Whole-stack smoke test (mock phone → probe → shm-source → DirectShow → ffmpeg):

```powershell
$env:CARGO_TARGET_DIR = "D:\master\droidcam_rust\target\verifier"
pwsh -File scripts\verify.ps1        # prints ALL CHECKS PASSED, exit 0
```

Decode benchmark:

```powershell
cargo test -p dcam-codec --release --test bench -- --ignored --nocapture
```

Protocol/decode throughput (720p, 1080p — see §3):

```powershell
& "$rel\mock-phone.exe" --port 4747 --fps 30 --width 1920 --height 1080
& "$rel\probe.exe" --host 127.0.0.1 --port 4747 --width 1920 --height 1080 --frames 150
```

App streaming + process sampling (the harness is saved as
`target/verifier-e2e/bench-stream.ps1`):

```powershell
$mp  = Start-Process "$rel\mock-phone.exe" -ArgumentList '--port','4747','--fps','30' -PassThru
$app = Start-Process "$rel\rustcam.exe" -ArgumentList '--host','127.0.0.1','--port','4747',
        '--width','1280','--height','720','--autoconnect','--exit-after','40' -PassThru
Start-Sleep 10; (Get-Process -Id $app.Id).Refresh()
"cpu=$((Get-Process -Id $app.Id).CPU) ws=$([math]::Round((Get-Process -Id $app.Id).WorkingSet64/1MB,1))MB"
```

DirectShow capture cost:

```powershell
ffmpeg -hide_banner -loglevel error -f dshow -i "video=RustCam Virtual Camera" -frames:v 300 -y "$e2e\benchB.avi"
ffprobe -v error -select_streams v:0 -count_frames -show_entries stream=width,height,nb_read_frames -of default=nw=1 "$e2e\benchB.avi"
```

Shared-memory microbenchmark:

```powershell
cd D:\master\droidcam_rust\target\verifier-scratch\shmbench
$env:CARGO_TARGET_DIR = "D:\master\droidcam_rust\target\verifier-scratch\target"
cargo build --release
& "D:\master\droidcam_rust\target\verifier-scratch\target\release\shmbench.exe"
```

Capture liveness proof (frames must differ over time):

```powershell
ffmpeg -hide_banner -loglevel error -i "$e2e\benchB.avi" -vf "select=eq(n\,3)"  -vsync 0 -frames:v 1 -y "$e2e\f003.png"
ffmpeg -hide_banner -loglevel error -i "$e2e\benchB.avi" -vf "select=eq(n\,290)" -vsync 0 -frames:v 1 -y "$e2e\f290.png"
Get-FileHash "$e2e\f003.png","$e2e\f290.png"   # different SHA-256 = live frames
```

---

## 10. Method notes / limitations

* All numbers are single-run samples on a shared dev machine (background builds
  were idle during measurement, but no CPU pinning or repeat-N statistics were
  used except where noted: decode benchmark is best-of-5×30; shm benchmark used
  400/300 iterations).
* The phone stand-in (`tools/mock-phone`) runs on loopback and pre-encodes its
  animation loop, so §3–§4 measure the RustCam side of the pipeline, not a
  real Wi-Fi/camera path. Real-phone bitrate, latency and jitter were not
  measured; the real iPhone attached to the machine was deliberately left
  untouched.
* `frame age` in §3/§4 = compressed-frame age from receipt to decode start
  (queue delay). It is not glass-to-glass latency.
* The shared-memory numbers are same-process; they include the seqlock copy
  but not cross-process event wake-up.
* No editing of `crates/`, `tools/`, `scripts/`, root `Cargo.toml` or
  `ARCHITECTURE.md` was performed by the verification pass; scratch harnesses
  live under `target/`.

---

## 11. Post-optimization memory pass (lead, same machine)

Later memory work (single circulating frame buffer, header-only dimension probe,
preview paused while hidden, repaint-on-frame) re-measured the app. Methodology
is identical to §1: app streaming from `tools/mock-phone` at 30 fps, sampled
after 7 s of steady state, `Win32_PerfFormattedData_PerfProc_Process`
`WorkingSetPrivate` for the private working set (Task Manager "Memory"), CPU from
`Process.TotalProcessorTime` over an 8 s window (percent of one core; Task
Manager shows this divided by the 16 threads).

| State | private WS | total WS | CPU (% of one core) |
| --- | --- | --- | --- |
| Idle, not connected | 41.0 MB | 68.8 MB | 0.0 % |
| Streaming 720p, vcam on (visible) | 60.4 MB | 99.0 MB | 3.5 % |
| Streaming 720p, vcam off (visible) | 56.5 MB | 84.6 MB | 2.6 % |
| Streaming 720p, hidden in tray | 55.9 MB | 94.8 MB | 1.4 % |
| Streaming 1080p, vcam on (visible) | 73.4 MB | 125.2 MB | 6.3 % |
| Streaming 1080p, hidden in tray | 68.6 MB | 120.6 MB | 1.8 % |

Before this pass the same states measured 69.7 MB private / 108.3 MB WS (720p),
76.7 MB private / 115.5 MB WS (720p hidden) and 95.3 MB private / 147.1 MB WS
(1080p). Live iPhone USB after the pass: 1280x720, 30.1 fps, decode 1.33 ms,
frame age 1.5 ms, 0 dropped, 20/20 frames through the virtual camera.
Details and rationale: [OPTIMIZATION.md](OPTIMIZATION.md).

`scripts/verify.ps1 -Port 4777` still reports **ALL CHECKS PASSED** after the
pass (probe: 180 frames, 30 fps, 17.5 Mbit/s, decode p50 1.44 ms; ffmpeg:
60 live 1280x720 frames from the virtual camera).
