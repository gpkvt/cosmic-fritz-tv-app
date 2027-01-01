//! Detection of black letterbox and pillarbox bars in decoded RGBA frames.
//!
//! The scan reads only sampled pixels along each edge band, so its cost per
//! check is a few thousand byte reads. Results are quantised and must be
//! confirmed over several checks before a crop is applied, so dark scenes do
//! not make the picture jump.

use crate::frame::VideoFrame;

/// A channel value at or below this counts as black. Limited-range black is
/// 16, and a small margin absorbs compression noise.
const BLACK_MAX: u8 = 24;
const SAMPLES: usize = 64;
/// Percentage of sampled pixels in a line that must be black. Below 100 so a
/// channel logo drawn inside the black band does not end the bar. A logo may
/// cover up to about a fifth of a line; a picture edge with more bright content
/// still ends the bar.
const BAND_LINE_PERCENT: usize = 80;
/// Bars are reported in multiples of this many pixels, so one-pixel noise does
/// not change the crop.
const QUANTUM: usize = 8;
/// A bar may cover at most this share of a dimension. A fully black frame
/// therefore produces no crop rather than a cropped black screen.
const MAX_BAR_PERCENT: usize = 40;
/// Identical consecutive samples needed before a crop is applied.
const STABLE_SAMPLES: u8 = 3;

/// Black bar sizes in source pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CropPixels {
    pub left: u32,
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
}

/// Detect black bars in the newest frame, or `None` if its pixels are not
/// available.
pub fn detect_black_bars(frame: &VideoFrame) -> Option<CropPixels> {
    let width = frame.width as usize;
    let height = frame.height as usize;
    let stride = frame.stride;
    let offset = frame.offset;
    let needed = stride.checked_mul(height)?;
    frame.with_bytes(|bytes| {
        let pixels = bytes.get(offset..offset.checked_add(needed)?)?;
        detect_in_rgba(pixels, stride, width, height)
    })?
}

fn detect_in_rgba(pixels: &[u8], stride: usize, width: usize, height: usize) -> Option<CropPixels> {
    if width == 0 || height == 0 || stride < width * 4 || pixels.len() < stride * height {
        return None;
    }
    let is_black = |x: usize, y: usize| {
        let index = y * stride + x * 4;
        pixels[index] <= BLACK_MAX
            && pixels[index + 1] <= BLACK_MAX
            && pixels[index + 2] <= BLACK_MAX
    };
    let row_black = |y: usize| {
        let black = (0..SAMPLES)
            .filter(|i| is_black(i * width / SAMPLES, y))
            .count();
        black * 100 >= SAMPLES * BAND_LINE_PERCENT
    };
    let column_black = |x: usize| {
        let black = (0..SAMPLES)
            .filter(|i| is_black(x, i * height / SAMPLES))
            .count();
        black * 100 >= SAMPLES * BAND_LINE_PERCENT
    };
    let top = leading_bar(height, &|i| row_black(i));
    let bottom = leading_bar(height, &|i| row_black(height - 1 - i));
    let left = leading_bar(width, &|i| column_black(i));
    let right = leading_bar(width, &|i| column_black(width - 1 - i));
    Some(CropPixels {
        left: left as u32,
        top: top as u32,
        right: right as u32,
        bottom: bottom as u32,
    })
}

/// Count consecutive black lines from one edge, quantised. A bar that reaches
/// the size limit is treated as no bar on that edge.
fn leading_bar(length: usize, is_black_line: &dyn Fn(usize) -> bool) -> usize {
    let limit = length * MAX_BAR_PERCENT / 100;
    let mut count = 0;
    while count < limit && is_black_line(count) {
        count += 1;
    }
    if count >= limit {
        return 0;
    }
    count / QUANTUM * QUANTUM
}

/// Applies a crop only after it has been observed on several consecutive checks.
#[derive(Debug, Default)]
pub struct BorderTracker {
    applied: CropPixels,
    candidate: CropPixels,
    streak: u8,
}

