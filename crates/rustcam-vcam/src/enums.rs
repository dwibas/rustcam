//! `IEnumPins` and `IEnumMediaTypes` implementations.
//!
//! `IEnumPins` always holds exactly one pin (the filter is a push source with a
//! single output pin), but it is implemented as a generic list because that is
//! how the DirectShow contract works.

use std::sync::Mutex;

use windows::core::{implement, Result, HRESULT};
use windows::Win32::Foundation::{E_POINTER, S_FALSE, S_OK};
use windows::Win32::Media::DirectShow::{
    IEnumMediaTypes, IEnumMediaTypes_Impl, IEnumPins, IEnumPins_Impl, IPin,
};
use windows::Win32::Media::MediaFoundation::AM_MEDIA_TYPE;

use crate::com_util::{lock, ObjectGuard, SendCom};
use crate::media_type::{alloc_media_type, VideoFormat};

/// Creates the enumerator returned by `IBaseFilter::EnumPins`.
pub fn create_enum_pins(pins: Vec<IPin>) -> IEnumPins {
    let enumerator = EnumPins {
        pins: pins.into_iter().map(SendCom::new).collect(),
        index: Mutex::new(0),
        _guard: ObjectGuard::new(),
    };
    enumerator.into()
}

/// Creates the enumerator returned by `IPin::EnumMediaTypes`.
pub fn create_enum_media_types(formats: Vec<VideoFormat>) -> IEnumMediaTypes {
    let enumerator = EnumMediaTypes {
        formats,
        index: Mutex::new(0),
        _guard: ObjectGuard::new(),
    };
    enumerator.into()
}

#[implement(IEnumPins)]
pub struct EnumPins {
    pins: Vec<SendCom<IPin>>,
    index: Mutex<usize>,
    _guard: ObjectGuard,
}

impl IEnumPins_Impl for EnumPins_Impl {
    fn Next(&self, cpins: u32, pppins: *mut Option<IPin>, pcfetched: *mut u32) -> HRESULT {
        if pppins.is_null() {
            return E_POINTER;
        }
        let mut index = lock(&self.index);
        let remaining = self.pins.len().saturating_sub(*index);
        let count = (cpins as usize).min(remaining);
        // SAFETY: caller provides storage for `cpins` interface pointers. The
        // slots are raw out-parameters: they may contain uninitialised bytes
        // (C callers pass `IPin *pin;`), so they must be *written*, never
        // assigned to -- assignment would drop the pre-existing garbage value
        // and call Release on a bogus pointer.
        unsafe {
            for i in 0..count {
                // SAFETY: index + i < pins.len() by construction above.
                std::ptr::write(pppins.add(i), Some(self.pins[*index + i].0.clone()));
            }
            if !pcfetched.is_null() {
                *pcfetched = count as u32;
            }
        }
        *index += count;
        if count == 0 {
            S_FALSE
        } else {
            S_OK
        }
    }

    fn Skip(&self, cpins: u32) -> Result<()> {
        let mut index = lock(&self.index);
        *index = (*index + cpins as usize).min(self.pins.len());
        Ok(())
    }

    fn Reset(&self) -> Result<()> {
        *lock(&self.index) = 0;
        Ok(())
    }

    fn Clone(&self) -> Result<IEnumPins> {
        let index = *lock(&self.index);
        let cloned = EnumPins {
            pins: self.pins.clone(),
            index: Mutex::new(index),
            _guard: ObjectGuard::new(),
        };
        Ok(cloned.into())
    }
}

#[implement(IEnumMediaTypes)]
pub struct EnumMediaTypes {
    formats: Vec<VideoFormat>,
    index: Mutex<usize>,
    _guard: ObjectGuard,
}

impl IEnumMediaTypes_Impl for EnumMediaTypes_Impl {
    fn Next(
        &self,
        cmediatypes: u32,
        ppmediatypes: *mut *mut AM_MEDIA_TYPE,
        pcfetched: *mut u32,
    ) -> HRESULT {
        if ppmediatypes.is_null() {
            return E_POINTER;
        }
        let mut index = lock(&self.index);
        let remaining = self.formats.len().saturating_sub(*index);
        let count = (cmediatypes as usize).min(remaining);
        // SAFETY: caller provides storage for `cmediatypes` media-type
        // pointers. Slots are raw out-parameters and may be uninitialised, so
        // they are written, never assigned to.
        unsafe {
            for i in 0..count {
                // SAFETY: index + i < formats.len() by construction above.
                let fmt = self.formats[*index + i];
                let mt = alloc_media_type(fmt);
                if mt.is_null() {
                    for written in 0..i {
                        crate::media_type::free_media_type(std::ptr::read(
                            ppmediatypes.add(written),
                        ));
                    }
                    return HRESULT(0x8007_000Eu32 as i32); // E_OUTOFMEMORY
                }
                std::ptr::write(ppmediatypes.add(i), mt);
            }
            if !pcfetched.is_null() {
                *pcfetched = count as u32;
            }
        }
        *index += count;
        if count == 0 {
            S_FALSE
        } else {
            S_OK
        }
    }

    fn Skip(&self, cmediatypes: u32) -> Result<()> {
        let mut index = lock(&self.index);
        *index = (*index + cmediatypes as usize).min(self.formats.len());
        Ok(())
    }

    fn Reset(&self) -> Result<()> {
        *lock(&self.index) = 0;
        Ok(())
    }

    fn Clone(&self) -> Result<IEnumMediaTypes> {
        let index = *lock(&self.index);
        let cloned = EnumMediaTypes {
            formats: self.formats.clone(),
            index: Mutex::new(index),
            _guard: ObjectGuard::new(),
        };
        Ok(cloned.into())
    }
}
