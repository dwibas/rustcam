//! # RustCam Virtual Camera — DirectShow source filter
//!
//! In-process DirectShow **push source** filter that appears as a video input
//! device named "RustCam Virtual Camera" in Zoom/Teams/Chrome/OBS/ffmpeg.
//!
//! * One output pin: `MEDIATYPE_Video` / `MEDIASUBTYPE_RGB32` /
//!   `FORMAT_VideoInfo`, 30 fps, `BI_RGB`, 32 bpp.
//! * Advertised sizes: 640x480, 960x540, 1280x720, 1920x1080 (default follows
//!   the shared-memory producer, else 1280x720).
//! * Frame source: `dcam-shm` channel when available (feature `shm`), else an
//!   animated test pattern, so capture works with no producer.
//! * Registration: per-user HKCU by default (no elevation); `DllRegisterServer`
//!   tries HKLM then falls back to HKCU.
//!
//! COM registration is per-user because the harness has no elevated shell; see
//! [`register_per_user`] and `examples/register.rs`.
//!
//! See `README.md` in this crate for the exact acceptance commands.

#![allow(non_snake_case)]
// The DirectShow implementation is Windows-only; on Unix this crate is a
// stub so workspace builds keep working (see the `imp` re-exports below).

/// Debug tracing. Enabled in debug builds only (`debug_assertions`), so the
/// release DLL stays silent. Traces go to stderr, which a DirectShow host
/// (ffmpeg) inherits, making COM negotiation hangs visible.
#[cfg(all(windows, debug_assertions))]
macro_rules! trace {
    ($($arg:tt)*) => {
        eprintln!("[rustcam-vcam] {}", format!($($arg)*))
    };
}
#[cfg(all(windows, not(debug_assertions)))]
macro_rules! trace {
    ($($arg:tt)*) => {};
}

#[cfg(windows)]
use std::ffi::c_void;

#[cfg(windows)]
use windows::core::{Interface, GUID, HRESULT};
#[cfg(windows)]
use windows::Win32::Foundation::{CLASS_E_CLASSNOTAVAILABLE, E_POINTER, S_FALSE, S_OK};

#[cfg(windows)]
mod com_util;
#[cfg(windows)]
mod enums;
#[cfg(windows)]
mod factory;
#[cfg(windows)]
mod filter;
#[cfg(windows)]
mod guids;
#[cfg(windows)]
mod media_type;
#[cfg(windows)]
mod pin;
#[cfg(windows)]
mod registration;
#[cfg(windows)]
mod source;
#[cfg(windows)]
mod state;
#[cfg(windows)]
mod stream;

#[cfg(all(windows, feature = "shm"))]
mod shm_source;

#[cfg(windows)]
pub use com_util::live_object_count;
#[cfg(windows)]
pub use filter::create_filter;
#[cfg(windows)]
pub use guids::{CLSID_RUSTCAM_VIRTUAL_CAMERA, FRIENDLY_NAME};
#[cfg(windows)]
pub use registration::{register_per_user, unregister_per_user};

#[cfg(windows)]
/// Creates the class factory and returns the interface requested by `riid`.
fn get_class_object(rclsid: *const GUID, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT {
    if rclsid.is_null() || riid.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    // SAFETY: pointers validated above; COM contract says they are readable.
    unsafe {
        *ppv = std::ptr::null_mut();
        if *rclsid != CLSID_RUSTCAM_VIRTUAL_CAMERA {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
    }

    let class_factory = factory::create_class_factory();
    let unknown: windows::core::IUnknown = match class_factory.cast() {
        Ok(u) => u,
        Err(error) => return error.code(),
    };
    // SAFETY: `unknown` is a live COM object; `riid`/`ppv` were validated and
    // QueryInterface AddRefs whatever it hands back.
    unsafe { unknown.query(riid, ppv) }
}

#[cfg(windows)]
/// COM entry point: returns the class factory for our filter CLSID.
///
/// # Safety
///
/// Standard `DllGetClassObject` contract: `ppv` must be a valid out pointer.
#[cfg(windows)]
#[no_mangle]
pub unsafe extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    get_class_object(rclsid, riid, ppv)
}

#[cfg(windows)]
/// COM entry point: `S_OK` when no object from this DLL is alive.
#[cfg(windows)]
#[no_mangle]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    if com_util::can_unload() {
        S_OK
    } else {
        S_FALSE
    }
}

#[cfg(windows)]
/// COM entry point used by `regsvr32`: registers the filter (HKLM if permitted,
/// otherwise HKCU).
#[cfg(windows)]
#[no_mangle]
pub extern "system" fn DllRegisterServer() -> HRESULT {
    match registration::module_path() {
        Ok(path) => match registration::register_self(&path) {
            Ok(()) => S_OK,
            Err(error) => {
                eprintln!("RustCam Virtual Camera: registration failed: {error}");
                windows::Win32::Foundation::E_FAIL
            }
        },
        Err(error) => {
            eprintln!("RustCam Virtual Camera: cannot locate own DLL: {error}");
            windows::Win32::Foundation::E_FAIL
        }
    }
}

#[cfg(windows)]
/// COM entry point used by `regsvr32 /u`: removes the registration.
#[cfg(windows)]
#[no_mangle]
pub extern "system" fn DllUnregisterServer() -> HRESULT {
    registration::unregister_self();
    S_OK
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};

    #[test]
    fn filter_object_refcounts_balance() {
        // SAFETY: balanced COM init/uninit around the test body.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        assert_eq!(live_object_count(), 0);
        {
            let filter = create_filter().expect("create filter");
            // One filter object + one output pin.
            assert_eq!(live_object_count(), 2);
            // EnumPins creates a temporary enumerator which is released with it.
            {
                let pins = unsafe { filter.EnumPins() }.expect("enum pins");
                assert_eq!(live_object_count(), 3);
                drop(pins);
            }
            assert_eq!(live_object_count(), 2);
            drop(filter);
        }
        assert_eq!(live_object_count(), 0);
        // SAFETY: balanced with the CoInitializeEx above.
        unsafe {
            CoUninitialize();
        }
    }
}

/// Unix stub: the DirectShow filter does not exist here. `register_per_user`
/// reports that clearly instead of the crate failing to compile, so tools
/// that mention the crate still build on Linux.
#[cfg(unix)]
pub mod unix_stub {
    use std::path::Path;

    /// Device name the Windows filter registers (for message parity).
    pub const FRIENDLY_NAME: &str = "RustCam Virtual Camera";

    /// Always fails on Unix: use v4l2loopback + `rustcam-v4l2` instead.
    pub fn register_per_user(_dll_path: &Path) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "rustcam-vcam is a Windows DirectShow filter; on Linux load              v4l2loopback and run the rustcam-v4l2 daemon instead",
        ))
    }

    /// No-op on Unix (nothing was ever registered by this crate).
    pub fn unregister_per_user() {}
}

#[cfg(unix)]
pub use unix_stub::{register_per_user, unregister_per_user, FRIENDLY_NAME};
