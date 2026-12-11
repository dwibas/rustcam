//! Media-type helpers: `AM_MEDIA_TYPE` / `VIDEOINFOHEADER` construction,
//! deep copies, validation and `VIDEO_STREAM_CONFIG_CAPS` filling.
//!
//! All allocations returned to DirectShow use `CoTaskMemAlloc`, because the
//! caller (ffmpeg, Quartz, GraphEdit, ...) frees them with `CoTaskMemFree`.
//! We never hand out Rust-allocated `pbFormat` blocks.

use std::mem::{size_of, zeroed};
use std::ptr::write;

use windows::core::PWSTR;
use windows::Win32::Foundation::{FALSE, RECT, SIZE, TRUE};
use windows::Win32::Graphics::Gdi::BITMAPINFOHEADER;
use windows::Win32::Media::MediaFoundation::{AM_MEDIA_TYPE, VIDEOINFOHEADER};
use windows::Win32::System::Com::{CoTaskMemAlloc, CoTaskMemFree};

use crate::guids::{
    AVG_TIME_PER_FRAME, BI_RGB, BYTES_PER_PIXEL, FORMAT_VIDEOINFO, FPS, MEDIASUBTYPE_RGB32,
    MEDIATYPE_VIDEO,
};

/// A single advertised/negotiated frame size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoFormat {
    pub width: u32,
    pub height: u32,
}

impl VideoFormat {
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    /// Number of bytes of one RGB32/BGRA frame (stride == width * 4).
    pub const fn frame_bytes(&self) -> usize {
        self.width as usize * self.height as usize * BYTES_PER_PIXEL as usize
    }

    /// Stride in bytes.
    pub const fn stride(&self) -> u32 {
        self.width * BYTES_PER_PIXEL
    }

    pub fn is_usable(&self) -> bool {
        self.width >= 16 && self.height >= 16 && self.width <= 8192 && self.height <= 8192
    }
}

impl Default for VideoFormat {
    fn default() -> Self {
        Self::new(crate::guids::DEFAULT_WIDTH, crate::guids::DEFAULT_HEIGHT)
    }
}

/// Allocates a fully-populated `AM_MEDIA_TYPE` (with `pbFormat` pointing at a
/// `VIDEOINFOHEADER`). Both blocks are owned by the caller and must be released
/// with [`free_media_type`] / `CoTaskMemFree`.
///
/// Returns null when either allocation fails.
pub unsafe fn alloc_media_type(fmt: VideoFormat) -> *mut AM_MEDIA_TYPE {
    // SAFETY: CoTaskMemAlloc returns null on failure or a block of at least the
    // requested size; we check both allocations before writing.
    unsafe {
        let mt = CoTaskMemAlloc(size_of::<AM_MEDIA_TYPE>()) as *mut AM_MEDIA_TYPE;
        if mt.is_null() {
            return std::ptr::null_mut();
        }
        let pb = CoTaskMemAlloc(size_of::<VIDEOINFOHEADER>()) as *mut u8;
        if pb.is_null() {
            CoTaskMemFree(Some(mt as *const _));
            return std::ptr::null_mut();
        }

        let mut bmi: BITMAPINFOHEADER = zeroed();
        bmi.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bmi.biWidth = fmt.width as i32;
        // Positive height == bottom-up DIB rows. The streaming thread writes
        // the frame bottom-up, which is the DirectShow RGB32 convention and
        // keeps ffmpeg's rawvideo path happy.
        bmi.biHeight = fmt.height as i32;
        bmi.biPlanes = 1;
        bmi.biBitCount = 32;
        bmi.biCompression = BI_RGB;
        bmi.biSizeImage = fmt.frame_bytes() as u32;

        let mut vih: VIDEOINFOHEADER = zeroed();
        vih.rcSource = RECT {
            left: 0,
            top: 0,
            right: fmt.width as i32,
            bottom: fmt.height as i32,
        };
        vih.rcTarget = vih.rcSource;
        vih.dwBitRate = (fmt.width * fmt.height * BYTES_PER_PIXEL * FPS) as u32;
        vih.dwBitErrorRate = 0;
        vih.AvgTimePerFrame = AVG_TIME_PER_FRAME;
        vih.bmiHeader = bmi;
        write(pb as *mut VIDEOINFOHEADER, vih);

        write(
            mt,
            AM_MEDIA_TYPE {
                majortype: MEDIATYPE_VIDEO,
                subtype: MEDIASUBTYPE_RGB32,
                bFixedSizeSamples: TRUE,
                bTemporalCompression: FALSE,
                lSampleSize: fmt.frame_bytes() as u32,
                formattype: FORMAT_VIDEOINFO,
                pUnk: std::mem::ManuallyDrop::new(None),
                cbFormat: size_of::<VIDEOINFOHEADER>() as u32,
                pbFormat: pb,
            },
        );
        mt
    }
}

