#!/usr/bin/env bash
# RustCam build script (Linux) — produces dist/rustcam + dist/rustcam-v4l2.
#
#   ./scripts/build.sh            # release build into dist/
#   ./scripts/build.sh --debug    # debug build into dist/
#
# Prerequisites: Rust stable, plus the X11/Wayland dev libraries eframe's
# glow backend links against (see docs/LINUX.md).
set -euo pipefail

profile=release
release_flag=--release
if [[ "${1:-}" == "--debug" ]]; then
    profile=debug
    release_flag=
fi

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$root/target}"

echo "==> cargo build -p rustcam -p rustcam-v4l2 $release_flag"
# shellcheck disable=SC2086
cargo build -p rustcam -p rustcam-v4l2 $release_flag

out="$CARGO_TARGET_DIR/$profile"
dist="$root/dist"
mkdir -p "$dist"

for f in rustcam rustcam-v4l2; do
    if [[ ! -f "$out/$f" ]]; then
        echo "missing build artifact: $out/$f" >&2
        exit 1
    fi
    cp -f "$out/$f" "$dist/$f"
done

echo
echo "dist/:"
ls -lh "$dist"/rustcam "$dist"/rustcam-v4l2
echo
echo "Next steps (see docs/LINUX.md):"
echo "  sudo modprobe v4l2loopback devices=1 video_nr=42 card_label=\"RustCam Virtual Camera\""
echo "  ./dist/rustcam --register-vcam   # or load the module as above"
echo "  ./dist/rustcam                   # run the app"
