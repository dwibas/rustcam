#!/usr/bin/env bash
# RustCam end-to-end verification (Linux) — no phone required.
#
#   ./scripts/verify.sh              # full run (mock phone + virtual camera)
#   ./scripts/verify.sh --skip-vcam  # skip the v4l2loopback/ffmpeg part
#
# Steps mirror scripts/verify.ps1:
#   1. build mock-phone, probe, shm-source, rustcam-v4l2, rustcam (release)
#   2. start mock-phone, run probe: handshake + decoded frames + fps/bitrate
#   3. load v4l2loopback if needed, publish a test pattern into shared
#      memory, run rustcam-v4l2 against it, capture 60 frames with ffmpeg
#      from the loopback device and assert they are live (not frozen)
#
# Exit code 0 = all checks passed.
set -uo pipefail

PORT="${PORT:-4747}"
FRAMES="${FRAMES:-180}"
SKIP_VCAM=0
[[ "${1:-}" == "--skip-vcam" ]] && SKIP_VCAM=1

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$root/target}"
out="$CARGO_TARGET_DIR/release"
failures=()
pids=()

pass() { printf 'ok    %s\n' "$*"; }
fail() { failures+=("$*"); printf 'FAIL  %s\n' "$*"; }
note() { printf '      %s\n' "$*"; }

cleanup() {
    for pid in "${pids[@]:-}"; do
        [[ -n "$pid" ]] && kill "$pid" 2>/dev/null || true
    done
}
trap cleanup EXIT

find_loopback() {
    # Prints /dev/videoN of the device labelled "RustCam Virtual Camera".
    local d name
    for d in /sys/class/video4linux/video*; do
        [[ -e "$d/name" ]] || continue
        name="$(cat "$d/name" 2>/dev/null)"
        if [[ "$name" == "RustCam Virtual Camera" ]]; then
            echo "/dev/${d##*/}"
            return 0
        fi
    done
    return 1
}

wait_port() {
    local i
    for i in $(seq 1 50); do
        if (exec 3<>"/dev/tcp/127.0.0.1/$PORT") 2>/dev/null; then
            exec 3>&- 3<&- || true
            return 0
        fi
        sleep 0.2
    done
    return 1
}

echo "==> building tools (release)"
if ! cargo build --release -p mock-phone -p probe -p shm-source -p rustcam-v4l2 -p rustcam; then
    fail "cargo build failed"
    echo; echo "FAILURES (${#failures[@]}):"; printf '  %s\n' "${failures[@]}"; exit 1
fi

# ------------------------------------------------------------ mock + probe --
echo "==> mock phone + probe"
"$out/mock-phone" --port "$PORT" --fps 30 >"$CARGO_TARGET_DIR/mock-phone.log" 2>&1 &
pids+=($!)
if ! wait_port; then
    fail "mock-phone did not open port $PORT (see mock-phone.log)"
else
    probe_out="$("$out/probe" --host 127.0.0.1 --port "$PORT" --frames "$FRAMES" 2>&1)"
    echo "$probe_out"
    if [[ "$probe_out" =~ frames[[:space:]]*:[[:space:]]*([0-9]+) ]]; then
        got="${BASH_REMATCH[1]}"
        min=$(( FRAMES < 20 ? FRAMES : FRAMES - 20 ))
        [[ "${BASH_REMATCH[0]}" =~ frames ]] # no-op, keep regex groups simple
        if (( got >= min )); then pass "probe decoded $got frames"; else fail "probe decoded only $got frames"; fi
    else
        fail "probe output did not report a frame count"
    fi
    if [[ "$probe_out" =~ ([0-9]{3,4})x([0-9]{3,4}) ]]; then
        pass "resolution ${BASH_REMATCH[1]}x${BASH_REMATCH[2]}"
    fi
    if [[ "$probe_out" =~ fps[^0-9]*([0-9]+(\.[0-9]+)?) ]]; then
        fps="${BASH_REMATCH[1]}"
        awk -v v="$fps" 'BEGIN{exit !(v>=20)}' && pass "fps $fps" || fail "fps too low: $fps"
    fi
    if [[ "$probe_out" =~ bitrate:[[:space:]]*([0-9]+(\.[0-9]+)?)[[:space:]]*Mbit/s ]]; then
        mb="${BASH_REMATCH[1]}"
        awk -v v="$mb" 'BEGIN{exit !(v>=1)}' && pass "bitrate $mb Mbit/s" || fail "bitrate too low: $mb Mbit/s"
    else
        fail "probe output did not report a bitrate"
    fi
