//! Screenshots from the whole run, for the review that decides whether a run passed.
//!
//! Many expectations are about a moment that is over by the time the agent says `done` ("the
//! training screen opened, then closing it returned to the menu"). The reviewer therefore sees the
//! screens of the run in time order, numbered, next to the current one, and has to cite the
//! screenshot that proves each expectation.

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{ImageFormat, Rgb, RgbImage};
use zeroframe_core::{AmbientModel, CapturedFrame, LumaGrid, changed_beyond_animation};

/// Most screenshots one review looks at, the current screen included.
pub const MAX_REVIEW_FRAMES: usize = 9;

#[derive(Clone)]
struct Keyframe {
    label: String,
    jpeg: Vec<u8>,
    /// Kept for observed screens, to skip ones that look like the previous.
    luma: Option<LumaGrid>,
    checkpoint: bool,
}

/// Screens worth showing the reviewer, in the order they happened.
#[derive(Clone, Default)]
pub struct KeyframeLog {
    frames: Vec<Keyframe>,
}

/// The image sent to the reviewer and what each numbered screenshot in it is.
#[derive(Debug, Clone)]
pub struct ReviewImage {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// `labels[i]` describes screenshot `#i+1`.
    pub labels: Vec<String>,
}

impl KeyframeLog {
    /// The screen the agent saw at the start of `step`. Skipped when it shows nothing new.
    pub fn observed(&mut self, step: u32, frame: &CapturedFrame, ambient: Option<&AmbientModel>) {
        if let Some(last) = self.frames.iter().rev().find_map(|k| k.luma.as_ref())
            && !changed_beyond_animation(last, &frame.luma, ambient, 32)
        {
            return;
        }
        self.frames.push(Keyframe {
            label: format!("step {step}, screen the agent saw"),
            jpeg: frame.jpeg.clone(),
            luma: Some(frame.luma.clone()),
            checkpoint: false,
        });
    }

