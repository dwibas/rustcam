# Memory & CPU optimization pass (after the tray feature)

This is the follow-up to the user report *"original DroidCam uses ~69 MB, RustCam
77.5 MB; DroidCam 1-2 % CPU, RustCam 0.1-0.3 %"*. CPU was already fine; the gap was
RAM. This pass cuts the streaming footprint by roughly **one third** and passive
CPU (window hidden in the tray) to ~0.1 % Task Manager.

All numbers below were measured on this machine (Windows 11 x64, Ryzen 9 9950X,
RTX 4080 SUPER, 16-thread CPU) with the app streaming from `tools/mock-phone`
at 30 fps unless stated otherwise. "private" is the Task Manager *Memory* column
(private working set); "WS" is total working set; CPU is per **one** core, so
Task Manager divides it by the 16 threads.

## Before / after (720p, virtual camera publishing)

| State | Before (private / WS) | After (private / WS) | Saved |
| --- | --- | --- | --- |
| Idle, not connected | 41.0 / 68.8 MB | 41.0 / 68.8 MB | — |
| Streaming 720p, vcam ON | 69.7 / 108.3 MB | **60.4 / 99.0 MB** | ~9 MB private, ~9 MB WS |
| Streaming 720p, vcam OFF | 70.2 / 98.3 MB | **56.5 / 84.6 MB** | ~14 MB private |
| Streaming 720p, hidden in tray | 76.7 / 115.5 MB | **55.9 / 94.8 MB** | ~21 MB private |
| Streaming 1080p, vcam ON | 95.3 / 147.1 MB | **73.4 / 125.2 MB** | ~22 MB private, ~22 MB WS |
| Streaming 1080p, hidden | not measured | **68.6 / 120.6 MB** | — |

CPU (visible, streaming 720p): ~3.5 % of one core → **~0.2 %** in Task Manager.
CPU (hidden in tray, streaming continues): ~1.4 % of one core → **~0.09 %** Task
Manager; most of that is JPEG decode + the shm publish, which cannot be skipped
while the virtual camera is in use.

Reference: the user measured the original DroidCam client at **~69 MB / 1-2 %
CPU** on the same machine. RustCam now sits at ~56-60 MB / ~0.2 % while streaming,
and ~41 MB when idle.

## Where the memory was going

At 720p, one RGBA frame is 3.7 MB (1080p: 8.3 MB). The old pipeline kept:

1. decode output buffer (RGBA) — 3.7 MB
2. a second full-size BGRA staging buffer for the shm publish — 3.7 MB
3. up to two preview buffers cycling between decoder and GUI — 3.7-7.4 MB
4. the codec's internal `decode()` buffers (RGB + RGBA) allocated on the first
   frame because the size was unknown — 6.4 MB at 720p, **14.5 MB at 1080p**
5. a transient `ColorImage` per upload plus the GPU texture — 3.7 MB + 3.7 MB
6. the 3-slot shared-memory mapping — 11.1 MB of *shared* pages (WS only; this
   is also mapped in the consuming app, e.g. Zoom/ffmpeg)

## What changed

1. **One circulating frame buffer** (`crates/rustcam/src/pipeline.rs`).
   The decoder writes RGBA into the buffer, converts it in place to BGRA
   (`dcam_codec::rgba_to_bgra_in_place`), publishes it to shared memory, then
   passes the *same* buffer to the preview slot; the GUI uploads and recycles it.
   Removed the separate BGRA staging buffer and the second resident preview
   buffer. The GUI now handles both RGBA and BGRA frames (`PreviewFrame::bgra`).
2. **Header-only dimension probe** (`crates/dcam-codec/src/lib.rs`:
   `probe_dimensions`). The pipeline sizes its buffer from a JPEG marker scan and
   only ever calls `decode_into`, so the codec's internal RGB/RGBA buffers are
   never allocated. This was the biggest 1080p win (~14 MB).
3. **Preview paused while hidden** (`Pipeline::set_preview_wanted`). With the
   window in the tray nothing consumes preview frames, so the decoder skips
   publishing them; the virtual-camera path is unaffected (verified by capturing
   frames with ffmpeg while hidden). The app also drops the GPU texture on hide
   and on disconnect.
4. **Repaint on frame arrival instead of polling** (`Pipeline::set_wake` +
   `egui::Context::request_repaint`). The UI used to ask for a repaint every
   8 ms, i.e. it rendered at display refresh rate even at 30 fps. Now it repaints
   when a frame is decoded; the 250 ms timer only refreshes status/battery and
   covers a stalled stream. Cuts GPU/CPU work on high-refresh displays.
5. Buffers are released when a resolution drops or the session ends
   (`resize_buf` shrinks oversized allocations; decode thread and its buffer die
   with the pipeline).

## Deliberately not done

* **2 shared-memory slots instead of 3.** It would save 3.7 MB WS at 720p
  (8.3 MB at 1080p) in both the app and the consumer, but shared-mapping pages
  are not part of the private-working-set number the user compares, and the
  change would require revisiting the frozen dcam-shm layout/version and
  rebuilding the DLL. Triple buffering also avoids torn-read retries entirely.
  Left as a documented option.
* **Downscaled preview texture.** Would save a few MB of VRAM but visibly soften
  the preview; not worth it.
* **Trimming the process working set** (`EmptyWorkingSet`). Makes the number look
  smaller while forcing page faults later — dishonest and harmful.

## Verification

* `cargo test --workspace --release` — all suites green (codec now has
  `probe_dimensions`; app has the new tests for in-place BGRA and flips).
* `pwsh -NoProfile -File scripts\verify.ps1 -Port 4777` — **ALL CHECKS PASSED**
  (probe 180 frames, 30 fps, 17.5 Mbit/s, decode p50 1.44 ms; ffmpeg captured
  60 live frames from the virtual camera).
* Live iPhone over USB with the optimized build: 1280x720, 30.1 fps,
  decode 1.33 ms, frame age 1.5 ms, 0 dropped, 20/20 frames captured through the
  virtual camera.
* Hidden-to-tray capture: 20/20 frames while the window was hidden, so closing to
  the tray does not stop the webcam.

## Reproducing the measurement

```powershell
# mock phone + app, sample private working set and CPU over 8 s
$app = Start-Process .\dist\rustcam.exe -ArgumentList '--host','127.0.0.1','--autoconnect' -PassThru
Start-Sleep 7
$p0 = Get-Process -Id $app.Id; $c0 = $p0.CPU
Start-Sleep 8
$p1 = Get-Process -Id $app.Id; $c1 = $p1.CPU
$tm = Get-CimInstance Win32_PerfFormattedData_PerfProc_Process -Filter "IDProcess=$($app.Id)"
"privateWS = {0:N1} MB, CPU = {1:N2} % of one core" -f ($tm.WorkingSetPrivate/1MB), (($c1-$c0)/8*100)
```

## Remaining known costs

* Every frame is JPEG-decoded (MJPEG is what DroidCam sends): ~1.3-2.0 ms at 720p,
  which dominates streaming CPU. H.264 would need a different phone app/protocol.
* ~41 MB idle is mostly eframe/OpenGL/winit plus the window's textures; the
  preview texture and frame buffers are only allocated while streaming.
* Audio (Speex) is still not implemented, so there is no audio path to optimise.
