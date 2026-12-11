//! The `IBaseFilter` object: "RustCam Virtual Camera".
//!
//! The filter owns one output pin and delegates state transitions to the
//! shared [`Core`]. It is a push source: in `Run` it starts the streaming
//! thread, in `Pause`/`Stop` it lets the thread idle/exit.

use std::mem::ManuallyDrop;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use windows::core::{implement, Interface, Result, GUID, PCWSTR, PWSTR};
use windows::Win32::Foundation::{E_NOTIMPL, E_POINTER};
use windows::Win32::Media::DirectShow::{
    IBaseFilter, IBaseFilter_Impl, IEnumPins, IFilterGraph, IPin, State_Running, State_Stopped,
    FILTER_INFO,
};
use windows::Win32::Media::IReferenceClock;
use windows::Win32::System::Com::{IPersist, IPersist_Impl};

use crate::com_util::{hr_error, lock, ObjectGuard, SendCom};
use crate::enums::create_enum_pins;
use crate::guids::{CLSID_RUSTCAM_VIRTUAL_CAMERA, FRIENDLY_NAME, PIN_NAME};
use crate::media_type::{copy_name_into, copy_pcwstr_into};
use crate::state::Core;

/// Creates a fresh virtual camera filter and returns its `IBaseFilter`.
pub fn create_filter() -> Result<IBaseFilter> {
    trace!("create_filter: start");
    let default_format = crate::source::detect_default_format();
    trace!(
        "create_filter: default format {}x{}",
        default_format.width,
        default_format.height
    );
    let core = Arc::new(Core::new(default_format));
    let pin = crate::pin::create_pin(core.clone());
    let filter = VirtualCamera {
        core: core.clone(),
        pin: SendCom::new(pin),
        _guard: ObjectGuard::new(),
    };
    let filter: IBaseFilter = filter.into();
    // The pin needs the filter pointer for IPin::QueryPinInfo.
    core.filter_ptr.store(filter.as_raw(), Ordering::SeqCst);
    trace!("create_filter: filter created");
    Ok(filter)
}

#[implement(IBaseFilter, windows::Win32::Media::DirectShow::IMediaFilter, IPersist)]
pub struct VirtualCamera {
    core: Arc<Core>,
    /// Strong reference to our only pin. The pin holds a *raw* filter pointer
    /// for `QueryPinInfo`, so there is no reference-count cycle.
    pin: SendCom<IPin>,
    _guard: ObjectGuard,
}

impl Drop for VirtualCamera {
    fn drop(&mut self) {
        // Never let a COM object unload while its streaming thread is alive.
        self.core.ensure_stopped();
    }
}

impl IBaseFilter_Impl for VirtualCamera_Impl {
    fn EnumPins(&self) -> Result<IEnumPins> {
        trace!("filter EnumPins");
        Ok(create_enum_pins(vec![self.pin.0.clone()]))
    }

    fn FindPin(&self, id: &PCWSTR) -> Result<IPin> {
        if crate::com_util::pcwstr_equals(*id, PIN_NAME) {
            Ok(self.pin.0.clone())
        } else {
            // VFW_E_NOT_FOUND
            Err(hr_error(windows::core::HRESULT(0x8004_0216u32 as i32)))
        }
    }

    fn QueryFilterInfo(&self, pinfo: *mut FILTER_INFO) -> Result<()> {
        if pinfo.is_null() {
            return Err(hr_error(E_POINTER));
        }
        let (name, graph) = {
            let state = lock(&self.core.state);
            let name = if state.name[0] != 0 {
                state.name
            } else {
                let mut buf = [0u16; 128];
                copy_name_into(&mut buf, FRIENDLY_NAME);
                buf
            };
            (name, state.graph.clone().map(|g| g.0))
        };
        let mut info = FILTER_INFO::default();
        info.achName = name;
        // FILTER_INFO::pGraph is AddRef'd by contract.
        info.pGraph = ManuallyDrop::new(graph);
        // SAFETY: caller-provided storage of a FILTER_INFO (ManuallyDrop
        // fields, so raw overwrite is sound).
        unsafe { pinfo.write(info) };
        Ok(())
    }

    fn JoinFilterGraph(
        &self,
        pgraph: windows::core::Ref<'_, IFilterGraph>,
        pname: &PCWSTR,
    ) -> Result<()> {
        let mut state = lock(&self.core.state);
        // Replacing the graph drops (releases) the previous AddRef.
        state.graph = pgraph.as_ref().map(|g| SendCom::new(g.clone()));
        if !pname.0.is_null() {
            let mut buf = [0u16; 128];
            copy_pcwstr_into(&mut buf, *pname);
            if buf[0] != 0 {
                state.name = buf;
            }
        }
        Ok(())
    }

    fn QueryVendorInfo(&self) -> Result<PWSTR> {
        Err(hr_error(E_NOTIMPL))
    }
}

impl windows::Win32::Media::DirectShow::IMediaFilter_Impl for VirtualCamera_Impl {
    fn Stop(&self) -> Result<()> {
        trace!("filter Stop: entry");
        self.core.set_state(State_Stopped);
        self.core.stop_stream();
        trace!("filter Stop: done");
        Ok(())
    }

    fn Pause(&self) -> Result<()> {
        // A live source does not need to preroll: the worker simply stops
        // delivering while paused and resumes in Run.
        trace!("filter Pause");
        self.core.set_paused();
        Ok(())
    }

    fn Run(&self, _tstart: i64) -> Result<()> {
        trace!("filter Run: entry");
        let previous = self.core.set_state(State_Running);
        // The graph manager normally transitions Stopped -> Paused -> Running,
        // so `previous` is often State_Paused. Start the worker whenever we are
        // not already running (start_stream is idempotent).
        if previous != State_Running {
            self.core.start_stream();
        }
        trace!("filter Run: done previous={}", previous.0);
        Ok(())
    }

    fn GetState(
        &self,
        _dwmillisecstimeout: u32,
    ) -> Result<windows::Win32::Media::DirectShow::FILTER_STATE> {
        Ok(self.core.current_state())
    }

    fn SetSyncSource(&self, pclock: windows::core::Ref<'_, IReferenceClock>) -> Result<()> {
        lock(&self.core.state).clock = pclock.as_ref().map(|c| SendCom::new(c.clone()));
        Ok(())
    }

    fn GetSyncSource(&self) -> Result<IReferenceClock> {
        match lock(&self.core.state).clock.clone() {
            Some(clock) => Ok(clock.0),
            // The filter graph always sets a sync source before running; if
            // queried earlier there is genuinely no clock.
            None => Err(hr_error(E_NOTIMPL)),
        }
    }
}

impl IPersist_Impl for VirtualCamera_Impl {
    fn GetClassID(&self) -> Result<GUID> {
        Ok(CLSID_RUSTCAM_VIRTUAL_CAMERA)
    }
}
