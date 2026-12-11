//! Frame source for the streaming thread.
//!
//! Primary source: the shared-memory channel from the `rustcam` app (when the
//! `shm` feature is enabled and a producer is running). When no producer exists
//! the filter falls back to a synthetic test pattern so capture works
//! regardless; it keeps retrying the channel and switches over as soon as the
//! app starts publishing (see [`crate::shm_source`]).
//!
//! The test pattern is an animated colour-bar chart: static SMPTE-ish bars, a
//! sweeping highlight, a travelling square and a binary frame counter along the
//! bottom, so motion, orientation and timing are verifiable in a captured AVI.

use std::time::{Duration, Instant};

use crate::guids::BYTES_PER_PIXEL;
use crate::media_type::VideoFormat;

/// How often to retry attaching to the shared-memory channel when no producer
/// was running at filter start.
const SHM_ATTACH_RETRY: Duration = Duration::from_secs(2);

/// Returns the format the pin should advertise as default: the shared-memory
/// producer's size when one is running, else 1280x720.
pub fn detect_default_format() -> VideoFormat {
    #[cfg(feature = "shm")]
    {
        if let Some(format) = crate::shm_source::detect_format() {
            return format;
        }
    }
    VideoFormat::default()
}

/// The frame producer used by the streaming thread.
pub struct FrameSource {
    target: VideoFormat,
    pattern: TestPattern,
    #[cfg(feature = "shm")]
    shm: Option<crate::shm_source::ShmSource>,
    #[cfg(feature = "shm")]
    next_attach_attempt: Instant,
}

impl FrameSource {
    /// Builds a source for the given output format. Attaches to the
    /// shared-memory producer when that feature is enabled and a producer is
    /// running.
    pub fn new(target: VideoFormat) -> Self {
        #[cfg(feature = "shm")]
        {
            let shm = crate::shm_source::ShmSource::new(target);
            Self {
                target,
                pattern: TestPattern::new(target),
                shm,
                next_attach_attempt: Instant::now() + SHM_ATTACH_RETRY,
            }
        }
        #[cfg(not(feature = "shm"))]
        {
            Self {
                target,
                pattern: TestPattern::new(target),
            }
        }
    }

    /// Fills `canvas` (top-down BGRA, `target.frame_bytes()` long) with the
    /// newest frame. Returns `true` when the content changed.
    pub fn update(&mut self, canvas: &mut [u8], seq: u64) -> bool {
        #[cfg(feature = "shm")]
        {
            if self.shm.is_none() && Instant::now() >= self.next_attach_attempt {
                self.next_attach_attempt = Instant::now() + SHM_ATTACH_RETRY;
                self.shm = crate::shm_source::ShmSource::new(self.target);
            }
            if let Some(shm) = self.shm.as_mut() {
                return shm.update(canvas, seq);
            }
        }
        let _ = &self.target;
        self.pattern.render(seq);
        self.pattern.copy_into(canvas);
        true
    }
}

/// Animated colour-bar test pattern, rendered top-down.
pub struct TestPattern {
    width: usize,
    height: usize,
    /// One row of colour bars, reused for every scanline.
    row: Vec<u8>,
    canvas: Vec<u8>,
}

/// B,G,R,X colours for the 8 bars: white, yellow, cyan, green, magenta, red,
/// blue, black.
const BAR_COLORS: [[u8; 4]; 8] = [
    [255, 255, 255, 255],
    [0, 255, 255, 255],
    [255, 255, 0, 255],
    [0, 255, 0, 255],
    [255, 0, 255, 255],
    [0, 0, 255, 255],
    [255, 0, 0, 255],
    [16, 16, 16, 255],
];

impl TestPattern {
    pub fn new(fmt: VideoFormat) -> Self {
        let width = fmt.width as usize;
        let height = fmt.height as usize;
        let mut pattern = Self {
            width,
            height,
            row: vec![0u8; width * BYTES_PER_PIXEL as usize],
            canvas: vec![0u8; fmt.frame_bytes()],
        };
        pattern.build_row();
        pattern
    }

    fn build_row(&mut self) {
        let bar_width = self.width.div_ceil(BAR_COLORS.len()).max(1);
        for (x, px) in self.row.chunks_exact_mut(4).enumerate() {
            let bar = (x / bar_width).min(BAR_COLORS.len() - 1);
            px.copy_from_slice(&BAR_COLORS[bar]);
        }
    }

    fn fill_rect(&mut self, x0: usize, y0: usize, w: usize, h: usize, color: [u8; 4]) {
        let x1 = (x0 + w).min(self.width);
        let y1 = (y0 + h).min(self.height);
        let canvas_len = self.canvas.len();
        for y in y0..y1 {
            let start = y * self.width + x0;
            let end = y * self.width + x1;
            if start * 4 >= canvas_len {
                break;
            }
            let end_bytes = (end * 4).min(canvas_len);
            if end_bytes <= start * 4 {
                continue;
            }
            for px in self.canvas[start * 4..end_bytes].chunks_exact_mut(4) {
                px.copy_from_slice(&color);
            }
        }
    }

