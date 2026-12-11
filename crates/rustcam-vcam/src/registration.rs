//! Per-user (HKCU) and machine-wide (HKLM, when elevated) DirectShow filter
//! registration.
//!
//! No elevation is required for the per-user path: COM merges
//! `HKCU\Software\Classes` into `HKCR`, and DirectShow's system device
//! enumerator walks `HKCR\CLSID\{860BB310-...}\Instance`, so a filter
//! registered there shows up in every DirectShow application for the current
//! user.
//!
//! Layout written (same for both roots, under `Software\Classes`):
//!
//! ```text
//! CLSID\{7C4F1A20-...}\(default)                     = "RustCam Virtual Camera"
//! CLSID\{7C4F1A20-...}\InprocServer32\(default)      = <dll path>
//! CLSID\{7C4F1A20-...}\InprocServer32\ThreadingModel = "Both"
//! CLSID\{860BB310-...}\Instance\{7C4F1A20-...}\FriendlyName = "RustCam Virtual Camera"
//! CLSID\{860BB310-...}\Instance\{7C4F1A20-...}\CLSID        = "{7C4F1A20-...}"
//! CLSID\{860BB310-...}\Instance\{7C4F1A20-...}\FilterData   = REGFILTER2 blob (v2, no pins)
//! ```
//!
//! `FilterData` is a serialized `REGFILTER2` with `dwVersion = 2`,
//! `dwMerit = MERIT_DO_NOT_USE` and no pins. That is exactly the shape
//! `IFilterMapper2::RegisterFilter` writes for a software capture device: the
//! system device enumerator only needs the version, and the filter's pins are
//! discovered at bind time through `IBaseFilter::EnumPins`.

use std::io;
use std::path::{Path, PathBuf};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{ERROR_SUCCESS, HMODULE, MAX_PATH};
use windows::Win32::System::LibraryLoader::{
    GetModuleFileNameW, GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
    GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
    HKEY_LOCAL_MACHINE, KEY_WRITE, REG_BINARY, REG_OPTION_NON_VOLATILE, REG_SZ,
};

use crate::guids::{
    CLSID_RUSTCAM_VIRTUAL_CAMERA, CLSID_VIDEO_INPUT_DEVICE_CATEGORY, FRIENDLY_NAME,
};

/// `MERIT_DO_NOT_USE` — conventional merit for software capture devices.
const MERIT_DO_NOT_USE: u32 = 0x0020_0000;

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn win32_error(status: windows::Win32::Foundation::WIN32_ERROR) -> io::Error {
    io::Error::from_raw_os_error(status.0 as i32)
}

/// Minimal RAII wrapper around a registry key.
struct RegKey(HKEY);

impl RegKey {
    fn create(root: HKEY, subkey: &str) -> io::Result<Self> {
        let path = to_wide(subkey);
        let mut key = HKEY::default();
        // SAFETY: valid root handle, NUL-terminated subkey, writable out param.
        let status = unsafe {
            RegCreateKeyExW(
                root,
                PCWSTR(path.as_ptr()),
                Some(0),
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                None,
                &mut key,
                None,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(win32_error(status));
        }
        Ok(Self(key))
    }

    fn set_raw(
        &self,
        name: Option<&str>,
        value_type: windows::Win32::System::Registry::REG_VALUE_TYPE,
        data: &[u8],
    ) -> io::Result<()> {
        let name_w = name.map(to_wide);
        let name_ptr = match &name_w {
            // Empty/absent name = the key's default value.
            Some(w) if !w.is_empty() => PCWSTR(w.as_ptr()),
            _ => PCWSTR(std::ptr::null()),
        };
        // SAFETY: key handle is valid; data points at `data.len()` bytes.
        let status = unsafe { RegSetValueExW(self.0, name_ptr, Some(0), value_type, Some(data)) };
        if status != ERROR_SUCCESS {
            return Err(win32_error(status));
        }
        Ok(())
    }

    fn set_string(&self, name: Option<&str>, value: &str) -> io::Result<()> {
        let wide = to_wide(value);
        let bytes =
            unsafe { std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2) };
        self.set_raw(name, REG_SZ, bytes)
    }

    fn set_binary(&self, name: Option<&str>, value: &[u8]) -> io::Result<()> {
        self.set_raw(name, REG_BINARY, value)
    }
}

