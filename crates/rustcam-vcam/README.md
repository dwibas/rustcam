# rustcam-vcam — "RustCam Virtual Camera" DirectShow source filter

In-process DirectShow **push-source** filter (a DLL) written in Rust. It
registers as a video input device named **"RustCam Virtual Camera"**, so any
DirectShow application (Zoom, Teams, Chrome, OBS, ffmpeg, …) can select it as a
webcam.

Frames come from the `dcam-shm` shared-memory channel published by the
`rustcam` app (BGRA8, 30 fps). When no producer is running, the filter emits an
animated colour-bar test pattern, so the device always works and is always
testable. If the phone/app resolution differs from the negotiated DirectShow
size, frames are letterboxed (nearest-neighbour) into the negotiated size —
the pin media type is never renegotiated mid-stream.

| | |
| --- | --- |
| Filter CLSID | `{7C4F1A20-3C2B-4C61-9ABC-91F0A2D5E001}` |
| Category | `CLSID_VideoInputDeviceCategory` (`{860BB310-5D01-11d0-BD3B-00A0C911CE86}`) |
| Friendly name | `RustCam Virtual Camera` |
| Media type | `MEDIATYPE_Video` / `MEDIASUBTYPE_RGB32` / `FORMAT_VideoInfo`, 30 fps, `BI_RGB`, 32 bpp |
| Sizes | 640x480, 960x540, 1280x720, 1920x1080 (default: shm producer size, else 1280x720) |
| Exports | `DllGetClassObject`, `DllCanUnloadNow`, `DllRegisterServer`, `DllUnregisterServer` |

## Build

```powershell
$env:CARGO_TARGET_DIR = "D:\master\droidcam_rust\target\vcam-filter"
cargo build -p rustcam-vcam --release
```

Output: `target\vcam-filter\release\rustcam_vcam.dll`.

The crate is `crate-type = ["cdylib", "rlib"]`; the `rlib` exists so the
`register`/`unregister`/`device_probe` examples (and the `rustcam` app) can call
the registration helpers directly.

## Register (per-user, no elevation)

```powershell
cargo run -p rustcam-vcam --example register        # finds the release DLL
cargo run -p rustcam-vcam --example unregister      # removes the keys
```

