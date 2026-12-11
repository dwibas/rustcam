//! Dead-simple file logger.
//!
//! A native GUI app has nowhere to print to, and "it didn't work" reports are
//! useless without a trace. Every interesting state transition goes to
//! `RustCam/rustcam.log` under the per-user config dir, rotated once at 2 MiB. No dependencies, no
//! levels, no formatting framework - just lines with a wall-clock timestamp.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

const MAX_BYTES: u64 = 2 * 1024 * 1024;

static LOGGER: OnceLock<Mutex<Option<File>>> = OnceLock::new();

/// Per-user config dir: `%APPDATA%\RustCam` on Windows,
/// `$XDG_CONFIG_HOME/RustCam` (or `~/.config/RustCam`) elsewhere.
pub fn config_dir() -> PathBuf {
    #[cfg(windows)]
    {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("RustCam")
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            PathBuf::from(xdg).join("RustCam")
        } else if let Some(home) = std::env::var_os("HOME") {
            PathBuf::from(home).join(".config").join("RustCam")
        } else {
            PathBuf::from(".").join("RustCam")
        }
    }
}

pub fn log_path() -> PathBuf {
    config_dir().join("rustcam.log")
}

/// Open the log (rotating a previous oversized one). Safe to call twice.
pub fn init() {
    let _ = LOGGER.get_or_init(|| {
        let path = log_path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if std::fs::metadata(&path)
            .map(|m| m.len() > MAX_BYTES)
            .unwrap_or(false)
        {
            let _ = std::fs::rename(&path, path.with_extension("log.old"));
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .ok();
        Mutex::new(file)
    });
    log(format_args!(
        "--- RustCam {} starting ---",
        env!("CARGO_PKG_VERSION")
    ));
}

/// Append one line. Never panics, never blocks longer than a mutex.
pub fn log(args: fmt::Arguments<'_>) {
    if LOGGER.get().is_none() {
        init();
    }
    let stamp = timestamp();
    let line = format!("[{stamp}] {args}\n");
    if let Some(lock) = LOGGER.get() {
        if let Ok(mut guard) = lock.lock() {
            if let Some(file) = guard.as_mut() {
                let _ = file.write_all(line.as_bytes());
            }
        }
    }
    #[cfg(debug_assertions)]
    eprint!("{line}");
}

/// `HH:MM:SS.mmm` - enough to correlate with a user's description.
fn timestamp() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs() % 86_400;
    let ms = now.subsec_millis();
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        secs / 3600,
        (secs / 60) % 60,
        secs % 60,
        ms
    )
}

/// `logln!("connected {}", host)` convenience wrapper.
#[macro_export]
macro_rules! logln {
    ($($arg:tt)*) => {
        $crate::logging::log(format_args!($($arg)*))
    };
}
