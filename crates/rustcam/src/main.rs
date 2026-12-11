//! RustCam - a low-latency DroidCam client with a virtual camera.
//!
//! The phone app (DroidCam / DroidCamX) stays as-is: it already serves an MJPEG
//! stream over TCP 4747. This client replaces the desktop half with a small
//! Rust binary and a virtual-camera source (DirectShow on Windows, v4l2loopback on Linux).

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod cli;
mod instance;
mod logging;
mod pipeline;
mod reg;
mod settings;
mod tray;
mod usb;
mod vcam;

use eframe::egui;

/// Only one RustCam may own the machine: the shared-memory frame channel has
/// exactly one producer, and two windows fighting over it would flip the
/// virtual camera's geometry. A second launch therefore wakes the running
/// instance (restoring it from the tray) and exits.
fn single_instance_ok() -> bool {
    let path = logging::log_path().with_file_name("rustcam.lock");
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    match std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)
    {
        Ok(file) => match file.try_lock() {
            Ok(()) => {
                // Keep the handle (and therefore the lock) for the process lifetime.
                std::mem::forget(file);
                true
            }
            Err(_) => false,
        },
        // Never block startup just because the lock file cannot be created.
        Err(_) => true,
    }
}

fn main() -> eframe::Result<()> {
    logging::init();
    let startup = cli::Startup::parse();
    crate::logln!(
        "executable: {:?}, startup: {:?}",
        std::env::current_exe(),
        startup
    );

    if !single_instance_ok() {
        let woke = instance::signal_running_instance();
        crate::logln!(
            "another RustCam instance is already running; asked it to show its window \
             (signalled={woke}), exiting"
        );
        // Nothing to do but let the running instance take over. Exit code 0 so
        // shortcuts/scripts don't report an error.
        std::process::exit(0);
    }
    let show_signal = instance::ShowSignal::create();
    if show_signal.is_none() {
        crate::logln!(
            "warning: could not create the show-window event; \
                       second-instance restore will not work"
        );
    }

    // Installer / scripting entry points: no window, just the setup work.
    if startup.register_vcam || startup.unregister_vcam {
        let result = if startup.register_vcam {
            reg::register()
        } else {
            reg::unregister()
        };
        match &result {
            Ok(()) => crate::logln!(
                "virtual camera {}: ok",
                if startup.register_vcam {
                    "registration"
                } else {
                    "removal"
                }
            ),
            Err(e) => crate::logln!("virtual camera registration error: {e}"),
        }
        std::process::exit(if result.is_ok() { 0 } else { 1 });
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1240.0, 760.0])
            .with_min_inner_size([1040.0, 620.0])
            .with_title("RustCam - DroidCam client"),
        ..Default::default()
    };
    eframe::run_native(
        "RustCam",
        options,
        Box::new(move |cc| {
            Ok(Box::new(app::RustCamApp::new(
                cc,
                startup.clone(),
                show_signal,
            )))
        }),
    )
}
