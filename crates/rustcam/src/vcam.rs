//! Spawning the Linux virtual-camera daemon (`rustcam-v4l2`).
//!
//! Windows needs no counterpart: the DirectShow DLL runs inside whichever
//! app opens the camera and reads frames itself. On Linux the equivalent
//! consumer must be a process, so while a stream is live (and publishing is
//! enabled) the app spawns the sibling daemon and kills it on disconnect.
//! Dropping the [`VcamChild`] handle always terminates the child, including
//! on app exit, so no orphan pump is left holding the loopback device.

/// Handle to the spawned virtual-camera daemon (Linux), or a no-op (other
/// platforms). Dropping it terminates the child.
pub struct VcamChild {
    #[cfg(unix)]
    child: Option<std::process::Child>,
    #[cfg(not(unix))]
    _private: (),
}

impl VcamChild {
    /// An empty handle (no daemon running).
    pub fn none() -> Self {
        Self::empty()
    }

    fn empty() -> Self {
        Self {
            #[cfg(unix)]
            child: None,
            #[cfg(not(unix))]
            _private: (),
        }
    }
}

#[cfg(unix)]
impl Drop for VcamChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // SIGTERM first: the daemon treats it as a clean stop (its
            // consumer drops, decrementing the shm reader count, which in
            // turn lets the producer unlink /dev/shm on exit). Escalate to
            // SIGKILL only if it does not exit promptly.
            // SAFETY: `child.id()` is our live child's pid.
            unsafe {
                libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                match child.try_wait() {
                    Ok(Some(_status)) => return,
                    Ok(None) if std::time::Instant::now() < deadline => {
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return;
                    }
                }
            }
        }
    }
}

/// Spawn `rustcam-v4l2` next to this executable. Returns an empty handle
/// (and logs why) when the helper or the loopback device is unavailable, so
/// streaming still works in preview-only mode.
#[cfg(unix)]
pub fn spawn_daemon() -> VcamChild {
    use std::process::{Command, Stdio};

    if crate::reg::loopback_device().is_none() {
        crate::logln!(
            "v4l2: no '{}' loopback device; virtual camera unavailable. {}",
            crate::reg::FRIENDLY_NAME,
            crate::reg::install_hint()
        );
        return VcamChild::empty();
    }
    let Some(helper) = crate::reg::find_helper() else {
        crate::logln!(
            "v4l2: {} not found next to the executable, so the virtual camera \
             will not be fed (preview still works)",
            crate::reg::HELPER_NAME
        );
        return VcamChild::empty();
    };
    let vcam_log = crate::logging::log_path().with_file_name("rustcam-vcam.log");
    match Command::new(&helper)
        .arg("--log-file")
        .arg(&vcam_log)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => {
            crate::logln!("v4l2: spawned {} (pid {})", helper.display(), child.id());
            VcamChild { child: Some(child) }
        }
        Err(e) => {
            crate::logln!("v4l2: failed to spawn {}: {e}", helper.display());
            VcamChild::empty()
        }
    }
}

/// No daemon process exists on Windows (the filter DLL is in-process).
#[cfg(not(unix))]
pub fn spawn_daemon() -> VcamChild {
    VcamChild::empty()
}
