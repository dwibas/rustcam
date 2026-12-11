//! Tiny key=value settings file under the per-user config dir (`RustCam/settings.ini`).
//!
//! Deliberately not JSON: no dependency, trivial to diff, impossible to corrupt
//! the app with a malformed value (every field falls back to its default).

use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub host: String,
    pub port: u16,
    pub width: u32,
    pub height: u32,
    /// Publish frames to the DirectShow virtual camera while streaming.
    pub vcam: bool,
    /// Closing the window hides it to the tray instead of quitting.
    pub close_to_tray: bool,
    pub flip_h: bool,
    pub flip_v: bool,
    pub wb_index: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            host: "192.168.1.100".into(),
            port: dcam_proto::DEFAULT_PORT,
            width: 1280,
            height: 720,
            vcam: true,
            close_to_tray: true,
            flip_h: false,
            flip_v: false,
            wb_index: 0,
        }
    }
}

pub fn settings_path() -> PathBuf {
    crate::logging::config_dir().join("settings.ini")
}

impl Settings {
    pub fn load() -> Self {
        let mut s = Self::default();
        let Ok(text) = std::fs::read_to_string(settings_path()) else {
            return s;
        };
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim();
            let value = value.trim();
            match key {
                "host" => {
                    if !value.is_empty() {
                        s.host = value.to_string();
                    }
                }
                "port" => {
                    if let Ok(v) = value.parse::<u16>() {
                        if v > 0 {
                            s.port = v;
                        }
                    }
                }
                "width" => {
                    if let Ok(v) = value.parse::<u32>() {
                        if v >= 160 {
                            s.width = v;
                        }
                    }
                }
                "height" => {
                    if let Ok(v) = value.parse::<u32>() {
                        if v >= 120 {
                            s.height = v;
                        }
                    }
                }
                "vcam" => s.vcam = parse_bool(value),
                "close_to_tray" => s.close_to_tray = parse_bool(value),
                "flip_h" => s.flip_h = parse_bool(value),
                "flip_v" => s.flip_v = parse_bool(value),
                "wb_index" => {
                    if let Ok(v) = value.parse::<usize>() {
                        s.wb_index = v.min(dcam_proto::WHITE_BALANCE_VALUES.len() - 1);
                    }
                }
                _ => {}
            }
        }
        s
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = settings_path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = format!(
            "# RustCam settings\nhost={}\nport={}\nwidth={}\nheight={}\nvcam={}\nclose_to_tray={}\nflip_h={}\nflip_v={}\nwb_index={}\n",
            self.host,
            self.port,
            self.width,
            self.height,
            self.vcam,
            self.close_to_tray,
            self.flip_h,
            self.flip_v,
            self.wb_index,
        );
        std::fs::write(path, text)
    }
}

fn parse_bool(v: &str) -> bool {
    matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_sane() {
        let s = Settings::default();
        assert_eq!(s.port, 4747);
        assert_eq!((s.width, s.height), (1280, 720));
        assert!(s.vcam);
    }

    #[test]
    fn parses_values() {
        assert!(parse_bool("TRUE"));
        assert!(parse_bool("1"));
        assert!(!parse_bool("no"));
    }
}
