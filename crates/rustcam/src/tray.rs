//! System-tray icon and menu (Windows).
//!
//! Gives RustCam the usual background-app behaviour: the close button can hide
//! the window to the notification area (optional, persisted), and the tray menu
//! can restore or quit. The icon is drawn procedurally (a camera glyph), so the
//! shipped binary needs no image assets.

#[cfg(windows)]
mod imp {
    use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem};
    use tray_icon::{
        Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    };

    pub const MENU_SHOW: &str = "show";
    pub const MENU_CLOSE_TO_TRAY: &str = "close-to-tray";
    pub const MENU_QUIT: &str = "quit";

    const ICON_SIZE: i32 = 32;

    /// What the UI thread should do after draining tray events. (Never
    /// constructed on Unix; kept for API parity with the Windows tray.)
    #[allow(dead_code)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum TrayAction {
        Show,
        SetCloseToTray(bool),
        Quit,
    }

    /// Owns the tray icon and the menu items that need live updates.
    pub struct AppTray {
        // Dropping the TrayIcon removes it from the notification area.
        _icon: TrayIcon,
        close_item: CheckMenuItem,
    }

    impl AppTray {
        pub fn new(close_to_tray: bool) -> Result<Self, String> {
            let menu = Menu::new();
            let show = MenuItem::with_id(MENU_SHOW, "Show RustCam", true, None);
            let close_item = CheckMenuItem::with_id(
                MENU_CLOSE_TO_TRAY,
                "Close button minimizes to tray",
                true,
                close_to_tray,
                None,
            );
            let quit = MenuItem::with_id(MENU_QUIT, "Quit", true, None);
            menu.append_items(&[&show, &close_item, &quit])
                .map_err(|e| format!("tray menu: {e}"))?;

            let icon = Icon::from_rgba(camera_icon_rgba(), ICON_SIZE as u32, ICON_SIZE as u32)
                .map_err(|e| format!("tray icon: {e}"))?;

            let tray = TrayIconBuilder::new()
                .with_tooltip("RustCam")
                .with_icon(icon)
                .with_menu(Box::new(menu))
                // Left click should restore the window, not open the menu (Windows
                // opens it on right click by default).
                .with_menu_on_left_click(false)
                .build()
                .map_err(|e| format!("tray icon: {e}"))?;

            Ok(Self {
                _icon: tray,
                close_item,
            })
        }

        /// Keep the menu checkbox in sync when the setting changes in the UI.
        pub fn set_close_to_tray(&self, enabled: bool) {
            self.close_item.set_checked(enabled);
        }

        /// Update the hover tooltip (e.g. "RustCam - streaming 1280x720").
        pub fn set_tooltip(&self, text: &str) {
            let _ = self._icon.set_tooltip(Some(text));
        }

        /// Drain pending tray icon and menu events without blocking.
        pub fn poll(&self) -> Vec<TrayAction> {
            let mut actions = Vec::new();

            while let Ok(event) = TrayIconEvent::receiver().try_recv() {
                if let TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } = event
                {
                    actions.push(TrayAction::Show);
                }
            }

            while let Ok(event) = MenuEvent::receiver().try_recv() {
                if event.id == MENU_SHOW {
                    actions.push(TrayAction::Show);
                } else if event.id == MENU_QUIT {
                    actions.push(TrayAction::Quit);
                } else if event.id == MENU_CLOSE_TO_TRAY {
                    // muda toggles the check state before emitting the event.
                    actions.push(TrayAction::SetCloseToTray(self.close_item.is_checked()));
                }
            }

            actions
        }
    }

    /// Draw a small camera icon: rounded blue tile, white lens ring, red rec dot.
    fn camera_icon_rgba() -> Vec<u8> {
        let n = ICON_SIZE;
        let mut px = vec![0u8; (n * n * 4) as usize];

        let half = 15.5f32;
        let tile = 12.0f32;
        let corner = 3.5f32;
        let (lens_x, lens_y, lens_r) = (16.0f32, 18.0f32, 7.2f32);
        let (dot_x, dot_y, dot_r) = (23.5f32, 8.5f32, 3.4f32);

        for y in 0..n {
            for x in 0..n {
                let fx = x as f32;
                let fy = y as f32;

                // Rounded-square mask (rounded-rect distance test).
                let dx = (fx - half).abs();
                let dy = (fy - half).abs();
                let in_tile = if dx <= tile - corner || dy <= tile - corner {
                    dx <= tile && dy <= tile
                } else {
                    let ex = dx - (tile - corner);
                    let ey = dy - (tile - corner);
                    ex * ex + ey * ey <= corner * corner
                };

                let mut colour = [0u8, 0, 0, 0];
                if in_tile {
                    let t = fy / n as f32;
                    colour = [
                        (28.0 + 46.0 * t) as u8,
                        (118.0 + 44.0 * t) as u8,
                        (232.0 - 12.0 * t) as u8,
                        255,
                    ];

                    let lens_d = ((fx - lens_x).powi(2) + (fy - lens_y).powi(2)).sqrt();
                    if lens_d <= lens_r && lens_d >= lens_r - 2.1 {
                        colour = [250, 250, 252, 255];
                    } else if lens_d < lens_r - 2.1 {
                        colour = [16, 20, 26, 255];
                    }

                    let dot_d = ((fx - dot_x).powi(2) + (fy - dot_y).powi(2)).sqrt();
                    if dot_d <= dot_r {
                        colour = [236, 72, 62, 255];
                    }
                }

                let i = ((y * n + x) * 4) as usize;
                px[i..i + 4].copy_from_slice(&colour);
            }
        }
        px
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn icon_is_well_formed() {
            let rgba = camera_icon_rgba();
            assert_eq!(rgba.len(), (ICON_SIZE * ICON_SIZE * 4) as usize);
            // The tile covers the centre pixel and the corner is transparent.
            let centre = ((16 * ICON_SIZE + 16) * 4) as usize;
            assert_eq!(rgba[centre + 3], 255);
            assert_eq!(rgba[3], 0);
            // Some pixels are opaque, some transparent.
            assert!(rgba.chunks_exact(4).any(|p| p[3] == 255));
            assert!(rgba.chunks_exact(4).any(|p| p[3] == 0));
        }
    }
}

#[cfg(windows)]
pub use imp::{AppTray, TrayAction};

/// Stub on Unix: there is no tray integration (the `tray-icon` crate needs a
/// platform status-notifier host). `AppTray::new` always fails, and the app
/// already treats "no tray" as close-quits / minimise instead of hiding.
#[cfg(unix)]
mod imp {
    /// What the UI thread should do after draining tray events. (Never
    /// constructed on Unix; kept for API parity with the Windows tray.)
    #[allow(dead_code)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum TrayAction {
        Show,
        SetCloseToTray(bool),
        Quit,
    }

    /// Placeholder with the same API as the Windows tray (never constructed).
    pub struct AppTray;

    impl AppTray {
        pub fn new(_close_to_tray: bool) -> Result<Self, String> {
            Err("system tray is not available on this platform".into())
        }
        pub fn set_close_to_tray(&self, _enabled: bool) {}
        pub fn set_tooltip(&self, _text: &str) {}
        pub fn poll(&self) -> Vec<TrayAction> {
            Vec::new()
        }
    }
}
#[cfg(unix)]
pub use imp::{AppTray, TrayAction};
