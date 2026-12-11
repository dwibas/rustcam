//! Diagnostic harness for the virtual camera registration, without ffmpeg.
//!
//! ```text
//! cargo run -p rustcam-vcam --example device_probe
//! ```
//!
//! Checks, in order:
//! 1. `CoCreateInstance(CLSID_RustCamVirtualCamera)` (DLL load + exports).
//! 2. The device-instance keys visible through the merged `HKCR` view.
//! 3. `ICreateDevEnum` monikers in the video input device category.
//! 4. The filter's pin/media-type/caps surface.

#[cfg(windows)]
mod imp {
    use windows::core::{Interface, GUID, PCWSTR, PWSTR};
    use windows::Win32::Foundation::S_OK;
    use windows::Win32::Media::DirectShow::{
        IAMStreamConfig, IBaseFilter, ICreateDevEnum, IMediaFilter,
    };
    use windows::Win32::Media::MediaFoundation::AM_MEDIA_TYPE;
    use windows::Win32::System::Com::StructuredStorage::IPropertyBag;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CreateBindCtx,
        IEnumMoniker, IMoniker, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::System::Registry::{
        RegCloseKey, RegEnumKeyW, RegOpenKeyExW, HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_USER,
        KEY_READ,
    };
    use windows::Win32::System::Variant::VARIANT;

    const CLSID_SYSTEM_DEVICE_ENUM: GUID = GUID::from_u128(0x62BE5D10_60EB_11D0_BD3B_00A0C911CE86);
    const CLSID_VIDEO_INPUT_DEVICE_CATEGORY: GUID =
        GUID::from_u128(0x860BB310_5D01_11D0_BD3B_00A0C911CE86);

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn pwstr_to_string(p: PWSTR) -> String {
        if p.is_null() {
            return String::new();
        }
        let mut out = String::new();
        let mut i = 0isize;
        loop {
            // SAFETY: NUL-terminated string owned by the caller of the API that
            // returned it (CoTaskMemAlloc'ed by DirectShow).
            let ch = unsafe { *p.0.offset(i) };
            if ch == 0 {
                break;
            }
            out.push(char::from_u32(ch as u32).unwrap_or('?'));
            i += 1;
        }
        out
    }

    fn enum_instance_keys(root: HKEY, root_name: &str) {
        let path = wide(&format!(
            "Software\\Classes\\CLSID\\{{{CLSID_VIDEO_INPUT_DEVICE_CATEGORY:?}}}\\Instance"
        ));
        let path = if root == HKEY_CLASSES_ROOT {
            wide(&format!(
                "CLSID\\{{{CLSID_VIDEO_INPUT_DEVICE_CATEGORY:?}}}\\Instance"
            ))
        } else {
            path
        };
        let mut key = HKEY::default();
        // SAFETY: valid out param and NUL-terminated path.
        let status =
            unsafe { RegOpenKeyExW(root, PCWSTR(path.as_ptr()), None, KEY_READ, &mut key) };
        if status.0 != 0 {
            println!(
                "{root_name}: open category Instance key failed ({})",
                status.0
            );
            return;
        }
        let mut index = 0u32;
        loop {
            let mut name = [0u16; 256];
            // SAFETY: key open, buffer valid.
            let status = unsafe { RegEnumKeyW(key, index, Some(&mut name)) };
            if status.0 != 0 {
                break;
            }
            let text = String::from_utf16_lossy(
                &name[..name.iter().position(|&c| c == 0).unwrap_or(name.len())],
            );
            let marker = if text
                .to_uppercase()
                .contains(&format!("{:?}", our()).to_uppercase())
            {
                "  <-- RustCam"
            } else {
                ""
            };
            println!("{root_name}: {text}{marker}");
            index += 1;
        }
        // SAFETY: we own the handle.
        unsafe {
            let _ = RegCloseKey(key);
        }
    }

