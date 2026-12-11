//! Cross-instance "show the window" signal.
//!
//! Only one RustCam may own the shared-memory frame channel, so a second launch
//! must not start a competing producer. Instead it pokes a named Win32 event and
//! exits; the running instance wakes up and restores itself from the tray. This
//! gives the familiar "double-click the app again to bring it back" behaviour
//! and makes the tray path testable without clicking a tray icon.

#[cfg(windows)]
mod imp {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{
        CreateEventW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE,
    };

    const EVENT_NAME: &str = "Local\\RustCam.ShowWindow";

    fn wide_name() -> Vec<u16> {
        EVENT_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect()
    }

    /// Owned by the first (primary) instance; polled from the UI loop.
    pub struct ShowSignal {
        handle: HANDLE,
    }

    impl ShowSignal {
        /// Create the auto-reset event. Returns `None` if the OS call fails (the app
        /// still works, only second-instance restore is unavailable).
        pub fn create() -> Option<Self> {
            let name = wide_name();
            // SAFETY: no security attributes, auto-reset, initially unsignalled, and
            // `name` is a NUL-terminated wide string that outlives the call.
            let handle =
                unsafe { CreateEventW(None, false.into(), false.into(), PCWSTR(name.as_ptr())) }
                    .ok()?;
            Some(Self { handle })
        }

        /// True once (auto-reset) if another instance asked us to show the window.
        pub fn requested(&self) -> bool {
            // SAFETY: `handle` is a valid event handle owned by this struct.
            unsafe { WaitForSingleObject(self.handle, 0) == WAIT_OBJECT_0 }
        }
    }

    impl Drop for ShowSignal {
        fn drop(&mut self) {
            // SAFETY: we own the handle and close it exactly once.
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }

    /// Called by a second instance: wake the running one. Best effort.
    pub fn signal_running_instance() -> bool {
        let name = wide_name();
        // SAFETY: the name is a valid NUL-terminated wide string; the handle is
        // closed before returning.
        unsafe {
            let Ok(handle) = OpenEventW(EVENT_MODIFY_STATE, false.into(), PCWSTR(name.as_ptr()))
            else {
                return false;
            };
            let ok = SetEvent(handle).is_ok();
            let _ = CloseHandle(handle);
            ok
        }
    }
}

#[cfg(unix)]
mod imp {
    use std::ffi::CString;

    fn cname() -> Option<CString> {
        // Per-uid name, mirroring the Win32 `Local\` session scope: two
        // different users may each run their own RustCam.
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        CString::new(format!("/rustcam.showwindow.v1.{uid}")).ok()
    }

    /// Owned by the first (primary) instance; polled from the UI loop.
    pub struct ShowSignal {
        sem: *mut libc::sem_t,
    }

    // SAFETY: a named semaphore handle is not thread-affine.
    unsafe impl Send for ShowSignal {}

    impl ShowSignal {
        /// Create the named semaphore. Returns `None` on OS failure (the app
        /// still works, only second-instance restore is unavailable).
        pub fn create() -> Option<Self> {
            let name = cname()?;
            // SAFETY: `name` is NUL-terminated and outlives the call.
            let sem = unsafe { libc::sem_open(name.as_ptr(), libc::O_CREAT, 0o600, 0) };
            if sem == libc::SEM_FAILED || sem.is_null() {
                return None;
            }
            Some(Self { sem })
        }

        /// True once if another instance asked us to show the window.
        pub fn requested(&self) -> bool {
            // SAFETY: `self.sem` is a valid open named semaphore.
            unsafe { libc::sem_trywait(self.sem) == 0 }
        }
    }

    impl Drop for ShowSignal {
        fn drop(&mut self) {
            if !self.sem.is_null() && self.sem != libc::SEM_FAILED {
                // SAFETY: owned by `self`, closed exactly once.
                unsafe {
                    libc::sem_close(self.sem);
                }
                self.sem = std::ptr::null_mut();
            }
            if let Some(name) = cname() {
                // The primary instance owns the name; a second instance only
                // opens it. Unlinking on drop mirrors destroying the Win32
                // event with its last handle.
                // SAFETY: `name` is NUL-terminated and outlives the call.
                unsafe {
                    libc::sem_unlink(name.as_ptr());
                }
            }
        }
    }

    /// Called by a second instance: wake the running one. Best effort.
    pub fn signal_running_instance() -> bool {
        let Some(name) = cname() else { return false };
        // SAFETY: `name` is NUL-terminated and outlives the call.
        let sem = unsafe { libc::sem_open(name.as_ptr(), 0) };
        if sem == libc::SEM_FAILED || sem.is_null() {
            return false;
        }
        // SAFETY: `sem` is a valid open semaphore owned by this function.
        let ok = unsafe { libc::sem_post(sem) } == 0;
        // SAFETY: as above; closed exactly once.
        unsafe {
            libc::sem_close(sem);
        }
        ok
    }
}

#[cfg(windows)]
pub use imp::{signal_running_instance, ShowSignal};
#[cfg(unix)]
pub use imp::{signal_running_instance, ShowSignal};