/// Releases an `AM_MEDIA_TYPE` previously returned by [`alloc_media_type`] (or
/// any DirectShow-allocated media type). Tolerates a null pointer.
pub unsafe fn free_media_type(mt: *mut AM_MEDIA_TYPE) {
    if mt.is_null() {
        return;
    }
    // SAFETY: caller contract: `mt` was allocated with CoTaskMemAlloc and
    // `pbFormat` is either null or a CoTaskMemAlloc block (DirectShow ABI).
    unsafe {
        let pb = (*mt).pbFormat;
        if !pb.is_null() {
            CoTaskMemFree(Some(pb as *const _));
            (*mt).pbFormat = std::ptr::null_mut();
        }
        CoTaskMemFree(Some(mt as *const _));
    }
}

/// Deep-copies `src` into the caller-provided `dst` storage (`*mut
/// AM_MEDIA_TYPE`, as used by `IPin::ConnectionMediaType`). The `pbFormat`
/// block is freshly allocated with CoTaskMemAlloc; the caller owns it.
///
/// Returns false on a null/garbage argument.
pub unsafe fn copy_media_type_into(dst: *mut AM_MEDIA_TYPE, src: *const AM_MEDIA_TYPE) -> bool {
    if dst.is_null() || src.is_null() {
        return false;
    }
    // SAFETY: both pointers are caller-provided and valid per the COM contract.
    unsafe {
        let src = &*src;
        let mut pb_new: *mut u8 = std::ptr::null_mut();
        if src.cbFormat > 0 && !src.pbFormat.is_null() {
            pb_new = CoTaskMemAlloc(src.cbFormat as usize) as *mut u8;
            if pb_new.is_null() {
                return false;
            }
            std::ptr::copy_nonoverlapping(src.pbFormat, pb_new, src.cbFormat as usize);
        }
        write(
            dst,
            AM_MEDIA_TYPE {
                majortype: src.majortype,
                subtype: src.subtype,
                bFixedSizeSamples: src.bFixedSizeSamples,
                bTemporalCompression: src.bTemporalCompression,
                lSampleSize: src.lSampleSize,
                formattype: src.formattype,
                pUnk: std::mem::ManuallyDrop::new(None),
                cbFormat: src.cbFormat,
                pbFormat: pb_new,
            },
        );
        true
    }
}

/// Extracts and validates an RGB32 video format from a media type.
///
/// Accepts only `MEDIATYPE_Video` / `MEDIASUBTYPE_RGB32` / `FORMAT_VideoInfo`
/// with `biBitCount == 32` and `BI_RGB`, exactly what we advertise.
pub unsafe fn format_from_media_type(mt: *const AM_MEDIA_TYPE) -> Option<VideoFormat> {
    if mt.is_null() {
        return None;
    }
    // SAFETY: we read the structure the caller points at; `pbFormat` is only
    // dereferenced after checking it is non-null and large enough.
    unsafe {
        let mt = &*mt;
        if mt.majortype != MEDIATYPE_VIDEO
            || mt.subtype != MEDIASUBTYPE_RGB32
            || mt.formattype != FORMAT_VIDEOINFO
            || mt.pbFormat.is_null()
            || (mt.cbFormat as usize) < size_of::<VIDEOINFOHEADER>()
        {
            return None;
        }
        let vih = &*(mt.pbFormat as *const VIDEOINFOHEADER);
        let bmi = &vih.bmiHeader;
        if bmi.biBitCount != 32 || bmi.biCompression != BI_RGB || bmi.biWidth <= 0 {
            return None;
        }
        let w = bmi.biWidth as u32;
        let h = bmi.biHeight.unsigned_abs();
        let fmt = VideoFormat::new(w, h);
        fmt.is_usable().then_some(fmt)
    }
}

/// Fills a caller-provided `VIDEO_STREAM_CONFIG_CAPS` (`IAMStreamConfig::
/// GetStreamCaps` output block, handed to us as `*mut u8`).
///
/// The advertised min/max output size and frame interval are fixed to the
/// single format: we never scale inside the pin, so the only valid size is the
/// one being described (ffmpeg falls back to `SetFormat(GetFormat())` for
/// sizes outside the advertised set, e.g. a phone resolution).
pub unsafe fn fill_stream_caps(caps: *mut u8, fmt: VideoFormat) {
    if caps.is_null() {
        return;
    }
    // SAFETY: DirectShow contract: the buffer is at least
    // size_of::<VIDEO_STREAM_CONFIG_CAPS>() bytes (we hands out exactly that
    // size in GetNumberOfCapabilities).
    unsafe {
        let caps = &mut *(caps as *mut windows::Win32::Media::DirectShow::VIDEO_STREAM_CONFIG_CAPS);
        *caps = zeroed();
        caps.guid = FORMAT_VIDEOINFO;
        caps.VideoStandard = 0;
        let size = SIZE {
            cx: fmt.width as i32,
            cy: fmt.height as i32,
        };
        caps.InputSize = size;
        caps.MinCroppingSize = size;
        caps.MaxCroppingSize = size;
        caps.MinOutputSize = size;
        caps.MaxOutputSize = size;
        caps.MinFrameInterval = AVG_TIME_PER_FRAME;
        caps.MaxFrameInterval = AVG_TIME_PER_FRAME;
        let bps = (fmt.width * fmt.height * BYTES_PER_PIXEL * FPS) as i32;
        caps.MinBitsPerSecond = bps;
        caps.MaxBitsPerSecond = bps;
    }
}

