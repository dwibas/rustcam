# probe — measure a DroidCam stream

Connects to a real phone (or `mock-phone`), decodes 120+ frames with
`dcam-codec`, and reports measured stream health: handshake, served
resolution, fps, Mbit/s, decode latency percentiles, frame age, dropped
frames. Can send camera controls, query the battery endpoint and dump PNGs.

```powershell
$env:CARGO_TARGET_DIR = "D:\master\droidcam_rust\target\mock-probe"
cargo run -p probe --release -- --help

# against a local mock-phone on 4747
cargo run -p probe --release -- --frames 150 --ctl zoom-in --wb daylight --battery

# against a phone / adb-forwarded port, dump PNGs
cargo run -p probe --release -- --host 127.0.0.1 --port 4747 --width 1280 --height 720 `
    --frames 300 --save-dir .\target\mock-probe\frames --out .\target\mock-probe\last.png
```

Exit codes: `0` requested frames measured, `1` no connection/no frames,
`2` stream stalled or ended before the requested count.

## Reconnect-stress mode

Runs the real `dcam_proto::VideoClient` with `retry = true` against a
`mock-phone` configured with a `--fault-plan`, and reports one line per session,
per-break recovery times, stalls that survived without a reconnect, decode
errors and frame-seq resets.

```powershell
# terminal 1: scripted faults, one entry per video connection
.\target\mock-probe\release\mock-phone.exe --fps 30 --width 640 --height 480 `
    --fault-plan "drop:30,drop:20,stall:15:900+drop:60,garbage:8+drop:60,none"

# terminal 2: exercise all of them and report
.\target\mock-probe\release\probe.exe --reconnect-stress --frames 220 --width 640 --height 480
```

Typical transcript (abridged):

```text
[+  1.329s] episode 1: lost after 30 frames: ... forcibly closed ... (os error 10054)
[+  1.566s] episode 2: connected 640x480
[+  1.599s] recovery after episode 1: 269.9 ms from loss to first frame
[+  3.961s] episode 3: frame gap 933 ms after 15 frames (stall survived, no reconnect)
...
reconnects: 4 session break(s), pre-session losses: 0, connect attempts: 5
frames:     220   decode errors: 8   stalls: 1   seq resets: 4
result:     OK — client recovered after 4 break(s), max loss-to-frame recovery 288.6 ms, no panic/deadlock
```

Exit codes: `0` recovered after every break and reached the frame target, `1`
never recovered (no frames / client thread died), `2` partial run (deadline,
stall, or no faults injected).
