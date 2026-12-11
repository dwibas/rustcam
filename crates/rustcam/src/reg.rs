//! Virtual-camera registration for the current machine/user.
//!
//! Windows: per-user COM registration for the DirectShow filter. The actual
//! registry writes live in `rustcam-vcam` (`register_per_user` /
//! `unregister_per_user`) so the app and the DLL can never disagree about the
//! key layout. Registering in `HKCU\Software\Classes` rather than `HKLM`
//! means **no elevation**, and COM/DirectShow merge the per-user hive, so the
//! device shows up in 64-bit DirectShow apps (Zoom, Teams, Chrome, OBS,
//! ffmpeg) just like a machine-wide filter.
//!
//! Linux: there is no registry — the "virtual camera" is a v4l2loopback
//! kernel device. Registration means loading that module (with the
//! `RustCam Virtual Camera` card label) if it is not already present, which
//! needs root (`sudo modprobe`, attempted non-interactively first). The
//! frame-pumping half is the sibling `rustcam-v4l2` binary, spawned by the
//! app automatically while streaming (see `crate::vcam`).

use std::path::{Path, PathBuf};

/// Visible device name in camera pickers on both platforms.
pub const FRIENDLY_NAME: &str = "RustCam Virtual Camera";

/// Sibling helper binary/DLL shipped next to the app: the DirectShow DLL on
/// Windows, the v4l2loopback daemon on Linux.
#[cfg(windows)]
pub const HELPER_NAME: &str = "rustcam_vcam.dll";
#[cfg(unix)]
pub const HELPER_NAME: &str = "rustcam-v4l2";

/// Must match `CLSID_RustCamVirtualCamera` in the DLL (Windows only).
#[cfg(windows)]
pub const CLSID_VCAM: &str = "{7C4F1A20-3C2B-4C61-9ABC-91F0A2D5E001}";

/// Where the helper is expected: next to the running executable.
pub fn helper_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
        .join(HELPER_NAME)
}

/// Resolve the helper: next to the exe first, then the dev-build locations.
pub fn find_helper() -> Option<PathBuf> {
    let mut candidates = vec![helper_path()];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("deps").join(HELPER_NAME));
            // `cargo build -p rustcam-vcam` (or `-p rustcam-v4l2`) from the
            // workspace root drops the artifact two levels up.
            if let Some(workspace) = dir.parent().and_then(|p| p.parent()) {
                candidates.push(workspace.join(HELPER_NAME));
            }
            // Same-level sibling under target/{debug,release} (the usual
            // `cargo run -p rustcam` dev layout on Linux).
            candidates.push(dir.join(HELPER_NAME));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// Human-readable remediation when the virtual camera is not set up. Shown
/// in error messages and the install button's failure toast.
pub fn install_hint() -> String {
    #[cfg(windows)]
    {
        "Build rustcam-vcam and copy rustcam_vcam.dll next to rustcam.exe, then Install.".into()
    }
    #[cfg(unix)]
    {
        format!(
            "Install v4l2loopback (e.g. apt install v4l2loopback-dkms) and run: \
             sudo modprobe v4l2loopback devices=1 video_nr=42 card_label=\"{FRIENDLY_NAME}\" \
             (add yourself to the 'video' group, then re-login)"
        )
    }
    #[cfg(not(any(windows, unix)))]
    {
        "Virtual camera is not supported on this platform.".into()
    }
}

// ---------------------------------------------------------------------------
// Windows: HKCU DirectShow registration (delegated to rustcam-vcam)
// ---------------------------------------------------------------------------

#[cfg(windows)]
pub fn is_registered() -> bool {
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ};
    use winreg::RegKey;
    let Ok(key) = RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(
        format!(r"Software\Classes\CLSID\{CLSID_VCAM}\InprocServer32"),
        KEY_READ,
    ) else {
        return false;
    };
    let Ok(path): Result<String, _> = key.get_value("") else {
        return false;
    };
    Path::new(&path).is_file()
}

#[cfg(windows)]
pub fn register() -> Result<(), String> {
    let dll = find_helper().ok_or_else(|| {
        format!(
            "{} not found next to the executable - {}",
            HELPER_NAME,
            install_hint()
        )
    })?;
    rustcam_vcam::register_per_user(&dll).map_err(|e| format!("registration failed: {e}"))
}

#[cfg(windows)]
pub fn unregister() -> Result<(), String> {
    rustcam_vcam::unregister_per_user();
    Ok(())
}

// ---------------------------------------------------------------------------
// Linux: v4l2loopback kernel module
// ---------------------------------------------------------------------------

/// The loopback device node carrying our card label, if one is loaded.
#[cfg(unix)]
pub fn loopback_device() -> Option<PathBuf> {
    let sys = Path::new("/sys/class/video4linux");
    for entry in std::fs::read_dir(sys).ok()?.flatten() {
        let Ok(label) = std::fs::read_to_string(entry.path().join("name")) else {
            continue;
        };
        if label.trim() == FRIENDLY_NAME {
            let idx = entry
                .file_name()
                .to_string_lossy()
                .trim_start_matches("video")
                .to_string();
            return Some(PathBuf::from(format!("/dev/video{idx}")));
        }
    }
    None
}

#[cfg(unix)]
pub fn is_registered() -> bool {
    loopback_device().is_some()
}

/// Runs a privileged helper, trying a direct invocation first (root) and
/// `sudo -n` second (passwordless sudo only — the GUI must never block on a
/// password prompt). Returns the combined output on failure.
#[cfg(unix)]
fn run_privileged(program: &str, args: &[&str]) -> Result<(), String> {
    let attempts: Vec<(String, Vec<&str>)> = vec![
        (program.to_string(), args.to_vec()),
        ("sudo".to_string(), {
            let mut v = vec!["-n", program];
            v.extend_from_slice(args);
            v
        }),
    ];
    let mut last = String::new();
    for (prog, prog_args) in attempts {
        match std::process::Command::new(&prog).args(&prog_args).output() {
            Ok(out) if out.status.success() => return Ok(()),
            Ok(out) => {
                last = String::from_utf8_lossy(&out.stderr).trim().to_string();
            }
            Err(e) => last = format!("{prog}: {e}"),
        }
    }
    Err(last)
}

#[cfg(unix)]
pub fn register() -> Result<(), String> {
    if is_registered() {
        return Ok(());
    }
    let card_label = format!("card_label={FRIENDLY_NAME}");
    run_privileged(
        "modprobe",
        &["v4l2loopback", "devices=1", "video_nr=42", &card_label],
    )
    .and_then(|()| {
        if is_registered() {
            Ok(())
        } else {
            Err(
                "module loaded but no RustCam device appeared (is another video_nr=42 in use?)"
                    .into(),
            )
        }
    })
    .map_err(|e| format!("loading v4l2loopback failed ({e}). {}", install_hint()))
}

#[cfg(unix)]
pub fn unregister() -> Result<(), String> {
    if !is_registered() {
        // Module may still be loaded without our device (another label);
        // only unload when the device is actually ours and already gone.
        return Ok(());
    }
    run_privileged("rmmod", &["v4l2loopback"]).map_err(|e| {
        format!(
            "unloading v4l2loopback failed ({e}); stop apps using the camera first, \
             or run `sudo rmmod v4l2loopback`"
        )
    })?;
    if is_registered() {
        Err("v4l2loopback device is still present".into())
    } else {
        Ok(())
    }
}
