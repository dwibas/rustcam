//! The filter's single output pin.
//!
//! Implements `IPin`, `IAMStreamConfig` and `IKsPropertySet`.
//!
//! `IKsPropertySet` is not optional in practice: ffmpeg's dshow input filters
//! pins by querying `AMPROPSETID_Pin` / `AMPROPERTY_PIN_CATEGORY` and only
//! considers pins that report `PIN_CATEGORY_CAPTURE` (see
//! libavdevice/dshow.c, `dshow_cycle_pins`).
//!
//! The pin owns the connection: it creates the downstream allocator with
//! `CLSID_MemoryAllocator`, asks the downstream `IMemInputPin` to adopt it with
//! `NotifyAllocator`, and the streaming thread in `stream.rs` pulls samples
//! from that allocator and calls `IMemInputPin::Receive`.

use std::ffi::c_void;
use std::mem::{size_of, ManuallyDrop};

use windows::core::{implement, Interface, Result, GUID, HRESULT, PWSTR};
use windows::Win32::Foundation::{
    E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, S_FALSE, S_OK,
};
use windows::Win32::Media::DirectShow::{
    IAMStreamConfig, IAMStreamConfig_Impl, IEnumMediaTypes, IMemAllocator, IMemInputPin, IPin,
    IPin_Impl, ALLOCATOR_PROPERTIES, PINDIR_OUTPUT, PIN_DIRECTION, PIN_INFO,
    VFW_E_ALREADY_CONNECTED, VFW_E_INVALIDMEDIATYPE, VFW_E_NOT_CONNECTED, VFW_E_NOT_STOPPED,
    VFW_E_WRONG_STATE, VIDEO_STREAM_CONFIG_CAPS,
};
use windows::Win32::Media::KernelStreaming::{IKsPropertySet, IKsPropertySet_Impl};
use windows::Win32::Media::MediaFoundation::AM_MEDIA_TYPE;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

use crate::com_util::{hr_error, lock, ObjectGuard, SendCom};
use crate::enums::create_enum_media_types;
use crate::guids::{
    ALLOCATOR_BUFFERS, AMPROPERTY_PIN_CATEGORY, AMPROPSETID_PIN, CLSID_MEMORY_ALLOCATOR,
    PIN_CATEGORY_CAPTURE, PIN_NAME, SUPPORTED_SIZES,
};
use crate::media_type::{
    alloc_media_type, co_task_wstr, copy_media_type_into, copy_name_into, fill_stream_caps,
    format_from_media_type, free_media_type, VideoFormat,
};
use crate::state::Core;
use windows::Win32::Media::DirectShow::State_Stopped;

/// Creates the filter's output pin and returns it as a COM interface.
pub fn create_pin(core: std::sync::Arc<Core>) -> IPin {
    let pin = OutputPin {
        core,
        _guard: ObjectGuard::new(),
    };
    pin.into()
}

#[implement(IPin, IAMStreamConfig, IKsPropertySet)]
pub struct OutputPin {
    core: std::sync::Arc<Core>,
    _guard: ObjectGuard,
}

