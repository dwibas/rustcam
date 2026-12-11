//! Deterministic synthetic test patterns for the fake phone.
//!
//! Two patterns are available:
//!
//! * [`Pattern::Bars`] — seven colour bars, a moving sweep block, a row scanner
//!   and a frame counter. Motion is obvious in a preview window, which makes it
//!   a good end-to-end "is the video alive?" signal.
//! * [`Pattern::Counter`] — a diagonal gradient that shifts every frame, a large
//!   centred frame counter and a moving crosshair. Useful to check that every
//!   frame really changes (frame age, motion, dropped-frame detection).
//!
//! Rendering is pure CPU and deterministic: `render(frame, zoom)` always returns
//! identical pixels, so tests can compare frames exactly.

use image::RgbImage;

/// Animation loop length in frames (the pattern repeats every `period`).
pub const DEFAULT_ANIM_PERIOD: u32 = 60;

/// Available test patterns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Pattern {
    Bars,
    Counter,
}

/// Names accepted by `--pattern`.
pub const PATTERN_NAMES: [&str; 2] = ["bars", "counter"];

impl Pattern {
    /// Parse a `--pattern` value (case-insensitive).
    pub fn parse_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "bars" => Some(Self::Bars),
            "counter" => Some(Self::Counter),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Bars => "bars",
            Self::Counter => "counter",
        }
    }
}

/// Renders one frame of a test pattern.
#[derive(Debug, Clone)]
pub struct Renderer {
    width: u32,
    height: u32,
    pattern: Pattern,
    period: u32,
}