This writes, under `HKCU\Software\Classes` (COM merges HKCU into `HKCR`, and
DirectShow's system device enumerator walks `HKCR\CLSID\{category}\Instance`):

```
CLSID\{7C4F1A20-...}\(default)                     = "RustCam Virtual Camera"
CLSID\{7C4F1A20-...}\InprocServer32\(default)      = <absolute path to rustcam_vcam.dll>
CLSID\{7C4F1A20-...}\InprocServer32\ThreadingModel = "Both"
CLSID\{860BB310-...}\Instance\{7C4F1A20-...}\FriendlyName = "RustCam Virtual Camera"
CLSID\{860BB310-...}\Instance\{7C4F1A20-...}\CLSID        = "{7C4F1A20-...}"
CLSID\{860BB310-...}\Instance\{7C4F1A20-...}\FilterData   = REGFILTER2 v2 blob
```

`DllRegisterServer` (used by `regsvr32`) tries HKLM first and falls back to HKCU
when it is not elevated, so **no admin rights are required**.

Check the keys with:

```powershell
reg query "HKCU\Software\Classes\CLSID\{7C4F1A20-3C2B-4C61-9ABC-91F0A2D5E001}" /s
reg query "HKCU\Software\Classes\CLSID\{860BB310-5D01-11d0-BD3B-00A0C911CE86}\Instance\{7C4F1A20-3C2B-4C61-9ABC-91F0A2D5E001}" /s
```

## Verify — acceptance commands

List devices (the virtual camera must appear):

```powershell
ffmpeg -hide_banner -list_devices true -f dshow -i dummy
# [dshow @ ...] "RustCam Virtual Camera" (video)
# [dshow @ ...]   Alternative name "@device_sw_{860BB310-5D01-11D0-BD3B-00A0C911CE86}\{7C4F1A20-3C2B-4C61-9ABC-91F0A2D5E001}"
```

Capture 30 frames of the test pattern:

```powershell
ffmpeg -hide_banner -f dshow -i video="RustCam Virtual Camera" -frames:v 30 -y D:\master\droidcam_rust\target\vcam_test.avi
```

Inspect the result:

```powershell
ffprobe -v error -show_entries stream=width,height,nb_frames -of default=nw=1 D:\master\droidcam_rust\target\vcam_test.avi
# width=1280
# height=720
# nb_frames=30
```

`ffprobe` reports the AVI-encoded stream (`mpeg4`/`yuv420p` by default). For raw
pixels use `-c:v rawvideo -pix_fmt 0rgb` or extract a frame:

```powershell
ffmpeg -hide_banner -f dshow -i video="RustCam Virtual Camera" -frames:v 1 -y frame.png
```

### With the shared-memory producer (end-to-end)

```powershell
# terminal 1: publish a synthetic 720p pattern into the shm channel
cargo run -p shm-source -- --width 1280 --height 720 --fps 30 --seconds 10

# terminal 2: capture; the frames now come from shared memory, not the test pattern
ffmpeg -hide_banner -f dshow -i video="RustCam Virtual Camera" -frames:v 30 -y D:\master\droidcam_rust\target\vcam_shm_test.avi
```

Stop the producer and capture again: after ~1.5 s the animated fallback pattern
takes over, so capture never freezes.

## Diagnostics

`examples/device_probe.rs` exercises registration, `ICreateDevEnum`, the device
moniker, the filter's pin and `IAMStreamConfig` without ffmpeg:

```powershell
cargo run -p rustcam-vcam --example device_probe
```

## Implementation notes

```
src/
  lib.rs          DLL exports (DllGetClassObject/DllCanUnloadNow/DllRegisterServer/DllUnregisterServer), COM object counter
  filter.rs       IBaseFilter + IMediaFilter + IPersist  ("VirtualCamera")
  pin.rs          IPin + IAMStreamConfig + IKsPropertySet (output pin "Video")
  enums.rs        IEnumPins / IEnumMediaTypes
  factory.rs      IClassFactory
  state.rs        shared filter/pin state (mutexes), streaming thread lifetime
  stream.rs       streaming thread: allocator samples -> IMemInputPin::Receive, 30 fps pacing, timestamps
  source.rs       test-pattern generator + letterbox scaler + frame-source selection
  shm_source.rs   dcam-shm consumer (feature "shm", enabled by default)
  media_type.rs   AM_MEDIA_TYPE / VIDEOINFOHEADER construction, deep copies, VIDEO_STREAM_CONFIG_CAPS
  registration.rs HKCU/HKLM registry registration
  guids.rs        CLSIDs/media-type GUIDs not exposed by the windows crate
  com_util.rs     SendCom wrapper, lock helper, object/lock counters
```

Key DirectShow behaviours implemented:

* A push source creates the allocator itself: `CoCreateInstance(CLSID_MemoryAllocator)`,
  `SetProperties` (3 buffers), then hands it to the downstream pin with
  `IMemInputPin::NotifyAllocator` before delivering samples.
* `IKsPropertySet` on the pin reports `PIN_CATEGORY_CAPTURE` — ffmpeg's dshow
  input filters pins by this property, so it is mandatory, not optional.
* The filter answers `IAgileObject`/`IMarshal` through the `#[implement]`
  generated free-threaded-marshaler path; registration says `ThreadingModel=Both`.
* `Run` starts the streaming thread (the graph manager normally transitions
  Stopped → Paused → Running, so the thread starts from `Paused` too). `Stop`
  decommits the allocator, joins the thread and drops the shared-memory consumer
  (so the app may recreate/grow the channel).
* `DllCanUnloadNow` returns `S_FALSE` while any filter/pin/enumerator/factory
  object is alive or `LockServer(TRUE)` is in effect.

### Safety / FFI conventions

* Every COM out-parameter that holds an interface pointer is written with
  `std::ptr::write`, never assigned — C callers pass uninitialised storage, and
  a Rust assignment would drop the previous garbage value (this was a real
  crash: `IEnumPins::Next` calling `Release` on stack garbage).
* `AM_MEDIA_TYPE`/`VIDEOINFOHEADER` returned to DirectShow are `CoTaskMemAlloc`ed;
  the caller frees them with `CoTaskMemFree` per the COM contract.
* `unsafe` is confined to FFI/COM modules and every block has a `// SAFETY:`
  comment.

## Limitations / known risks

* The DLL is x64 only (matching the app).
* No audio pin (video only).
* No DirectShow property pages (`ISpecifyPropertyPages` not implemented) — the
  `show_video_device_dialog` ffmpeg option is unusable, everything else works.
* The filter is a "Both"-threading in-proc server; it is not a WDM kernel
  driver, so Windows' camera privacy settings ("Camera access") do not gate it —
  like OBS/NVIDIA virtual cameras, this is a user-mode filter.
* `cargo`'s workspace release profile uses `panic = "abort"`; a panic inside the
  DLL aborts the host process rather than unwinding across the COM boundary
  (deliberate: unwinding into C++ is undefined behaviour).
