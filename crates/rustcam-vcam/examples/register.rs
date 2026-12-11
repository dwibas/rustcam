//! Registers the built `rustcam_vcam.dll` per-user (HKCU, no elevation) as a
//! DirectShow video input device.
//!
//! Usage:
//! ```text
//! cargo build -p rustcam-vcam --release
//! cargo run -p rustcam-vcam --example register
//! ```
//!
//! An explicit DLL path may be passed as the first argument.

use std::path::PathBuf;

/// Looks for `rustcam_vcam.dll` next to this example binary, in the matching
/// debug/release directory, or anywhere directly under this crate's cargo
/// target root (`target/<agent>/debug|release/rustcam_vcam.dll`).
fn find_dll() -> Option<PathBuf> {
    if let Some(arg) = std::env::args().nth(1) {
        let path = PathBuf::from(arg);
        return path.is_file().then_some(path);
    }

    let exe = std::env::current_exe().ok()?;
    // .../target/<agent>/debug/examples/register.exe
    let exe_dir = exe.parent()?; // .../debug/examples
    let build_dir = exe_dir.parent()?; // .../debug
    let target_root = build_dir.parent()?; // .../target/<agent>

    // Prefer the release DLL: the documented flow is
    // `cargo build --release` followed by `cargo run --example register`, which
    // builds this example in debug but should register the release artifact.
    let mut candidates = Vec::new();
    for profile in ["release", "debug"] {
        candidates.push(target_root.join(profile).join("rustcam_vcam.dll"));
    }
    candidates.push(build_dir.join("rustcam_vcam.dll"));
    candidates.push(exe_dir.join("rustcam_vcam.dll"));
    // Also handle `target/debug/...` (no per-agent dir) layouts.
    if let Some(parent) = target_root.parent() {
        for profile in ["release", "debug"] {
            candidates.push(parent.join(profile).join("rustcam_vcam.dll"));
        }
    }
    candidates.into_iter().find(|path| path.is_file())
}

#[cfg(windows)]
fn main() {
    let dll = match find_dll() {
        Some(path) => path,
        None => {
            eprintln!(
                "rustcam_vcam.dll not found. Build it first:\n\
                 \n    cargo build -p rustcam-vcam --release\n\
                 \nor pass the DLL path as an argument."
            );
            std::process::exit(1);
        }
    };

    match rustcam_vcam::register_per_user(&dll) {
        Ok(()) => {
            println!(
                "Registered \"{}\" (per-user HKCU)",
                rustcam_vcam::FRIENDLY_NAME
            );
            println!(
                "  CLSID: {{{:?}}}",
                rustcam_vcam::CLSID_RUSTCAM_VIRTUAL_CAMERA
            );
            println!("  DLL:   {}", dll.display());
            println!();
            println!("Verify with:");
            println!("  ffmpeg -hide_banner -list_devices true -f dshow -i dummy");
        }
        Err(error) => {
            eprintln!("Registration failed for {}: {error}", dll.display());
            std::process::exit(1);
        }
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("this example is Windows-only (DirectShow)");
}