fi
kill "${pids[-1]}" 2>/dev/null || true
pids=("${pids[@]:0:${#pids[@]}-1}")

# ------------------------------------------------------------------- vcam --
if [[ "$SKIP_VCAM" == 0 ]]; then
    echo "==> shared memory producer + v4l2loopback virtual camera"
    device="$(find_loopback || true)"
    if [[ -z "$device" ]]; then
        note "no RustCam loopback device yet; registering (loads v4l2loopback)"
        "$CARGO_TARGET_DIR/release/rustcam" --register-vcam || \
            sudo -n "$CARGO_TARGET_DIR/release/rustcam" --register-vcam || \
            sudo modprobe v4l2loopback devices=1 video_nr=42 card_label="RustCam Virtual Camera" || true
        device="$(find_loopback || true)"
    fi
    if [[ -z "$device" ]]; then
        fail "no 'RustCam Virtual Camera' v4l2loopback device (install v4l2loopback-dkms; see docs/LINUX.md)"
    else
        pass "loopback device $device"
        "$out/shm-source" --width 1280 --height 720 --fps 30 >"$CARGO_TARGET_DIR/shm-source.log" 2>&1 &
        pids+=($!)
        sleep 1
        timeout 30 "$out/rustcam-v4l2" --device "$device" --frames 600 >"$CARGO_TARGET_DIR/rustcam-v4l2.log" 2>&1 &
        pids+=($!)
        sleep 1
        avi="$CARGO_TARGET_DIR/vcam_test.avi"
        rm -f "$avi"
        if ffmpeg -hide_banner -loglevel error -f v4l2 -video_size 1280x720 -framerate 30 \
                -i "$device" -frames:v 60 -y "$avi"; then
            probe_info="$(ffprobe -v error -select_streams v:0 -count_frames \
                -show_entries stream=width,height,nb_read_frames -of default=nw=1 "$avi" 2>&1)"
            echo "$probe_info"
            w="$(echo "$probe_info" | sed -n 's/^width=\([0-9]*\)$/\1/p' | head -1)"
            h="$(echo "$probe_info" | sed -n 's/^height=\([0-9]*\)$/\1/p' | head -1)"
            n="$(echo "$probe_info" | sed -n 's/^nb_read_frames=\([0-9]*\)$/\1/p' | head -1)"
            if [[ "${n:-0}" -ge 30 ]]; then pass "ffmpeg captured $n frames (${w}x${h})"; else fail "ffmpeg captured only ${n:-0} frames"; fi
            if [[ "$w" == "1280" && "$h" == "720" ]]; then pass "negotiated 1280x720"; else fail "unexpected size ${w}x${h}"; fi
            f0="$CARGO_TARGET_DIR/vcam_live_0.png"; f1="$CARGO_TARGET_DIR/vcam_live_45.png"
            ffmpeg -hide_banner -loglevel error -i "$avi" -vf "select=eq(n\,0)" -frames:v 1 -y "$f0" 2>/dev/null || true
            ffmpeg -hide_banner -loglevel error -i "$avi" -vf "select=eq(n\,45)" -frames:v 1 -y "$f1" 2>/dev/null || true
            if [[ -f "$f0" && -f "$f1" ]]; then
                if cmp -s "$f0" "$f1"; then
                    fail "captured frames are identical - the virtual camera is serving a frozen image"
                else
                    pass "captured frames are live (frame 0 != frame 45)"
                fi
            else
                fail "could not extract frames for the liveness check"
            fi
        else
            fail "ffmpeg could not capture from $device (see rustcam-v4l2.log)"
            cat "$CARGO_TARGET_DIR/rustcam-v4l2.log" || true
        fi
    fi
fi

cleanup
trap - EXIT
echo
if (( ${#failures[@]} == 0 )); then
    echo "ALL CHECKS PASSED"
    exit 0
fi
echo "FAILURES (${#failures[@]}):"
printf '  %s\n' "${failures[@]}"
exit 1
