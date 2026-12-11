//! Command-line startup options.
//!
//! GUI apps normally have no CLI, but a couple of flags make RustCam scriptable
//! (and make automated end-to-end tests possible):
//!
//! ```text
//! rustcam --host 192.168.1.55 --autoconnect
//! rustcam --host 127.0.0.1 --port 4747 --width 1280 --height 720 --autoconnect --exit-after 30
//! rustcam --no-vcam --autoconnect
//! ```
//!
//! Anything the user typed on the command line wins over the saved settings.

#[derive(Debug, Default, Clone)]
pub struct Startup {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Start streaming immediately instead of waiting for the Connect button.
    pub autoconnect: bool,
    /// Connect over USB (iOS usbmux tunnel, or Android via adb).
    pub usb: bool,
    /// Do not publish into the virtual-camera shared memory.
    pub no_vcam: bool,
    /// Close the window after this many seconds (used by tests).
    pub exit_after: Option<u64>,
    /// Register the virtual camera next to this exe, then exit (installer/scripting).
    pub register_vcam: bool,
    /// Remove the virtual camera registration, then exit.
    pub unregister_vcam: bool,
}

impl Startup {
    pub fn parse() -> Self {
        let mut s = Startup::default();
        let args: Vec<String> = std::env::args().skip(1).collect();
        let mut i = 0;
        while i < args.len() {
            let arg = args[i].as_str();
            let next = |i: &mut usize| -> Option<String> {
                *i += 1;
                args.get(*i).cloned()
            };
            match arg {
                "--host" | "-H" => s.host = next(&mut i),
                "--port" | "-p" => s.port = next(&mut i).and_then(|v| v.parse().ok()),
                "--width" | "-w" => s.width = next(&mut i).and_then(|v| v.parse().ok()),
                "--height" | "-h" => s.height = next(&mut i).and_then(|v| v.parse().ok()),
                "--autoconnect" => s.autoconnect = true,
                "--usb" => {
                    s.usb = true;
                    s.autoconnect = true;
                }
                "--no-vcam" => s.no_vcam = true,
                "--exit-after" => s.exit_after = next(&mut i).and_then(|v| v.parse().ok()),
                "--register-vcam" => s.register_vcam = true,
                "--unregister-vcam" => s.unregister_vcam = true,
                _ => {}
            }
            i += 1;
        }
        s
    }
}