impl IPin_Impl for OutputPin_Impl {
    fn Connect(
        &self,
        preceivepin: windows::core::Ref<'_, IPin>,
        pmt: *const AM_MEDIA_TYPE,
    ) -> Result<()> {
        let receive = preceivepin.ok()?;
        trace!("pin Connect: entry pmt_null={}", pmt.is_null());

        if lock(&self.core.conn).is_connected() {
            return Err(hr_error(VFW_E_ALREADY_CONNECTED));
        }

        // The downstream input pin must support IMemInputPin.
        let mem_input: IMemInputPin = receive.cast()?;
        trace!("pin Connect: downstream IMemInputPin ok");

        // Negotiated format: honour the caller's media type when given,
        // otherwise use whatever IAMStreamConfig selected.
        let requested = if pmt.is_null() {
            lock(&self.core.conn).selected
        } else {
            // SAFETY: DirectShow guarantees `pmt` points to a valid media type.
            match unsafe { format_from_media_type(pmt) } {
                Some(fmt) => fmt,
                None => return Err(hr_error(VFW_E_INVALIDMEDIATYPE)),
            }
        };

        // SAFETY: allocation is checked, and the block is freed at the end of
        // this function after ReceiveConnection has deep-copied what it needs.
        let mt = unsafe { alloc_media_type(requested) };
        if mt.is_null() {
            return Err(hr_error(E_OUTOFMEMORY));
        }

        let result = (|| -> Result<()> {
            // Interface index 0 is the COM identity, and `IPin` is listed first
            // in `#[implement]`, so the outer object address *is* our IPin.
            let self_raw = self as *const OutputPin_Impl as *mut c_void;
            // SAFETY: `self` is the live IPin object this call runs on.
            let me: &IPin =
                unsafe { IPin::from_raw_borrowed(&self_raw) }.ok_or_else(|| hr_error(E_POINTER))?;
            // SAFETY: `receive` is a live downstream pin, `me` is our own pin,
            // and `mt` is a valid media type. The downstream pin AddRefs us.
            unsafe { receive.ReceiveConnection(me, mt) }?;
            trace!("pin Connect: ReceiveConnection ok");

            // Standard push-source negotiation: create the allocator, ask the
            // downstream pin to adopt it, then stream samples from it.
            // SAFETY: CLSID_MemoryAllocator is the OS allocator; COM is
            // initialised by the host (DirectShow requires it).
            let allocator: IMemAllocator =
                unsafe { CoCreateInstance(&CLSID_MEMORY_ALLOCATOR, None, CLSCTX_INPROC_SERVER) }?;
            let props = ALLOCATOR_PROPERTIES {
                cBuffers: ALLOCATOR_BUFFERS,
                cbBuffer: requested.frame_bytes() as i32,
                cbAlign: 1,
                cbPrefix: 0,
            };
            // SAFETY: allocator is live; props is a valid pointer.
            let actual = unsafe { allocator.SetProperties(&props) }?;
            trace!(
                "pin Connect: allocator requested={} actual={} buffers={}",
                props.cbBuffer,
                actual.cbBuffer,
                actual.cBuffers
            );
            let buffer_size = if actual.cbBuffer > 0 {
                actual.cbBuffer as usize
            } else {
                requested.frame_bytes()
            };
            // SAFETY: live allocator and downstream pin. `false` = read/write.
            unsafe { mem_input.NotifyAllocator(&allocator, false) }?;
            trace!(
                "pin Connect: NotifyAllocator ok, format {}x{}",
                requested.width,
                requested.height
            );

            let mut conn = lock(&self.core.conn);
            conn.downstream = Some(SendCom::new(receive.clone()));
            conn.mem_input = Some(SendCom::new(mem_input.clone()));
            conn.allocator = Some(SendCom::new(allocator));
            conn.buffer_size = buffer_size;
            conn.media_type = Some(requested);
            Ok(())
        })();

        // SAFETY: we allocated `mt` in this function and own it.
        unsafe { free_media_type(mt) };
        result
    }

    fn ReceiveConnection(
        &self,
        _pconnector: windows::core::Ref<'_, IPin>,
        _pmt: *const AM_MEDIA_TYPE,
    ) -> Result<()> {
        // We are an output pin; connections are initiated through Connect.
        Err(hr_error(VFW_E_INVALIDMEDIATYPE))
    }

    fn Disconnect(&self) -> Result<()> {
        if self.core.current_state() != State_Stopped {
            return Err(hr_error(VFW_E_NOT_STOPPED));
        }
        let mut conn = lock(&self.core.conn);
        if !conn.is_connected() {
            return Err(hr_error(VFW_E_NOT_CONNECTED));
        }
        if let Some(allocator) = conn.allocator.take() {
            // SAFETY: live allocator held by this filter.
            unsafe {
                let _ = allocator.get().Decommit();
            }
        }
        conn.mem_input = None;
        conn.downstream = None;
        conn.media_type = None;
        conn.buffer_size = 0;
        Ok(())
    }

    fn ConnectedTo(&self) -> Result<IPin> {
        lock(&self.core.conn)
            .downstream
            .clone()
            .map(|p| p.0)
            .ok_or_else(|| hr_error(VFW_E_NOT_CONNECTED))
    }