/// Copies a Rust string into a fixed `[u16; N]` DirectShow name buffer
/// (`FILTER_INFO::achName`, `PIN_INFO::achName`), null-terminated.
pub fn copy_name_into(dst: &mut [u16; 128], name: &str) {
    let mut i = 0;
    for unit in name.encode_utf16() {
        if i + 1 >= dst.len() {
            break;
        }
        dst[i] = unit;
        i += 1;
    }
    dst[i] = 0;
}

/// Copies a NUL-terminated `PCWSTR` into a fixed name buffer.
pub fn copy_pcwstr_into(dst: &mut [u16; 128], src: windows::core::PCWSTR) {
    // SAFETY: the caller (DirectShow graph manager) guarantees a valid
    // NUL-terminated string for the duration of the call.
    unsafe {
        if src.is_null() {
            dst[0] = 0;
            return;
        }
        let mut i = 0;
        loop {
            let ch = *src.0.add(i);
            if ch == 0 || i + 1 >= dst.len() {
                dst[i] = 0;
                break;
            }
            dst[i] = ch;
            i += 1;
        }
    }
}

/// Allocates a `CoTaskMemAlloc`'d NUL-terminated UTF-16 copy of `s`.
///
/// The caller owns the result and must free it with `CoTaskMemFree` (the
/// DirectShow convention for `IPin::QueryId`).
pub unsafe fn co_task_wstr(s: &str) -> PWSTR {
    let wide: Vec<u16> = s.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = wide.len() * size_of::<u16>();
    // SAFETY: CoTaskMemAlloc returns null or a block of at least `bytes`.
    unsafe {
        let p = CoTaskMemAlloc(bytes) as *mut u16;
        if p.is_null() {
            return PWSTR(std::ptr::null_mut());
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
        PWSTR(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::zeroed;

    #[test]
    fn media_type_round_trip_and_deep_copy() {
        let format = VideoFormat::new(1280, 720);
        // SAFETY: allocating and freeing CoTaskMem blocks; pointers are checked.
        unsafe {
            let mt = alloc_media_type(format);
            assert!(!mt.is_null());
            assert_eq!((*mt).cbFormat as usize, size_of::<VIDEOINFOHEADER>());
            assert_eq!((*mt).majortype, MEDIATYPE_VIDEO);
            assert_eq!((*mt).subtype, MEDIASUBTYPE_RGB32);
            assert_eq!((*mt).formattype, FORMAT_VIDEOINFO);
            assert_eq!(format_from_media_type(mt), Some(format));

            let mut copy: AM_MEDIA_TYPE = zeroed();
            assert!(copy_media_type_into(&mut copy, mt));
            assert_eq!(format_from_media_type(&copy), Some(format));
            assert_ne!((*mt).pbFormat, copy.pbFormat, "copy must not alias");

            // `copy` lives on the stack, so only its format block is released
            // (free_media_type also frees the AM_MEDIA_TYPE allocation itself).
            CoTaskMemFree(Some(copy.pbFormat as *const _));
            free_media_type(mt);
        }
    }

    #[test]
    fn media_type_validation_rejects_wrong_subtype() {
        let format = VideoFormat::new(640, 480);
        // SAFETY: alloc/validate/free of one media type.
        unsafe {
            let mt = alloc_media_type(format);
            assert!(!mt.is_null());
            (*mt).subtype = MEDIASUBTYPE_RGB32; // still valid
            assert!(format_from_media_type(mt).is_some());
            (*mt).subtype = windows::core::GUID::from_u128(0x47504a4d_0000_0010_8000_00aa00389b71); // MJPG
            assert_eq!(format_from_media_type(mt), None);
            free_media_type(mt);
        }
    }

    #[test]
    fn frame_bytes_and_stride() {
        let format = VideoFormat::new(1920, 1080);
        assert_eq!(format.stride(), 7680);
        assert_eq!(format.frame_bytes(), 7680 * 1080);
        assert!(format.is_usable());
        assert!(!VideoFormat::new(0, 720).is_usable());
    }
}
