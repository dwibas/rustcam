//! Small COM plumbing helpers shared by the filter, pins, enumerators and
//! class factory: thread-safe wrappers for interface pointers, the DLL object
//! count used by `DllCanUnloadNow`, and error construction.

use std::sync::atomic::{AtomicIsize, AtomicUsize, Ordering};

use windows::core::{Error, Interface};

/// Number of live Rust-implemented COM objects created by this DLL.
static OBJECT_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Number of outstanding `IClassFactory::LockServer(TRUE)` calls.
static LOCK_COUNT: AtomicIsize = AtomicIsize::new(0);

/// Increments the live object count for the lifetime of the guard.
///
/// One guard is stored inside every COM object we create. `DllCanUnloadNow`
/// returns `S_FALSE` while the count is non-zero, which is what keeps this DLL
/// mapped while a filter graph (in another process) is using us.
pub struct ObjectGuard(());

impl ObjectGuard {
    pub fn new() -> Self {
        OBJECT_COUNT.fetch_add(1, Ordering::SeqCst);
        Self(())
    }
}

impl Drop for ObjectGuard {
    fn drop(&mut self) {
        OBJECT_COUNT.fetch_sub(1, Ordering::SeqCst);
    }
}

pub fn add_lock_count(delta: isize) {
    LOCK_COUNT.fetch_add(delta, Ordering::SeqCst);
}

/// `true` when it is safe for COM to unload this DLL.
pub fn can_unload() -> bool {
    OBJECT_COUNT.load(Ordering::SeqCst) == 0 && LOCK_COUNT.load(Ordering::SeqCst) <= 0
}

pub fn live_object_count() -> usize {
    OBJECT_COUNT.load(Ordering::SeqCst)
}

/// A COM interface pointer that is safe to move/share between threads.
///
/// # Safety
///
/// Every `T: Interface` used here is a reference-counted COM interface whose
/// `AddRef`/`Release` are thread-safe (all interfaces we hold are implemented
/// by COM/quartz or by us with atomic refcounts). The pointed-to *object* is
/// only accessed through `Core`'s mutexes, never through this wrapper, so the
/// wrapper itself is safe to share. This mirrors the standard DirectShow
/// pattern of sharing interface pointers across the streaming and control
/// threads.
pub struct SendCom<T: Interface>(pub T);

impl<T: Interface> SendCom<T> {
    pub fn new(value: T) -> Self {
        Self(value)
    }

    pub fn get(&self) -> &T {
        &self.0
    }
}

impl<T: Interface> Clone for SendCom<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

unsafe impl<T: Interface> Send for SendCom<T> {}
unsafe impl<T: Interface> Sync for SendCom<T> {}

/// Creates the `windows` error for an HRESULT constant.
pub fn hr_error(hr: windows::core::HRESULT) -> Error {
    Error::from_hresult(hr)
}

/// Case-sensitive comparison of a NUL-terminated wide string with a Rust `str`.
pub fn pcwstr_equals(pcwstr: windows::core::PCWSTR, rust: &str) -> bool {
    if pcwstr.0.is_null() {
        return false;
    }
    let mut expected = rust.encode_utf16();
    let mut index = 0isize;
    loop {
        // SAFETY: DirectShow passes a NUL-terminated string that stays valid
        // for the duration of this call; we stop at the first NUL.
        let unit = unsafe { *pcwstr.0.offset(index) };
        match expected.next() {
            Some(want) => {
                if unit != want {
                    return false;
                }
            }
            None => return unit == 0,
        }
        index += 1;
    }
}

/// Locks a mutex, recovering the data if a previous holder panicked.
///
/// COM must never propagate a panic; recovering the poisoned value keeps the
/// filter usable instead of aborting across the FFI boundary.
pub fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match m.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