impl BorderTracker {
    pub fn observe(&mut self, sample: CropPixels) -> CropPixels {
        if sample == self.candidate {
            self.streak = self.streak.saturating_add(1);
        } else {
            self.candidate = sample;
            self.streak = 1;
        }
        if self.streak >= STABLE_SAMPLES {
            self.applied = self.candidate;
        }
        self.applied
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::{BorderTracker, CropPixels, detect_in_rgba};

    const GRAY: [u8; 4] = [128, 128, 128, 255];
    const BLACK: [u8; 4] = [0, 0, 0, 255];

    /// Build a frame where pixels inside the given rectangle are black and
    /// everything else is mid-grey.
    fn frame(width: usize, height: usize, black_rect: impl Fn(usize, usize) -> bool) -> Vec<u8> {
        let mut pixels = Vec::with_capacity(width * height * 4);
        for y in 0..height {
            for x in 0..width {
                pixels.extend_from_slice(if black_rect(x, y) { &BLACK } else { &GRAY });
            }
        }
        pixels
    }

    #[test]
    fn letterbox_bars_are_detected_top_and_bottom() {
        let (w, h) = (320, 240);
        let pixels = frame(w, h, |_, y| y < 30 || y >= h - 30);
        assert_eq!(
            detect_in_rgba(&pixels, w * 4, w, h),
            Some(CropPixels {
                left: 0,
                top: 24,
                right: 0,
                bottom: 24
            })
        );
    }

    #[test]
    fn pillarbox_bars_are_detected_left_and_right() {
        let (w, h) = (320, 240);
        let pixels = frame(w, h, |x, _| x < 16 || x >= w - 16);
        assert_eq!(
            detect_in_rgba(&pixels, w * 4, w, h),
            Some(CropPixels {
                left: 16,
                top: 0,
                right: 16,
                bottom: 0
            })
        );
    }

    #[test]
    fn a_logo_inside_the_black_band_does_not_end_the_bar() {
        let (w, h) = (320, 240);
        // A grey logo about an eighth of the width, sitting in the top band.
        let pixels = frame(w, h, |x, y| {
            y < 30 && !((20..60).contains(&x) && (6..20).contains(&y)) || y >= h - 30
        });
        assert_eq!(
            detect_in_rgba(&pixels, w * 4, w, h),
            Some(CropPixels {
                left: 0,
                top: 24,
                right: 0,
                bottom: 24
            })
        );
    }

    #[test]
    fn a_picture_edge_with_much_bright_content_still_ends_the_bar() {
        let (w, h) = (320, 240);
        // Below the black band, the top rows are half bright picture content.
        let pixels = frame(w, h, |x, y| y < 30 && x < w / 2 || y >= h - 30 && y < h);
        let crop = detect_in_rgba(&pixels, w * 4, w, h).expect("frame is readable");
        assert_eq!(crop.top, 0, "the bright half-row must end the top band");
        assert_eq!(crop.bottom, 24);
    }

    #[test]
    fn a_full_picture_has_no_bars() {
        let (w, h) = (320, 240);
        let pixels = frame(w, h, |_, _| false);
        assert_eq!(
            detect_in_rgba(&pixels, w * 4, w, h),
            Some(CropPixels::default())
        );
    }

    #[test]
    fn a_fully_black_frame_is_not_cropped() {
        let (w, h) = (320, 240);
        let pixels = frame(w, h, |_, _| true);
        assert_eq!(
            detect_in_rgba(&pixels, w * 4, w, h),
            Some(CropPixels::default())
        );
    }

    #[test]
    fn a_thin_border_below_one_quantum_is_ignored() {
        let (w, h) = (320, 240);
        let pixels = frame(w, h, |_, y| y < 5);
        assert_eq!(
            detect_in_rgba(&pixels, w * 4, w, h),
            Some(CropPixels::default())
        );
    }

    #[test]
    fn a_crop_applies_only_after_it_is_seen_on_consecutive_checks() {
        let cropped = CropPixels {
            left: 0,
            top: 24,
            right: 0,
            bottom: 24,
        };
        let mut tracker = BorderTracker::default();
        assert_eq!(tracker.observe(cropped), CropPixels::default());
        assert_eq!(tracker.observe(cropped), CropPixels::default());
        assert_eq!(tracker.observe(cropped), cropped);
        // A different sample restarts the count and keeps the applied crop.
        assert_eq!(tracker.observe(CropPixels::default()), cropped);
        assert_eq!(tracker.observe(CropPixels::default()), cropped);
        assert_eq!(
            tracker.observe(CropPixels::default()),
            CropPixels::default()
        );
    }
}