    /// A checkpoint screenshot the agent asked for.
    pub fn checkpoint(&mut self, step: u32, label: &str, jpeg: Vec<u8>) {
        self.frames.push(Keyframe {
            label: format!("step {step}, checkpoint \"{label}\""),
            jpeg,
            luma: None,
            checkpoint: true,
        });
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// At most `MAX_REVIEW_FRAMES - 1` earlier screens: checkpoints first, then observed screens
    /// spread over the run (first and last included), back in time order.
    fn pick(&self) -> Vec<&Keyframe> {
        let room = MAX_REVIEW_FRAMES - 1;
        if self.frames.len() <= room {
            return self.frames.iter().collect();
        }
        let checkpoints: Vec<usize> = (0..self.frames.len()).filter(|&i| self.frames[i].checkpoint).collect();
        let observed: Vec<usize> = (0..self.frames.len()).filter(|&i| !self.frames[i].checkpoint).collect();
        let mut keep: Vec<usize> = checkpoints.iter().rev().take(room).copied().collect();
        let left = room - keep.len();
        if left > 0 && !observed.is_empty() {
            if left == 1 {
                keep.push(observed[0]);
            } else {
                for k in 0..left.min(observed.len()) {
                    let at = k * (observed.len() - 1) / (left.min(observed.len()) - 1).max(1);
                    keep.push(observed[at]);
                }
            }
        }
        keep.sort_unstable();
        keep.dedup();
        keep.into_iter().map(|i| &self.frames[i]).collect()
    }

    /// One image for the reviewer: the earlier screens and `now` (always last) as numbered tiles in
    /// time order. With no earlier screens, `now` is sent as it is.
    pub fn review_image(&self, now: &CapturedFrame, now_label: &str) -> ReviewImage {
        let earlier = self.pick();
        let mut labels: Vec<String> = earlier.iter().map(|k| k.label.clone()).collect();
        labels.push(now_label.to_string());
        if earlier.is_empty() {
            return ReviewImage {
                jpeg: now.jpeg.clone(),
                width: now.width,
                height: now.height,
                labels,
            };
        }
        let mut tiles: Vec<&[u8]> = earlier.iter().map(|k| k.jpeg.as_slice()).collect();
        tiles.push(&now.jpeg);
        let aspect = now.height.max(1) as f64 / now.width.max(1) as f64;
        match contact_sheet(&tiles, aspect) {
            Some((jpeg, width, height)) => ReviewImage {
                jpeg,
                width,
                height,
                labels,
            },
            None => ReviewImage {
                jpeg: now.jpeg.clone(),
                width: now.width,
                height: now.height,
                labels: vec![now_label.to_string()],
            },
        }
    }
}

const GAP: u32 = 6;

/// Lay out JPEG screenshots in a grid, number each in its top-left corner, and stay within the
/// vision patch budget (about 1.2 MP, long edge <= 1568 px).
fn contact_sheet(tiles: &[&[u8]], aspect: f64) -> Option<(Vec<u8>, u32, u32)> {
    let n = tiles.len() as u32;
    let cols = if n <= 4 { 2 } else { 3 }.min(n.max(1));
    let rows = n.div_ceil(cols);
    let budget = 1568.0 * 784.0;
    let width = ((budget * cols as f64 / (rows as f64 * aspect)).sqrt()).min(1568.0);
    let tile_w = ((width as u32).saturating_sub(GAP * (cols + 1)) / cols).max(64);
    let tile_h = ((tile_w as f64 * aspect).round() as u32).max(36);
    let sheet_w = tile_w * cols + GAP * (cols + 1);
    let sheet_h = tile_h * rows + GAP * (rows + 1);
    if sheet_h > 1568 {
        return None;
    }
    let mut sheet = RgbImage::from_pixel(sheet_w, sheet_h, Rgb([24, 24, 24]));
    for (i, jpeg) in tiles.iter().enumerate() {
        let (c, r) = (i as u32 % cols, i as u32 / cols);
        let (x0, y0) = (GAP + c * (tile_w + GAP), GAP + r * (tile_h + GAP));
        if let Ok(img) = image::load_from_memory_with_format(jpeg, ImageFormat::Jpeg) {
            let img = img.to_rgb8();
            let scale = (tile_w as f64 / img.width().max(1) as f64).min(tile_h as f64 / img.height().max(1) as f64);
            let (w, h) = (
                ((img.width() as f64 * scale).round() as u32).clamp(1, tile_w),
                ((img.height() as f64 * scale).round() as u32).clamp(1, tile_h),
            );
            let small = image::imageops::resize(&img, w, h, FilterType::Triangle);
            image::imageops::replace(&mut sheet, &small, x0 as i64, y0 as i64);
        }
        draw_number(&mut sheet, x0, y0, (tile_w / 70).clamp(3, 8), i as u32 + 1);
    }
    let mut out = Vec::with_capacity(256 * 1024);
    JpegEncoder::new_with_quality(&mut out, 80)
        .encode(sheet.as_raw(), sheet_w, sheet_h, image::ExtendedColorType::Rgb8)
        .ok()?;
    Some((out, sheet_w, sheet_h))
}

/// 3x5 pixel digits, one row per 3 bits (top row first).
const DIGITS: [[u8; 5]; 10] = [
    [0b111, 0b101, 0b101, 0b101, 0b111],
    [0b010, 0b110, 0b010, 0b010, 0b111],
    [0b111, 0b001, 0b111, 0b100, 0b111],
    [0b111, 0b001, 0b111, 0b001, 0b111],
    [0b101, 0b101, 0b111, 0b001, 0b001],
    [0b111, 0b100, 0b111, 0b001, 0b111],
    [0b111, 0b100, 0b111, 0b101, 0b111],
    [0b111, 0b001, 0b001, 0b001, 0b001],
    [0b111, 0b101, 0b111, 0b101, 0b111],
    [0b111, 0b101, 0b111, 0b001, 0b111],
];

/// White digits on a black box, `s` pixels per font pixel.
fn draw_number(img: &mut RgbImage, x0: u32, y0: u32, s: u32, n: u32) {
    let digits: Vec<usize> = n.to_string().bytes().map(|b| (b - b'0') as usize).collect();
    let box_w = s * (4 * digits.len() as u32 + 1);
    let box_h = s * 7;
    for y in y0..(y0 + box_h).min(img.height()) {
        for x in x0..(x0 + box_w).min(img.width()) {
            img.put_pixel(x, y, Rgb([0, 0, 0]));
        }
    }
    for (k, &d) in digits.iter().enumerate() {
        let dx = x0 + s + k as u32 * 4 * s;
        for (row, bits) in DIGITS[d].iter().enumerate() {
            for col in 0..3u32 {
                if bits & (0b100 >> col) == 0 {
                    continue;
                }
                for py in 0..s {
                    for px in 0..s {
                        let (x, y) = (dx + col * s + px, y0 + s + row as u32 * s + py);
                        if x < img.width() && y < img.height() {
                            img.put_pixel(x, y, Rgb([255, 255, 255]));
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroframe_core::{CaptureMapping, Rect};

    fn frame(shade: u8) -> CapturedFrame {
        let img = RgbImage::from_pixel(640, 384, Rgb([shade, shade, shade]));
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 80)
            .encode(img.as_raw(), 640, 384, image::ExtendedColorType::Rgb8)
            .unwrap();
        CapturedFrame {
            seq: 0,
            timestamp_ms: 0,
            width: 640,
            height: 384,
            jpeg,
            luma: LumaGrid::from_rgb(img.as_raw(), 640, 384),
            mapping: CaptureMapping::full_display(Rect::new(0.0, 0.0, 640.0, 384.0), 640, 384, 640, 384, 1.0),
            dirty_rect: None,
            window: None,
        }
    }

    #[test]
    fn earlier_screens_come_first_in_time_order_and_repeats_are_skipped() {
        let mut log = KeyframeLog::default();
        log.observed(1, &frame(20), None);
        log.observed(2, &frame(20), None); // nothing new
        log.checkpoint(2, "training_open", frame(120).jpeg);
        log.observed(3, &frame(200), None);
        let img = log.review_image(&frame(90), "now");
        assert_eq!(
            img.labels,
            vec![
                "step 1, screen the agent saw",
                "step 2, checkpoint \"training_open\"",
                "step 3, screen the agent saw",
                "now"
            ]
        );
        assert!(img.width <= 1568 && img.height <= 1568);
        assert!((img.width / 28 + 1) * (img.height / 28 + 1) <= 1700);
        let sheet = image::load_from_memory(&img.jpeg).unwrap().to_rgb8();
        assert_eq!((sheet.width(), sheet.height()), (img.width, img.height));
        // Tile #1 carries its number badge: white font pixels on black.
        let s = ((img.width - 3 * GAP) / 2 / 70).clamp(3, 8);
        // "1" lights the middle column of its top row.
        let px = sheet.get_pixel(GAP + 2 * s + s / 2, GAP + s + s / 2);
        assert!(px[0] > 180, "{px:?}");
    }

    #[test]
    fn long_runs_keep_checkpoints_and_the_start() {
        let mut log = KeyframeLog::default();
        for step in 1..=20u32 {
            log.observed(step, &frame(if step % 2 == 0 { 40 } else { 200 }), None);
            if step % 5 == 0 {
                log.checkpoint(step, &format!("cp{step}"), frame(1).jpeg);
            }
        }
        let img = log.review_image(&frame(250), "now");
        assert_eq!(img.labels.len(), MAX_REVIEW_FRAMES);
        assert_eq!(img.labels[0], "step 1, screen the agent saw");
        for cp in ["cp5", "cp10", "cp15", "cp20"] {
            assert!(img.labels.iter().any(|l| l.contains(cp)), "{:?}", img.labels);
        }
        assert_eq!(img.labels.last().unwrap(), "now");
    }

    #[test]
    fn without_earlier_screens_the_current_one_is_sent_as_is() {
        let now = frame(30);
        let img = KeyframeLog::default().review_image(&now, "now");
        assert_eq!(img.jpeg, now.jpeg);
        assert_eq!(img.labels, vec!["now"]);
    }
}