    /// Renders frame number `seq` into the internal canvas.
    pub fn render(&mut self, seq: u64) {
        let stride = self.width * 4;
        if stride == 0 {
            return;
        }
        for y in 0..self.height {
            self.canvas[y * stride..(y + 1) * stride].copy_from_slice(&self.row);
        }

        // Vertical scanline sweeping left-to-right.
        let x = ((seq as usize) * 8) % self.width.max(1);
        self.fill_rect(x, 0, 3.min(self.width), self.height, [255, 255, 255, 255]);

        // Horizontal scanline sweeping top-to-bottom.
        let y = ((seq as usize) * 5) % self.height.max(1);
        self.fill_rect(0, y, self.width, 3.min(self.height), [255, 255, 255, 255]);

        // Travelling square (bouncing diagonally).
        let sq = 80.min(self.width / 4).max(8);
        let travel_x = self.width.saturating_sub(sq).max(1);
        let travel_y = self.height.saturating_sub(sq * 2).max(1);
        let sx = ((seq as usize) * 11) % (travel_x * 2);
        let sx = if sx > travel_x { travel_x * 2 - sx } else { sx };
        let sy = (self.height / 3 + ((seq as usize) * 7) % (travel_y * 2))
            .min(self.height.saturating_sub(sq));
        self.fill_rect(sx, sy, sq, sq, [64, 224, 255, 255]);

        // Binary frame counter: 16 blocks along the bottom, 1 == white.
        let block = 16.min(self.width / 32).max(4);
        let base_y = self.height.saturating_sub(block + 4);
        for bit in 0..16usize {
            let on = (seq >> bit) & 1 == 1;
            let color = if on {
                [255, 255, 255, 255]
            } else {
                [32, 32, 32, 255]
            };
            self.fill_rect(4 + bit * (block + 2), base_y, block, block, color);
        }
    }

    pub fn copy_into(&self, dst: &mut [u8]) {
        let len = self.canvas.len().min(dst.len());
        dst[..len].copy_from_slice(&self.canvas[..len]);
    }
}

/// Nearest-neighbour letterbox blit: scales `src` (top-down BGRA,
/// `src_w x src_h`, stride == src_w * 4) to fit inside `dst`
/// (`dst_w x dst_h`), filling the unused area with black. Used when the phone's
/// frame size differs from the negotiated DirectShow media type.
pub fn blit_letterbox(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    dst: &mut [u8],
    dst_w: usize,
    dst_h: usize,
) {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return;
    }
    let dst_stride = dst_w * 4;
    if src_w == dst_w && src_h == dst_h {
        let len = (dst_stride * dst_h).min(dst.len()).min(src.len());
        dst[..len].copy_from_slice(&src[..len]);
        return;
    }

    // Fit preserving aspect ratio.
    let scale = ((dst_w as f64) / (src_w as f64)).min((dst_h as f64) / (src_h as f64));
    let out_w = (((src_w as f64) * scale).round().max(1.0) as usize).min(dst_w);
    let out_h = (((src_h as f64) * scale).round().max(1.0) as usize).min(dst_h);
    let off_x = (dst_w - out_w) / 2;
    let off_y = (dst_h - out_h) / 2;

    // Letterbox background.
    for px in dst.chunks_exact_mut(4) {
        px.copy_from_slice(&[0, 0, 0, 255]);
    }

    let x_ratio = (src_w as f64) / (out_w as f64);
    let y_ratio = (src_h as f64) / (out_h as f64);
    for oy in 0..out_h {
        let sy = (((oy as f64) * y_ratio) as usize).min(src_h - 1);
        let src_row = &src[sy * src_w * 4..(sy + 1) * src_w * 4];
        let dst_off = (off_y + oy) * dst_stride + off_x * 4;
        let dst_row = &mut dst[dst_off..dst_off + out_w * 4];
        for (ox, px) in dst_row.chunks_exact_mut(4).enumerate() {
            let sx = (((ox as f64) * x_ratio) as usize).min(src_w - 1);
            px.copy_from_slice(&src_row[sx * 4..sx * 4 + 4]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pattern_renders_and_animates() {
        let format = VideoFormat::new(320, 240);
        let mut pattern = TestPattern::new(format);
        assert_eq!(pattern.canvas.len(), format.frame_bytes());

        pattern.render(0);
        let first = pattern.canvas.clone();
        assert!(
            first
                .chunks_exact(4)
                .any(|px| px[0] != 0 || px[1] != 0 || px[2] != 0),
            "pattern must not be empty"
        );

        pattern.render(1);
        assert_ne!(first, pattern.canvas, "pattern must animate between frames");

        let mut canvas = vec![0u8; format.frame_bytes()];
        pattern.copy_into(&mut canvas);
        assert_eq!(canvas, pattern.canvas);
    }

    #[test]
    fn letterbox_same_size_is_a_copy() {
        let src: Vec<u8> = (0..(64 * 48 * 4)).map(|i| (i % 251) as u8).collect();
        let mut dst = vec![0u8; 64 * 48 * 4];
        blit_letterbox(&src, 64, 48, &mut dst, 64, 48);
        assert_eq!(src, dst);
    }

    #[test]
    fn letterbox_pillarboxes_4by3_into_16by9() {
        // 64x48 (4:3) into 128x72 (16:9): fit height -> 96x72 image, 16px bars.
        let src = vec![200u8; 64 * 48 * 4];
        let mut dst = vec![0u8; 128 * 72 * 4];
        blit_letterbox(&src, 64, 48, &mut dst, 128, 72);

        // Left bar is black.
        assert_eq!(&dst[0..4], &[0, 0, 0, 255]);
        // Center pixel comes from the source.
        let center = ((72 / 2) * 128 + 128 / 2) * 4;
        assert_eq!(&dst[center..center + 4], &[200, 200, 200, 200]);
        // Right bar is black too.
        let right = ((72 / 2) * 128 + 127) * 4;
        assert_eq!(&dst[right..right + 4], &[0, 0, 0, 255]);
    }
}