    static OUR_CLSID: std::sync::OnceLock<GUID> = std::sync::OnceLock::new();
    fn our() -> &'static GUID {
        OUR_CLSID.get_or_init(|| rustcam_vcam::CLSID_RUSTCAM_VIRTUAL_CAMERA)
    }

    #[cfg(windows)]
    pub fn main_entry() {
        // SAFETY: standard COM init/shutdown around all COM calls below.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }

        let args: Vec<String> = std::env::args().collect();
        let skip = |flag: &str| args.iter().any(|a| a == flag);
        println!("live objects before: {}", rustcam_vcam::live_object_count());
        if !skip("--no-direct") {
            println!("== 1. CoCreateInstance(our CLSID) ==");
            // SAFETY: COM initialised above; CLSID is valid.
            let direct: Result<IBaseFilter, _> =
                unsafe { CoCreateInstance(our(), None, CLSCTX_INPROC_SERVER) };
            match &direct {
                Ok(filter) => {
                    println!("OK: filter created");
                    describe_filter(filter);
                }
                Err(error) => println!("FAIL: {error}"),
            }
        }
        println!(
            "live objects after direct: {}",
            rustcam_vcam::live_object_count()
        );
        if !skip("--no-registry") {
            println!();
            println!("== 2. device Instance keys ==");
            enum_instance_keys(HKEY_CURRENT_USER, "HKCU");
            enum_instance_keys(HKEY_CLASSES_ROOT, "HKCR");
        }
        if !skip("--no-enum") {
            println!();
            println!("== 3. ICreateDevEnum ==");
            match unsafe { CoCreateInstance(&CLSID_SYSTEM_DEVICE_ENUM, None, CLSCTX_INPROC_SERVER) }
                as Result<ICreateDevEnum, _>
            {
                Err(error) => println!("CoCreateInstance(CLSID_SystemDeviceEnum) failed: {error}"),
                Ok(enumerator) => {
                    let mut class_enum: Option<IEnumMoniker> = None;
                    // SAFETY: valid out param.
                    let hr = unsafe {
                        enumerator.CreateClassEnumerator(
                            &CLSID_VIDEO_INPUT_DEVICE_CATEGORY,
                            &mut class_enum,
                            0,
                        )
                    };
                    match (hr, class_enum) {
                        (Ok(()), Some(class_enum)) => {
                            for count in 0..32 {
                                let mut items: [Option<IMoniker>; 1] = [None];
                                // SAFETY: one-element out slice.
                                let hr = unsafe { class_enum.Next(&mut items, None) };
                                if hr != S_OK || items[0].is_none() {
                                    if count == 0 {
                                        println!("no monikers returned (hr={hr:?})");
                                    }
                                    break;
                                }
                                let moniker = items[0].take().unwrap();
                                // SAFETY: COM init; bind context is created and dropped.
                                let name = unsafe {
                                    CreateBindCtx(0)
                                        .and_then(|ctx| moniker.GetDisplayName(&ctx, None))
                                };
                                let name_str = name.map(pwstr_to_string).unwrap_or_default();
                                let ours = name_str
                                    .to_uppercase()
                                    .contains(&format!("{:?}", our()).to_uppercase());
                                println!(
                                    "moniker[{count}]: {name_str}{}",
                                    if ours { "  <-- RustCam" } else { "" }
                                );
                                // Mimic ffmpeg's listing path exactly: BindToStorage ->
                                // IPropertyBag::Read(L"FriendlyName").
                                {
                                    let bag: Result<IPropertyBag, _> = unsafe {
                                        CreateBindCtx(0).and_then(|ctx| {
                                            moniker.BindToStorage::<_, _, IPropertyBag>(&ctx, None)
                                        })
                                    };
                                    match bag {
                                        Ok(bag) => {
                                            let mut var = VARIANT::default();
                                            // SAFETY: valid out param.
                                            let read = unsafe {
                                                bag.Read(
                                                    PCWSTR(wide("FriendlyName").as_ptr()),
                                                    &mut var,
                                                    None,
                                                )
                                            };
                                            match read {
                                                Ok(()) => {
                                                    let vt =
                                                        unsafe { var.Anonymous.Anonymous.vt.0 };
                                                    println!(
                                                        "  property bag FriendlyName: OK vt={vt}"
                                                    );
                                                }
                                                Err(error) => println!(
                                                    "  property bag FriendlyName: FAIL {error}"
                                                ),
                                            }
                                        }
                                        Err(error) => {
                                            println!("  BindToStorage(IPropertyBag): FAIL {error}")
                                        }
                                    }
                                }
                                if ours && !skip("--no-bind") {
                                    // SAFETY: bind the moniker to our filter.
                                    let filter: Result<IBaseFilter, _> = unsafe {
                                        CreateBindCtx(0)
                                            .and_then(|ctx| moniker.BindToObject(&ctx, None))
                                    };
                                    match filter {
                                        Ok(filter) => {
                                            println!("  bind to IBaseFilter: OK");
                                            describe_filter(&filter);
                                        }
                                        Err(error) => {
                                            println!("  bind to IBaseFilter: FAIL {error}")
                                        }
                                    }
                                }
                            }
                        }
                        (Err(error), _) => println!("CreateClassEnumerator FAIL: {error}"),
                        (Ok(()), None) => println!("no devices (S_FALSE)"),
                    }
                }
            }
        }
        println!("live objects at end: {}", rustcam_vcam::live_object_count());
        println!("== teardown ==");
        // SAFETY: balanced with CoInitializeEx above.
        unsafe {
            CoUninitialize();
        }
        println!("== done ==");
    }

    fn describe_filter(filter: &IBaseFilter) {
        // SAFETY: calls on a live filter object.
        unsafe {
            let mut info = windows::Win32::Media::DirectShow::FILTER_INFO::default();
            if filter.QueryFilterInfo(&mut info).is_ok() {
                let name = String::from_utf16_lossy(
                    &info.achName[..info.achName.iter().position(|&c| c == 0).unwrap_or(128)],
                );
                println!("  filter name: {name:?}");
            }
            if let Ok(state) = filter
                .cast::<IMediaFilter>()
                .and_then(|media_filter| media_filter.GetState(0))
            {
                println!("  state: {:?}", state.0);
            }
            let pins = match filter.EnumPins() {
                Ok(pins) => pins,
                Err(error) => {
                    println!("  EnumPins failed: {error}");
                    return;
                }
            };
            let mut count = 0;
            loop {
                let mut items: [Option<windows::Win32::Media::DirectShow::IPin>; 1] = [None];
                let hr = pins.Next(&mut items, None);
                if hr != S_OK || items[0].is_none() {
                    if count == 0 {
                        println!("  EnumPins: no pins");
                    }
                    break;
                }
                let pin = items[0].take().unwrap();
                count += 1;
                let mut pin_info = windows::Win32::Media::DirectShow::PIN_INFO::default();
                if pin.QueryPinInfo(&mut pin_info).is_ok() {
                    let name = String::from_utf16_lossy(
                        &pin_info.achName
                            [..pin_info.achName.iter().position(|&c| c == 0).unwrap_or(128)],
                    );
                    println!("  pin[{count}]: {name:?} dir={:?}", pin_info.dir.0);
                }
                if let Ok(types) = pin.EnumMediaTypes() {
                    let mut n = 0;
                    loop {
                        let mut buf: [*mut AM_MEDIA_TYPE; 1] = [std::ptr::null_mut()];
                        let hr = types.Next(&mut buf, None);
                        if hr != S_OK || buf[0].is_null() {
                            break;
                        }
                        n += 1;
                        CoTaskMemFree(Some(buf[0] as *const _));
                    }
                    println!("    media types: {n}");
                }
                if let Ok(config) = pin.cast::<IAMStreamConfig>() {
                    let mut caps_count = 0i32;
                    let mut caps_size = 0i32;
                    if config
                        .GetNumberOfCapabilities(&mut caps_count, &mut caps_size)
                        .is_ok()
                    {
                        println!("    stream caps: {caps_count} x {caps_size} bytes");
                    }
                }
            }
        }
    }
}

fn main() {
    #[cfg(windows)]
    imp::main_entry();
    #[cfg(not(windows))]
    eprintln!("device_probe is Windows-only (DirectShow)");
}
