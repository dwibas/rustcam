# RustCam on Linux

RustCam runs natively on Linux (x86-64): the same egui app, the same
DroidCam wire protocol (Wi-Fi, Android `adb` USB, iPhone `usbmux` USB), and a
virtual camera other apps can open — implemented with a
[v4l2loopback](https://github.com/umlaeute/v4l2loopback) kernel device
instead of a DirectShow filter.

```text
iPhone / Android ──Wi-Fi or USB──►  rustcam (GUI)
                                      │  dcam-shm (POSIX shared memory)
                                      ▼
                                 rustcam-v4l2 ──► /dev/video42 "RustCam Virtual Camera"
                                      │
                        OBS / Zoom / Chrome / Teams / ffmpeg (v4l2)
```

Architecture mirrors Windows: the app is the single shared-memory producer;
a separate consumer process pumps frames into the camera device. On Windows
that consumer is the DirectShow DLL loaded inside the capturing app; on
Linux it is the small `rustcam-v4l2` daemon, which the GUI spawns
automatically while streaming (and stops on disconnect/exit).

## Install the prerequisites

```bash
# Rust (if you don't have it): https://rustup.rs
# Build-time libraries for the egui/glow window backends:
sudo apt install pkg-config libx11-dev libxcb1-dev libxkbcommon-dev \
                 libwayland-dev libgl1-mesa-dev
# The virtual camera kernel module:
sudo apt install v4l2loopback-dkms
# Optional, for testing/verification:
sudo apt install ffmpeg v4l-utils
```

## Build

```bash
./scripts/build.sh            # release → dist/rustcam + dist/rustcam-v4l2
./scripts/build.sh --debug
```

## Set up the virtual camera (one time)

The loopback device is a kernel object, so loading it needs root. The app's
**Install virtual camera** button (and `rustcam --register-vcam`) tries
`modprobe` directly and then `sudo -n modprobe` (passwordless sudo only).
If sudo wants a password, run it from a terminal — that's the reliable path:

```bash
sudo modprobe v4l2loopback devices=1 video_nr=42 \
    card_label="RustCam Virtual Camera"
./dist/rustcam --register-vcam     # idempotent; verifies/loads as above
```

Make it persistent across reboots and let your user open the device:

```bash
printf 'options v4l2loopback devices=1 video_nr=42 card_label="RustCam Virtual Camera"\n' \
    | sudo tee /etc/modprobe.d/rustcam-v4l2.conf
echo v4l2loopback | sudo tee /etc/modules-load.d/rustcam-v4l2.conf
printf 'SUBSYSTEM=="video4linux", KERNEL=="video42", GROUP="video", MODE="0660"\n' \
    | sudo tee /etc/udev/rules.d/99-rustcam-v4l2.rules
sudo usermod -aG video "$USER"    # then log out/in
sudo udevadm trigger              # apply the rule without a reboot
```

Notes:

* Do **not** add `exclusive_caps=1`: that makes the node announce only
  Video Output, and capture apps then cannot open it as a camera.
* `rustcam --unregister-vcam` unloads the module (`rmmod v4l2loopback`);
  stop apps using the camera first.
* Unlike Windows (per-user HKCU registration), the loopback device is
  system-wide once loaded.

## Run

```bash
./dist/rustcam
```

Then connect as usual (same flow as Windows):

| Phone | Transport | How |
| --- | --- | --- |
| iPhone | Wi-Fi | Enter the IP shown in DroidCam. |
| iPhone | USB | Install `usbmuxd` (`sudo apt install usbmuxd`), plug in, trust the computer, open DroidCam, press **USB**. RustCam speaks to `/var/run/usbmuxd` directly. |
| Android | Wi-Fi | Enter the IP. |
| Android | USB | `sudo apt install android-tools-adb`, enable USB debugging, press **USB** (runs `adb forward`). |

While streaming with *Publish frames* on, the app spawns `rustcam-v4l2`
(next to the `rustcam` binary — keep the two files together). Pick
**RustCam Virtual Camera** (`/dev/video42`) in your video app. The daemon
log goes to `~/.config/RustCam/rustcam-vcam.log`; the app log/settings live
in `~/.config/RustCam/` (`$XDG_CONFIG_HOME` is honoured).

Scripting flags are the same as on Windows (`--host`, `--port`, `--width`,
`--height`, `--autoconnect`, `--usb`, `--no-vcam`, `--exit-after`,
`--register-vcam` / `--unregister-vcam`).

### Running the daemon by hand

```bash
./dist/rustcam-v4l2 [--device /dev/video42] [--width 1280] [--height 720]
                    [--fps 30] [--frames N] [--timeout SECS]
                    [--test-pattern] [--log-file PATH]
ffmpeg -f v4l2 -i /dev/video42 -frames:v 60 out.avi
```

With no producer attached it serves an animated test pattern (same contract
as the DirectShow filter), so captures never freeze. The device format is
negotiated once at startup (`BGR32` if offered — byte-identical to the
channel — else `RGB32` with an R/B swizzle); differently-sized frames are
nearest-neighbour resampled, never renegotiated mid-stream.

## Verify (no phone needed)

```bash
./scripts/verify.sh    # mock phone → probe → shm → v4l2loopback → ffmpeg
```

## Linux differences / limitations

* **No system tray.** Closing the window quits (or minimises, if the tray
  toggle was on and no tray is available the checkbox is disabled). Relaunch
  behaviour is unchanged: a second launch signals the running instance.
* **No audio** — same as Windows (MJPEG video only).
* Shared-memory objects are named per-user (`/local.rustcam.frame.v1.<uid>`
  in `/dev/shm`), mirroring the per-session `Local\` Windows objects. A
  stale file after a crash is harmless: the next launch reuses it. To force
  a clean state: `rm /dev/shm/local.rustcam.frame.v1.*`.
* iOS USB requires a working `usbmuxd` and a trusted pairing
  (`idevicepair pair` if your distro prompts).
* If the daemon logs `shm open failed ... Permission denied`, a stale
  object from another user is in the way — see the `rm` above (per-uid names
  normally prevent this).

## Troubleshooting

| Symptom | Fix |
| --- | --- |
| No camera device in apps | `ls /sys/class/video4linux/` and check each `name`; reload with the `modprobe` line above. `dmesg` shows module errors. |
| `rustcam-v4l2: ... Permission denied` on the device | Add yourself to `video` group (above) or run the daemon from an account with access; check `ls -l /dev/video42`. |
| USB button says no usbmux | `sudo apt install usbmuxd`, `systemctl status usbmuxd`, unlock/trust the iPhone. |
| adb not found | `sudo apt install android-tools-adb` or set `ANDROID_HOME`. |