impl Renderer {
    /// Create a renderer. Dimensions are clamped to at least 16x16 and the
    /// animation period to at least one frame.
    pub fn new(width: u32, height: u32, pattern: Pattern, anim_period: u32) -> Self {
        Self {
            width: width.max(16),
            height: height.max(16),
            pattern,
            period: anim_period.max(1),
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn pattern(&self) -> Pattern {
        self.pattern
    }

    pub fn period(&self) -> u32 {
        self.period
    }

    /// Render frame `frame` at integer `zoom` (1 = full field of view).
    pub fn render(&self, frame: u32, zoom: u32) -> RgbImage {
        let (w, h) = (self.width, self.height);
        let zoom = zoom.clamp(1, 8);
        let stride = w as usize * 3;
        let mut data = vec![0u8; stride * h as usize];

        for y in 0..h {
            let row = y as usize * stride;
            for x in 0..w {
                let (sx, sy) = zoom_source(x, y, w, h, zoom);
                let px = match self.pattern {
                    Pattern::Bars => bars_pixel(sx, sy, w, h, frame, self.period),
                    Pattern::Counter => counter_pixel(sx, sy, w, h, frame, self.period),
                };
                let i = row + x as usize * 3;
                data[i..i + 3].copy_from_slice(&px);
            }
        }

        overlay(&mut data, w, h, frame, zoom, self.period);
        RgbImage::from_raw(w, h, data).expect("render buffer is width * height * 3")
    }
}

// -- patterns ---------------------------------------------------------------

/// SMPTE-ish bar colours.
const BARS: [[u8; 3]; 7] = [
    [235, 235, 235], // white
    [235, 235, 16],  // yellow
    [16, 235, 235],  // cyan
    [16, 235, 16],   // green
    [235, 16, 235],  // magenta
    [235, 16, 16],   // red
    [16, 16, 235],   // blue
];

fn bars_pixel(x: u32, y: u32, w: u32, h: u32, frame: u32, period: u32) -> [u8; 3] {
    let period = period.max(1) as u64;
    let phase = (frame % period as u32) as u64;
    let top = (h as u64 * 62 / 100) as u32;
    let mid = (h as u64 * 75 / 100) as u32;

    if y < top {
        // Seven colour bars across the top.
        let band = (x as u64 * 7 / w.max(1) as u64).min(6) as usize;
        return BARS[band];
    }
    if y < mid {
        // Dimmed reversed bars in the middle strip.
        let band = 6 - (x as u64 * 7 / w.max(1) as u64).min(6) as usize;
        let mut c = BARS[band];
        for v in c.iter_mut() {
            *v = (*v as u32 / 3) as u8;
        }
        return c;
    }

    // Bottom band: a bright block sweeping left -> right (once per animation
    // loop) plus a red row scanner moving top -> bottom.
    let sweep_w = (w / 8).max(8) as u64;
    let span = w as u64 + sweep_w;
    let sweep_x = phase * span / period;
    if x as u64 + sweep_w > sweep_x && (x as u64) < sweep_x {
        return [255, 255, 0];
    }
    let band_h = (h - mid).max(1) as u64;
    let scanner_y = mid + (phase * band_h / period) as u32;
    if y == scanner_y {
        return [255, 64, 64];
    }
    // Faint checkerboard texture so the bottom band shows frame-to-frame motion
    // even when the sweep is off-screen (e.g. a single decoded still).
    if ((x as u64 + y as u64 + phase * 3) / 8) % 2 == 0 {
        [24, 24, 28]
    } else {
        [12, 12, 14]
    }
}

fn counter_pixel(x: u32, y: u32, w: u32, h: u32, frame: u32, period: u32) -> [u8; 3] {
    let period = period.max(1) as u64;
    let phase = (frame % period as u32) as u64;

    let gx = (x as u64 * 255 / w.max(1) as u64) as u32;
    let gy = (y as u64 * 255 / h.max(1) as u64) as u32;
    let shift = (phase * 255 / period) as u32;
    let g = ((gx + gy + shift) % 256) as u8;

    // Moving white crosshair: both arms move every frame.
    let cx = ((phase * w as u64 / period) % w.max(1) as u64) as u32;
    let cy = ((phase * h as u64 / period) % h.max(1) as u64) as u32;
    if x.abs_diff(cx) <= 2 || y.abs_diff(cy) <= 2 {
        return [255, 255, 255];
    }

    [g / 5, g / 2, g]
}

/// Nearest-neighbour centre zoom used by the `zoom-in`/`zoom-out` controls.
fn zoom_source(x: u32, y: u32, w: u32, h: u32, zoom: u32) -> (u32, u32) {
    if zoom <= 1 {
        return (x, y);
    }
    let cx = w as i64 / 2;
    let cy = h as i64 / 2;
    let sx = (cx + (x as i64 - cx) / zoom as i64).clamp(0, w as i64 - 1) as u32;
    let sy = (cy + (y as i64 - cy) / zoom as i64).clamp(0, h as i64 - 1) as u32;
    (sx, sy)
}

// -- overlay ----------------------------------------------------------------

/// Draws the frame counter, the zoom factor and an animation progress bar on
/// top of the (already rendered) pattern. The overlay is not zoomed.
fn overlay(data: &mut [u8], w: u32, h: u32, frame: u32, zoom: u32, period: u32) {
    let scale = (h / 120).clamp(2, 8);
    let pad = scale as i32 * 2;
    let text_h = 7 * scale as i32;

    // Frame counter, top-left.
    let label = frame.to_string();
    let label_w = text_width(&label, scale);
    fill_rect(
        data,
        w,
        h,
        6,
        6,
        (label_w + pad * 2) as u32,
        (text_h + pad * 2) as u32,
        [0, 0, 0],
    );
    draw_text(data, w, h, 6 + pad, 6 + pad, &label, scale, [255, 255, 255]);

    // Zoom factor, top-right.
    let zoom_label = format!("{zoom}x");
    let zoom_w = text_width(&zoom_label, scale);
    let zx = (w as i32 - zoom_w - 6 - pad * 2).max(0);
    fill_rect(
        data,
        w,
        h,
        zx,
        6,
        (zoom_w + pad * 2) as u32,
        (text_h + pad * 2) as u32,
        [0, 0, 0],
    );
    draw_text(
        data,
        w,
        h,
        zx + pad,
        6 + pad,
        &zoom_label,
        scale,
        [255, 220, 0],
    );

    // Animation progress bar along the bottom.
    let bar_h = (h / 48).clamp(4, 12);
    let bar_y = h as i32 - bar_h as i32 - 6;
    let bar_w = w.saturating_sub(12);
    fill_rect(data, w, h, 6, bar_y, bar_w, bar_h, [0, 0, 0]);
    let filled = (bar_w as u64 * (frame % period.max(1)) as u64 / period.max(1) as u64) as u32;
    fill_rect(data, w, h, 6, bar_y, filled, bar_h, [0, 200, 80]);
}

/// Width in pixels of `text` drawn at `scale` (advance 6px per glyph).
fn text_width(text: &str, scale: u32) -> i32 {
    let glyphs = text.len().max(1) as i32;
    ((glyphs * 6 - 1).max(1)) * scale as i32
}

fn draw_text(
    data: &mut [u8],
    w: u32,
    h: u32,
    x: i32,
    y: i32,
    text: &str,
    scale: u32,
    color: [u8; 3],
) {
    let mut cx = x;
    for ch in text.bytes() {
        if let Some(glyph) = glyph(ch) {
            for (row, bits) in glyph.iter().enumerate() {
                for col in 0..5u32 {
                    if bits & (1 << (4 - col)) != 0 {
                        fill_rect(
                            data,
                            w,
                            h,
                            cx + (col * scale) as i32,
                            y + row as i32 * scale as i32,
                            scale,
                            scale,
                            color,
                        );
                    }
                }
            }
            cx += 6 * scale as i32;
        } else {
            cx += 4 * scale as i32;
        }
    }
}

fn fill_rect(data: &mut [u8], w: u32, h: u32, x: i32, y: i32, rw: u32, rh: u32, color: [u8; 3]) {
    if rw == 0 || rh == 0 {
        return;
    }
    let x0 = x.max(0) as u32;
    let y0 = y.max(0) as u32;
    let x1 = (x as i64 + rw as i64).clamp(0, w as i64) as u32;
    let y1 = (y as i64 + rh as i64).clamp(0, h as i64) as u32;
    for yy in y0..y1 {
        let row = yy as usize * w as usize * 3;
        for xx in x0..x1 {
            let i = row + xx as usize * 3;
            data[i..i + 3].copy_from_slice(&color);
        }
    }
}

/// 5x7 bitmap glyphs for the digits and a lowercase `x` (for "2x" zoom labels).
/// Each byte is one row, bit 4 = leftmost column.
const GLYPHS: [[u8; 7]; 11] = [
    [
        0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
    ], // 0
    [
        0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
    ], // 1
    [
        0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111,
    ], // 2
    [
        0b01110, 0b10001, 0b00001, 0b00110, 0b00001, 0b10001, 0b01110,
    ], // 3
    [
        0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
    ], // 4
    [
        0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
    ], // 5
    [
        0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
    ], // 6
    [
        0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
    ], // 7
    [
        0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
    ], // 8
    [
        0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100,
    ], // 9
    [
        0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b00000, 0b00000,
    ], // x
];

fn glyph(ch: u8) -> Option<&'static [u8; 7]> {
    match ch {
        b'0'..=b'9' => Some(&GLYPHS[(ch - b'0') as usize]),
        b'x' => Some(&GLYPHS[10]),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_requested_dimensions() {
        for (w, h) in [(160, 120), (320, 240), (640, 360)] {
            let r = Renderer::new(w, h, Pattern::Bars, DEFAULT_ANIM_PERIOD);
            assert_eq!(r.render(0, 1).dimensions(), (w, h));
        }
    }

    #[test]
    fn rendering_is_deterministic() {
        let r = Renderer::new(160, 120, Pattern::Counter, DEFAULT_ANIM_PERIOD);
        assert_eq!(r.render(7, 1).into_raw(), r.render(7, 1).into_raw());
    }

    #[test]
    fn frames_animate() {
        let bars = Renderer::new(160, 120, Pattern::Bars, DEFAULT_ANIM_PERIOD);
        let counter = Renderer::new(160, 120, Pattern::Counter, DEFAULT_ANIM_PERIOD);
        for r in [&bars, &counter] {
            assert_ne!(r.render(0, 1).into_raw(), r.render(1, 1).into_raw());
        }
    }

    #[test]
    fn zoom_changes_pixels_but_keeps_size() {
        let r = Renderer::new(160, 120, Pattern::Bars, DEFAULT_ANIM_PERIOD);
        let z1 = r.render(0, 1);
        let z2 = r.render(0, 2);
        assert_eq!(z1.dimensions(), (160, 120));
        assert_eq!(z2.dimensions(), (160, 120));
        assert_ne!(z1.into_raw(), z2.into_raw());
    }

    #[test]
    fn pattern_names_parse() {
        assert_eq!(Pattern::parse_name("bars"), Some(Pattern::Bars));
        assert_eq!(Pattern::parse_name(" COUNTER "), Some(Pattern::Counter));
        assert_eq!(Pattern::parse_name("noise"), None);
        assert_eq!(Pattern::Bars.name(), "bars");
        assert_eq!(Pattern::Counter.name(), "counter");
    }
}
