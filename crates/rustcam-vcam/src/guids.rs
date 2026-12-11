//! GUIDs, CLSIDs and small constants that the `windows` crate does not expose
//! (DirectShow's media-type GUIDs live in `uuids.h`, not in the bindings).
//!
//! All values were taken from the Windows 10/11 SDK (`shared/uuids.h`).

use windows::core::GUID;

/// Our filter's CLSID, frozen by `ARCHITECTURE.md` section 4.
pub const CLSID_RUSTCAM_VIRTUAL_CAMERA: GUID =
    GUID::from_u128(0x7C4F1A20_3C2B_4C61_9ABC_91F0A2D5E001);

/// `CLSID_VideoInputDeviceCategory` — the "video capture source" category.
pub const CLSID_VIDEO_INPUT_DEVICE_CATEGORY: GUID =
    GUID::from_u128(0x860BB310_5D01_11D0_BD3B_00A0C911CE86);

/// `CLSID_MemoryAllocator` (from uuids.h: 1e651cc0-b199-11d0-8212-00c04fc32c45).
pub const CLSID_MEMORY_ALLOCATOR: GUID = GUID::from_u128(0x1e651cc0_b199_11d0_8212_00c04fc32c45);

/// `MEDIATYPE_Video` ('vids').
pub const MEDIATYPE_VIDEO: GUID = GUID::from_u128(0x73646976_0000_0010_8000_00AA00389B71);

/// `MEDIASUBTYPE_RGB32` (B,G,R,X in memory, equals MSAVI FourCC 0).
pub const MEDIASUBTYPE_RGB32: GUID = GUID::from_u128(0xe436eb7e_524f_11ce_9f53_0020af0ba770);

/// `FORMAT_VideoInfo` — the `VIDEOINFOHEADER` format block.
pub const FORMAT_VIDEOINFO: GUID = GUID::from_u128(0x05589f80_c356_11ce_bf01_00aa0055595a);

/// `PIN_CATEGORY_CAPTURE` — pin category ffmpeg/GraphEdit use to find the
/// capture pin through `IKsPropertySet`.
pub const PIN_CATEGORY_CAPTURE: GUID = GUID::from_u128(0xfb6c4281_0353_11d1_905f_0000c0cc16ba);

/// `AMPROPSETID_Pin` — property set queried by ffmpeg's dshow input.
pub const AMPROPSETID_PIN: GUID = GUID::from_u128(0x9b00f101_1567_11d1_b3f1_00aa003761c5);

/// `AMPROPERTY_PIN_CATEGORY` property id inside [`AMPROPSETID_PIN`].
pub const AMPROPERTY_PIN_CATEGORY: u32 = 0;

/// Friendly name shown in every DirectShow application.
pub const FRIENDLY_NAME: &str = "RustCam Virtual Camera";

/// Output pin name (also used by `IPin::FindPin`).
pub const PIN_NAME: &str = "Video";

/// Nominal frame rate of the virtual camera.
pub const FPS: u32 = 30;

/// `AvgTimePerFrame` for [`FPS`], in 100 ns units.
pub const AVG_TIME_PER_FRAME: i64 = 10_000_000 / FPS as i64;

/// Supported output sizes (width, height), advertised through `IAMStreamConfig`
/// and `IEnumMediaTypes`.
pub const SUPPORTED_SIZES: [(u32, u32); 4] = [(640, 480), (960, 540), (1280, 720), (1920, 1080)];

/// Default size when no shared-memory producer exists.
pub const DEFAULT_WIDTH: u32 = 1280;
pub const DEFAULT_HEIGHT: u32 = 720;

/// Bytes per BGRA/RGB32 pixel.
pub const BYTES_PER_PIXEL: u32 = 4;

/// `BI_RGB` compression tag (`0`).
pub const BI_RGB: u32 = 0;

/// Number of samples the filter asks the downstream allocator for.
pub const ALLOCATOR_BUFFERS: i32 = 3;