    fn ConnectionMediaType(&self, pmt: *mut AM_MEDIA_TYPE) -> Result<()> {
        if pmt.is_null() {
            return Err(hr_error(E_POINTER));
        }
        let fmt = lock(&self.core.conn)
            .media_type
            .ok_or_else(|| hr_error(VFW_E_NOT_CONNECTED))?;
        // SAFETY: allocate a template type, deep-copy it into the caller's
        // struct, then free the template.
        unsafe {
            let template = alloc_media_type(fmt);
            if template.is_null() {
                return Err(hr_error(E_OUTOFMEMORY));
            }
            let ok = copy_media_type_into(pmt, template);
            free_media_type(template);
            if ok {
                Ok(())
            } else {
                Err(hr_error(E_OUTOFMEMORY))
            }
        }
    }

    fn QueryPinInfo(&self, pinfo: *mut PIN_INFO) -> Result<()> {
        if pinfo.is_null() {
            return Err(hr_error(E_POINTER));
        }
        // QueryPinInfo must return an AddRef'd filter pointer: callers (ffmpeg
        // among them) release it unconditionally.
        let raw = self
            .core
            .filter_ptr
            .load(std::sync::atomic::Ordering::Acquire);
        // SAFETY: the raw pointer refers to the filter object that owns this
        // pin; while the pin is alive the filter is alive (the filter holds a
        // reference to this pin). `from_raw_borrowed` + `clone` AddRefs it.
        let filter =
            unsafe { windows::Win32::Media::DirectShow::IBaseFilter::from_raw_borrowed(&raw) }
                .map(|f| f.clone());
        let mut info = PIN_INFO::default();
        info.dir = PINDIR_OUTPUT;
        copy_name_into(&mut info.achName, PIN_NAME);
        info.pFilter = ManuallyDrop::new(filter);
        // SAFETY: caller-provided storage; PIN_INFO contains ManuallyDrop
        // fields so overwriting it cannot leak or double-free.
        unsafe { pinfo.write(info) };
        Ok(())
    }

    fn QueryDirection(&self) -> Result<PIN_DIRECTION> {
        Ok(PINDIR_OUTPUT)
    }

    fn QueryId(&self) -> Result<PWSTR> {
        // SAFETY: caller (DirectShow/ffmpeg) frees the CoTaskMemAlloc block.
        let id = unsafe { co_task_wstr(PIN_NAME) };
        if id.is_null() {
            return Err(hr_error(E_OUTOFMEMORY));
        }
        Ok(id)
    }

    fn QueryAccept(&self, pmt: *const AM_MEDIA_TYPE) -> HRESULT {
        // SAFETY: DirectShow hands us a valid media type pointer here.
        if unsafe { format_from_media_type(pmt) }.is_some() {
            S_OK
        } else {
            S_FALSE
        }
    }

    fn EnumMediaTypes(&self) -> Result<IEnumMediaTypes> {
        let formats = SUPPORTED_SIZES
            .iter()
            .map(|&(w, h)| VideoFormat::new(w, h))
            .collect();
        Ok(create_enum_media_types(formats))
    }

    fn QueryInternalConnections(
        &self,
        _appin: windows::core::OutRef<'_, IPin>,
        _npin: *mut u32,
    ) -> Result<()> {
        Err(hr_error(E_NOTIMPL))
    }

    fn EndOfStream(&self) -> Result<()> {
        Ok(())
    }

    fn BeginFlush(&self) -> Result<()> {
        Ok(())
    }

    fn EndFlush(&self) -> Result<()> {
        Ok(())
    }

    fn NewSegment(&self, _tstart: i64, _tstop: i64, _drate: f64) -> Result<()> {
        Ok(())
    }
}

impl IAMStreamConfig_Impl for OutputPin_Impl {
    fn SetFormat(&self, pmt: *const AM_MEDIA_TYPE) -> Result<()> {
        if !self.core.can_reconfigure() {
            return Err(hr_error(VFW_E_WRONG_STATE));
        }
        // SAFETY: caller provides a valid media type.
        let fmt = unsafe { format_from_media_type(pmt) }
            .ok_or_else(|| hr_error(VFW_E_INVALIDMEDIATYPE))?;
        lock(&self.core.conn).selected = fmt;
        Ok(())
    }

