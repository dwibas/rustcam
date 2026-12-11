//! Removes the per-user registration of "RustCam Virtual Camera" written by
//! `examples/register.rs`.
//!
//! Usage:
//! ```text
//! cargo run -p rustcam-vcam --example unregister
//! ```

#[cfg(windows)]
fn main() {
    rustcam_vcam::unregister_per_user();
    println!(
        "Unregistered \"{}\" (per-user HKCU)",
        rustcam_vcam::FRIENDLY_NAME
    );
}

#[cfg(not(windows))]
fn main() {
    eprintln!("this example is Windows-only (DirectShow)");
}