impl Drop for RegKey {
    fn drop(&mut self) {
        // SAFETY: we own the handle and close it exactly once.
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

fn clsid_key_path(clsid: &windows::core::GUID) -> String {
    format!("Software\\Classes\\CLSID\\{{{clsid:?}}}")
}

fn instance_key_path(category: &windows::core::GUID, clsid: &windows::core::GUID) -> String {
    format!("Software\\Classes\\CLSID\\{{{category:?}}}\\Instance\\{{{clsid:?}}}")
}

/// Serialized `REGFILTER2` for the device instance key
/// (`dwVersion = 2`, `dwMerit = MERIT_DO_NOT_USE`, `cPins2 = 0`, null pins).
fn filter_data_blob() -> Vec<u8> {
    let mut blob = Vec::with_capacity(24);
    blob.extend_from_slice(&2u32.to_le_bytes()); // dwVersion
    blob.extend_from_slice(&MERIT_DO_NOT_USE.to_le_bytes()); // dwMerit
    blob.extend_from_slice(&0u32.to_le_bytes()); // cPins2
    blob.extend_from_slice(&0u32.to_le_bytes()); // padding before the pointer
    blob.extend_from_slice(&0u64.to_le_bytes()); // rgPins2 (null)
    blob
}

fn register_under(root: HKEY, dll_path: &Path) -> io::Result<()> {
    // Prefer an absolute path without the `\\?\` extended-length prefix that
    // `canonicalize` adds on Windows: COM's in-process server loader accepts
    // it, but plain paths are friendlier to regsvr32/installers.
    let absolute = dll_path
        .canonicalize()
        .unwrap_or_else(|_| dll_path.to_path_buf());
    let dll = match absolute.to_str() {
        Some(text) => match text.strip_prefix(r"\\?\") {
            Some(stripped) => PathBuf::from(stripped),
            None => absolute,
        },
        None => absolute,
    };
    let dll_str = dll.to_str().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "DLL path is not valid UTF-8")
    })?;

    // Filter CLSID + in-process server.
    let clsid_key = RegKey::create(root, &clsid_key_path(&CLSID_RUSTCAM_VIRTUAL_CAMERA))?;
    clsid_key.set_string(None, FRIENDLY_NAME)?;
    let server_key = RegKey::create(
        root,
        &format!(
            "{}\\InprocServer32",
            clsid_key_path(&CLSID_RUSTCAM_VIRTUAL_CAMERA)
        ),
    )?;
    server_key.set_string(None, dll_str)?;
    server_key.set_string(Some("ThreadingModel"), "Both")?;

    // Device instance entry in the video input device category.
    let instance_key = RegKey::create(
        root,
        &instance_key_path(
            &CLSID_VIDEO_INPUT_DEVICE_CATEGORY,
            &CLSID_RUSTCAM_VIRTUAL_CAMERA,
        ),
    )?;
    instance_key.set_string(Some("FriendlyName"), FRIENDLY_NAME)?;
    instance_key.set_string(
        Some("CLSID"),
        &format!("{{{:?}}}", CLSID_RUSTCAM_VIRTUAL_CAMERA),
    )?;
    instance_key.set_binary(Some("FilterData"), &filter_data_blob())?;
    Ok(())
}

fn unregister_under(root: HKEY) {
    for key in [
        instance_key_path(
            &CLSID_VIDEO_INPUT_DEVICE_CATEGORY,
            &CLSID_RUSTCAM_VIRTUAL_CAMERA,
        ),
        clsid_key_path(&CLSID_RUSTCAM_VIRTUAL_CAMERA),
    ] {
        let path = to_wide(&key);
        // SAFETY: valid root handle; failure (key absent) is intentionally
        // ignored so unregistration is idempotent.
        unsafe {
            let _ = RegDeleteTreeW(root, PCWSTR(path.as_ptr()));
        }
    }
}

/// Registers the virtual camera for the **current user only**, without
/// elevation.
///
/// `dll_path` must be the absolute path of `rustcam_vcam.dll`. Calling it again
/// simply overwrites the existing values.
pub fn register_per_user(dll_path: &Path) -> io::Result<()> {
    register_under(HKEY_CURRENT_USER, dll_path)
}

/// Removes the per-user registration. Safe to call when nothing is registered.
pub fn unregister_per_user() {
    unregister_under(HKEY_CURRENT_USER);
}

/// Registers machine-wide when possible, falling back to per-user.
///
/// This is what `DllRegisterServer` calls: `regsvr32` usually runs elevated, in
/// which case HKLM is used (visible to all users); otherwise we still succeed
/// per-user.
pub fn register_self(dll_path: &Path) -> io::Result<()> {
    match register_under(HKEY_LOCAL_MACHINE, dll_path) {
        Ok(()) => Ok(()),
        Err(_) => register_under(HKEY_CURRENT_USER, dll_path),
    }
}

/// Removes both machine-wide and per-user registrations (best effort).
pub fn unregister_self() {
    unregister_under(HKEY_LOCAL_MACHINE);
    unregister_under(HKEY_CURRENT_USER);
}

/// Returns the path of the DLL containing this code (used by
/// `DllRegisterServer`/`DllUnregisterServer`).
pub fn module_path() -> io::Result<PathBuf> {
    let mut module = HMODULE::default();
    // Address inside this DLL: GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS resolves
    // it to our module handle.
    let anchor: extern "system" fn() -> windows::core::HRESULT = DllRegisterServer;
    let address = anchor as usize;
    // SAFETY: the address is inside this module; out param is valid.
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(address as *const u16),
            &mut module,
        )
        .map_err(|e| io::Error::from_raw_os_error(e.code().0))?;
    }

    let mut buffer = [0u16; MAX_PATH as usize];
    // SAFETY: buffer slice is valid for writes; module handle is live.
    let len = unsafe { GetModuleFileNameW(Some(module), &mut buffer) } as usize;
    if len == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(PathBuf::from(String::from_utf16_lossy(&buffer[..len])))
}

// Re-exported for `module_path`; defined in lib.rs.
use crate::DllRegisterServer;
