//! `IClassFactory` for the virtual camera filter, returned by
//! `DllGetClassObject`.

use windows::core::{implement, Interface, Result, GUID};
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl};

use crate::com_util::{add_lock_count, hr_error, ObjectGuard};

/// CLS_E_NOAGGREGATION (0x80040110): aggregation is not supported.
const CLASS_E_NOAGGREGATION: windows::core::HRESULT = windows::core::HRESULT(0x8004_0110u32 as i32);

#[implement(IClassFactory)]
pub struct ClassFactory {
    _guard: ObjectGuard,
}

/// Creates a class factory for `DllGetClassObject`.
pub fn create_class_factory() -> IClassFactory {
    let factory = ClassFactory {
        _guard: ObjectGuard::new(),
    };
    factory.into()
}

impl IClassFactory_Impl for ClassFactory_Impl {
    fn CreateInstance(
        &self,
        punkouter: windows::core::Ref<'_, windows::core::IUnknown>,
        riid: *const GUID,
        ppvobject: *mut *mut std::ffi::c_void,
    ) -> Result<()> {
        if !punkouter.is_null() {
            return Err(hr_error(CLASS_E_NOAGGREGATION));
        }
        if riid.is_null() || ppvobject.is_null() {
            return Err(hr_error(windows::Win32::Foundation::E_POINTER));
        }
        let filter = crate::filter::create_filter()?;
        // SAFETY: we own `filter`; `query` calls QueryInterface which AddRefs
        // the returned interface for the caller.
        let unknown: windows::core::IUnknown = filter.cast()?;
        let hr = unsafe { unknown.query(riid, ppvobject) };
        if hr.is_err() {
            Err(hr_error(hr))
        } else {
            Ok(())
        }
    }

    fn LockServer(&self, flock: windows::core::BOOL) -> Result<()> {
        add_lock_count(if flock.as_bool() { 1 } else { -1 });
        Ok(())
    }
}
