# mock-phone — fake DroidCam phone for hardware-free testing

A stand-in for the Android DroidCam app: it listens on TCP 4747 (loopback by
default), speaks the v3 MJPEG wire protocol from `ARCHITECTURE.md` section 1,
serves `GET /battery`, logs every camera control command it receives, and
pushes synthetic JPEG frames at a fixed cadence. It exists so the whole
RustCam stack (protocol client, decoder, preview, shm publisher, virtual
camera) can be validated with **no phone attached**.

## Build

From the workspace root (`D:\master\droidcam_rust`):

```powershell
$env:CARGO_TARGET_DIR = "D:\master\droidcam_rust\target\mock-probe"
cargo build -p mock-phone --release
cargo test  -p mock-phone          # 19 unit tests + 3 loopback integration tests
```

## Run it

```powershell
# defaults: 127.0.0.1:4747, 1280x720 cap, 30 fps, jpeg q75, bars pattern
cargo run -p mock-phone --release

# 1080p30 test source with the moving frame counter, 300-frame connections
cargo run -p mock-phone --release -- --width 1920 --height 1080 --fps 30 --pattern counter --frames 300

# print all options
cargo run -p mock-phone --release -- --help
```

Options: `--port --bind --width --height --fps --quality --frames --pattern
--battery --cache-frames` plus the fault-injection flags described below
(`--drop-after --stall-after --stall-ms --slow-start-ms --garbage-frames
--fault-plan`).

* `--width/--height` are the **maximum** resolution the fake phone will serve.
  A client request (`CMD /v3/video/jpg/WxH`) is clamped to them, exactly like a
  real phone capping the stream; the 9-byte handshake always reports what was
  actually served. Default 1280x720; use `--width 1920 --height 1080` for FHD.
* `--frames N` limits **each connection** to N frames, then closes it
  (`0` = unlimited, the default). Useful for finite end-to-end tests.
* `--quality` is the JPEG quality of the generated frames (default 75).
* `--pattern` is `bars` (colour bars + sweep + scanner) or `counter`
  (shifting gradient + big frame counter + moving crosshair).
* `--battery` sets the percentage returned by `GET /battery` (default 87%).
* `--cache-frames` is the pre-encoded animation loop length (default 60,
  i.e. a 2 s loop at 30 fps).

## Fault injection (streaming robustness testing)

Default behaviour is unchanged (no faults). These flags imitate a phone on bad
Wi-Fi; they exist so the client's reconnect/decoder paths can be tested without
a real phone:

| flag | fault |
| --- | --- |
| `--drop-after N` | close the connection with a **TCP RST** (`SO_LINGER 0`, not a FIN) after N frames; `0` = right after the handshake |
| `--stall-after N --stall-ms M` | stop sending for M ms after N frames, then resume on the same connection |
| `--slow-start-ms M` | delay the 9-byte handshake by M ms (a phone whose camera is slow to start) |
| `--garbage-frames N` | inject N corrupt JPEG payloads (short/fake JPEGs, valid `<u32le len>` framing) every 6th frame so the decoder must log and skip them |
| `--fault-plan LIST` | scripted sequence: one comma-separated spec per **video** connection, last entry sticky; battery probes do not consume an entry. Each spec is `none` or clauses joined with `+`: `drop:N`, `stall:N:MS`, `slow:MS`, `garbage:N` |

Examples:

```powershell
# one fault on every connection: RST after 40 frames
cargo run -p mock-phone --release -- --fps 30 --drop-after 40

# one 900 ms Wi-Fi hiccup after 15 frames (connection survives)
cargo run -p mock-phone --release -- --fps 30 --stall-after 15 --stall-ms 900

# slow camera start (client handshake-timeout path)
cargo run -p mock-phone --release -- --fps 30 --slow-start-ms 250

# scripted sequence: normal+drop, normal+drop, stall+drop, garbage+drop, then steady
cargo run -p mock-phone --release -- --fps 30 --width 640 --height 480 --fault-plan `
    "drop:30,drop:20,stall:15:900+drop:60,garbage:8+drop:60,none"
```

The mock log shows what was injected, e.g.:

```text
[1] fault plan entry #3 of 5: stall 15 frames for 900 ms, RST after 60 frames
[1] injecting faults: stall 15 frames for 900 ms, RST after 60 frames
[1] injected stall: no frames for 900 ms after 15 frames
[1] stall over, resuming stream
[1] injected garbage frame 1/8 (1999 bytes)
[1] injected drop: RST after 60 frames (SO_LINGER armed=true)
```

`cargo test -p mock-phone` covers every flag (RST vs FIN detection, stall timing,
slow start, garbage decodability, plan progression, and that a battery probe in
between does not shift the plan).

Requests are parsed from the raw TCP stream with **no delimiters**, matching
how `dcam-proto` writes them (one request per `write`). The server logs:

```text
[1] accepted 127.0.0.1:52344
[1] video 1280x720 @ 30 fps, jpeg q75, pattern=bars (peer 127.0.0.1:52344)
[2] accepted 127.0.0.1:52345
[2] battery request -> 87%
[1] ctl 6 (zoom-in)
[1] zoom -> 2x (re-encoding bank in background)
[1] ctl 3 (white-balance) = daylight
[1] zoom 2x bank ready, streaming it
[stats] 30.0 fps  1.84 Mbit/s | frames 120 (+120)  bytes 0.92 MiB | conns 2 active 1 ctl 2 battery 1
```

Ctrl-C shuts down cleanly: the accept loop stops, worker threads are joined,
a `[summary]` line is printed and the port is released.

## Manual acceptance run (mock phone + probe)

Two terminals from the workspace root:

```powershell
$env:CARGO_TARGET_DIR = "D:\master\droidcam_rust\target\mock-probe"
cargo build -p mock-phone -p probe --release

# terminal 1: fake phone
.\target\mock-probe\release\mock-phone.exe --fps 30 --pattern counter

# terminal 2: 150 frames against it, with controls, battery and a PNG dump
.\target\mock-probe\release\probe.exe --frames 150 --ctl zoom-in --wb daylight --battery `
    --out .\target\mock-probe\probe-frame.png
```

The probe prints the handshake, served resolution, fps (~30), Mbit/s, decode
p50/p95, frame age, dropped frames and exits `0` after 150 frames. The mock
phone log shows the accepted connections, the `ctl` lines and the battery
request.
