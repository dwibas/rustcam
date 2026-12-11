//! USB transport support.
//!
//! DroidCam's USB mode is just `adb forward tcp:4747 tcp:4747`: the phone's
//! stream socket is tunneled over the debug bridge and the client connects to
//! `127.0.0.1:4747` exactly like a Wi-Fi connection. We shell out to `adb`
//! because shipping the platform-tools binary would dwarf this app.

use std::path::PathBuf;
use std::process::Command;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Candidate locations, in priority order (Windows SDK installs; on Unix
/// the PATH lookup in `find_adb` is the norm and Android SDK dirs are a
/// bonus).
fn candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    #[cfg(unix)]
    {
        for var in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
            if let Some(sdk) = std::env::var_os(var) {
                out.push(PathBuf::from(sdk).join("platform-tools").join("adb"));
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            out.push(
                PathBuf::from(&home)
                    .join("Android")
                    .join("Sdk")
                    .join("platform-tools")
                    .join("adb"),
            );
        }
    }
    #[cfg(windows)]
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        out.push(
            PathBuf::from(local)
                .join("Android")
                .join("Sdk")
                .join("platform-tools")
                .join("adb.exe"),
        );
    }
    #[cfg(windows)]
    if let Some(home) = std::env::var_os("USERPROFILE") {
        out.push(
            PathBuf::from(home)
                .join("AppData")
                .join("Local")
                .join("Android")
                .join("Sdk")
                .join("platform-tools")
                .join("adb.exe"),
        );
    }
    #[cfg(windows)]
    out.push(PathBuf::from(r"C:\platform-tools\adb.exe"));
    #[cfg(windows)]
    if let Some(pf) = std::env::var_os("ProgramFiles") {
        out.push(PathBuf::from(pf).join("platform-tools").join("adb.exe"));
    }
    out
}

/// Locate `adb`: PATH first (`where` on Windows, `which` on Unix), then
/// the usual SDK installs.
pub fn find_adb() -> Option<PathBuf> {
    #[cfg(windows)]
    let finder = "where";
    #[cfg(not(windows))]
    let finder = "which";
    if let Ok(out) = Command::new(finder).arg("adb").output() {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(first) = text.lines().next() {
                let p = PathBuf::from(first.trim());
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    candidates().into_iter().find(|p| p.is_file())
}

fn run(adb: &PathBuf, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new(adb);
    cmd.args(args);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run {}: {e}", adb.display()))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !out.status.success() {
        return Err(if stderr.is_empty() { stdout } else { stderr });
    }
    Ok(if stdout.is_empty() { stderr } else { stdout })
}

/// Serial numbers of currently authorised devices.
pub fn devices() -> Result<Vec<String>, String> {
    let adb = find_adb().ok_or_else(|| {
        "adb not found. Install Android platform-tools and add it to PATH, \
         or use Wi-Fi instead."
            .to_string()
    })?;
    let text = run(&adb, &["devices"])?;
    Ok(text
        .lines()
        .skip(1)
        .filter_map(|l| {
            let mut parts = l.split_whitespace();
            let serial = parts.next()?;
            let state = parts.next().unwrap_or("");
            if state == "device" {
                Some(serial.to_string())
            } else {
                None
            }
        })
        .collect())
}

/// Forward the phone's stream port to localhost. Returns a human-readable status.
pub fn forward(port: u16) -> Result<String, String> {
    let adb = find_adb().ok_or_else(|| {
        "adb not found. Install Android platform-tools and add it to PATH, \
         or connect over Wi-Fi."
            .to_string()
    })?;
    let devices = devices()?;
    if devices.is_empty() {
        return Err(
            "No USB device seen by adb. Enable Developer options + USB debugging on the \
             phone and accept the RSA prompt."
                .to_string(),
        );
    }
    run(
        &adb,
        &[
            "forward",
            &format!("tcp:{port}"),
            &format!("tcp:{}", dcam_proto::DEFAULT_PORT),
        ],
    )?;
    Ok(format!(
        "adb forward tcp:{port} -> phone:{} ({})",
        dcam_proto::DEFAULT_PORT,
        devices.join(", ")
    ))
}

/// Best effort cleanup, used on disconnect.
pub fn remove_forward(port: u16) {
    if let Some(adb) = find_adb() {
        let _ = run(&adb, &["forward", "--remove", &format!("tcp:{port}")]);
    }
}