    fn GetFormat(&self) -> Result<*mut AM_MEDIA_TYPE> {
        let fmt = lock(&self.core.conn).selected;
        // SAFETY: caller frees with CoTaskMemFree per DirectShow contract.
        let mt = unsafe { alloc_media_type(fmt) };
        if mt.is_null() {
            Err(hr_error(E_OUTOFMEMORY))
        } else {
            Ok(mt)
        }
    }

    fn GetNumberOfCapabilities(&self, picount: *mut i32, pisize: *mut i32) -> Result<()> {
        if picount.is_null() || pisize.is_null() {
            return Err(hr_error(E_POINTER));
        }
        // SAFETY: caller-provided out parameters.
        unsafe {
            *picount = SUPPORTED_SIZES.len() as i32;
            *pisize = size_of::<VIDEO_STREAM_CONFIG_CAPS>() as i32;
        }
        Ok(())
    }

    fn GetStreamCaps(
        &self,
        iindex: i32,
        ppmt: *mut *mut AM_MEDIA_TYPE,
        pscc: *mut u8,
    ) -> Result<()> {
        if ppmt.is_null() || pscc.is_null() {
            return Err(hr_error(E_POINTER));
        }
        let index = iindex as usize;
        if iindex < 0 || index >= SUPPORTED_SIZES.len() {
            return Err(hr_error(E_INVALIDARG));
        }
        let (w, h) = SUPPORTED_SIZES[index];
        let fmt = VideoFormat::new(w, h);
        // SAFETY: caller frees the media type; caps buffer is sized per
        // GetNumberOfCapabilities.
        unsafe {
            let mt = alloc_media_type(fmt);
            if mt.is_null() {
                return Err(hr_error(E_OUTOFMEMORY));
            }
            *ppmt = mt;
            fill_stream_caps(pscc, fmt);
        }
        Ok(())
    }
}

impl IKsPropertySet_Impl for OutputPin_Impl {
    fn Set(
        &self,
        _guidpropset: *const GUID,
        _dwpropid: u32,
        _pinstancedata: *const c_void,
        _cbinstancedata: u32,
        _ppropdata: *const c_void,
        _cbpropdata: u32,
    ) -> Result<()> {
        Err(hr_error(E_NOTIMPL))
    }

    fn Get(
        &self,
        guidpropset: *const GUID,
        dwpropid: u32,
        _pinstancedata: *const c_void,
        _cbinstancedata: u32,
        ppropdata: *mut c_void,
        cbpropdata: u32,
        pcbreturned: *mut u32,
    ) -> Result<()> {
        if guidpropset.is_null() || pcbreturned.is_null() {
            return Err(hr_error(E_POINTER));
        }
        // SAFETY: DirectShow/ffmpeg passes a valid property GUID pointer.
        unsafe {
            if *guidpropset == AMPROPSETID_PIN && dwpropid == AMPROPERTY_PIN_CATEGORY {
                if ppropdata.is_null() || (cbpropdata as usize) < size_of::<GUID>() {
                    return Err(hr_error(E_INVALIDARG));
                }
                (ppropdata as *mut GUID).write(PIN_CATEGORY_CAPTURE);
                *pcbreturned = size_of::<GUID>() as u32;
                Ok(())
            } else {
                Err(hr_error(E_NOTIMPL))
            }
        }
    }

    fn QuerySupported(&self, guidpropset: *const GUID, dwpropid: u32) -> Result<u32> {
        if guidpropset.is_null() {
            return Err(hr_error(E_POINTER));
        }
        // SAFETY: property GUID pointer from the caller.
        let supported =
            unsafe { *guidpropset == AMPROPSETID_PIN && dwpropid == AMPROPERTY_PIN_CATEGORY };
        if supported {
            // KSPROPERTY_SUPPORT_GET
            Ok(1)
        } else {
            Err(hr_error(E_NOTIMPL))
        }
    }
}
