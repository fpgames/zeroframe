use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

impl Point {
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn contains(&self, p: Point) -> bool {
        p.x >= self.x
            && p.x <= self.x + self.width
            && p.y >= self.y
            && p.y <= self.y + self.height
    }

    pub fn center(&self) -> Point {
        Point::new(self.x + self.width * 0.5, self.y + self.height * 0.5)
    }
}

/// Coordinate system used by a vision model or action script.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordSpace {
    /// 0..=1000 normalized coordinates (Qwen3-VL, Doubao Seed, Gemini, game-resolution-independent DSL).
    #[default]
    Norm1000,
    /// Direct pixel coordinates of the image sent to the model (patch-aligned Claude / OpenAI).
    ImagePixels,
    /// OS logical screen points (multi-monitor virtual desktop coordinates; secondary displays may be negative).
    LogicalPoints,
}

/// Maps coordinates from model/image space to OS logical screen points for input injection.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CaptureMapping {
    /// Target capture region in OS logical coordinates (top-left origin).
    pub target_rect: Rect,
    /// Native captured pixel size before model downscaling.
    pub source_width: u32,
    pub source_height: u32,
    /// Encoded image size delivered to the model/agent.
    pub image_width: u32,
    pub image_height: u32,
    /// Display backing scale (e.g. 2.0 on Retina macOS, 1.5 on 150% Windows DPI).
    pub scale_factor: f64,
}

impl CaptureMapping {
    pub fn full_display(
        logical_rect: Rect,
        source_w: u32,
        source_h: u32,
        image_w: u32,
        image_h: u32,
        scale_factor: f64,
    ) -> Self {
        Self {
            target_rect: logical_rect,
            source_width: source_w.max(1),
            source_height: source_h.max(1),
            image_width: image_w.max(1),
            image_height: image_h.max(1),
            scale_factor: scale_factor.max(0.5),
        }
    }

    /// Convert a coordinate in `space` to OS global logical screen points.
    pub fn to_logical(&self, x: f64, y: f64, space: CoordSpace) -> Point {
        match space {
            CoordSpace::Norm1000 => {
                let nx = (x / 1000.0).clamp(0.0, 1.0);
                let ny = (y / 1000.0).clamp(0.0, 1.0);
                Point::new(
                    self.target_rect.x + nx * self.target_rect.width,
                    self.target_rect.y + ny * self.target_rect.height,
                )
            }
            CoordSpace::ImagePixels => {
                let nx = (x / self.image_width as f64).clamp(0.0, 1.0);
                let ny = (y / self.image_height as f64).clamp(0.0, 1.0);
                Point::new(
                    self.target_rect.x + nx * self.target_rect.width,
                    self.target_rect.y + ny * self.target_rect.height,
                )
            }
            CoordSpace::LogicalPoints => Point::new(x, y),
        }
    }

    /// Convert a coordinate in `space` to a `0.0..=1.0` fraction of the captured target.
    pub fn to_fraction(&self, x: f64, y: f64, space: CoordSpace) -> Point {
        let p = self.to_logical(x, y, space);
        Point::new(
            ((p.x - self.target_rect.x) / self.target_rect.width.max(1.0)).clamp(0.0, 1.0),
            ((p.y - self.target_rect.y) / self.target_rect.height.max(1.0)).clamp(0.0, 1.0),
        )
    }

    /// Convert OS global logical points back to 0..1000 normalized coordinates within target_rect.
    pub fn to_norm1000(&self, p: Point) -> Point {
        let nx = ((p.x - self.target_rect.x) / self.target_rect.width.max(1.0)).clamp(0.0, 1.0);
        let ny = ((p.y - self.target_rect.y) / self.target_rect.height.max(1.0)).clamp(0.0, 1.0);
        Point::new((nx * 1000.0).round(), (ny * 1000.0).round())
    }
}

/// Compute downscaled image dimensions aligned to 28px vision patches (<= 1568 patches, <= 1568px
/// on the long edge) so vision encoders don't silently rescale the frame and drift coordinates.
pub fn fit_patch_aligned(width: u32, height: u32, max_width: u32) -> (u32, u32) {
    let w = width.max(1);
    let h = height.max(1);
    let mut tw = w.min(max_width.max(280));
    loop {
        let th = ((h as f64) * (tw as f64) / (w as f64)).round().max(1.0) as u32;
        let patches = tw.div_ceil(28) * th.div_ceil(28);
        if (patches <= 1568 && tw <= 1568 && th <= 1568) || tw <= 280 {
            return (tw.max(1), th.max(1));
        }
        tw = tw.saturating_sub(28).max(280);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn norm1000_window_mapping_handles_offset_and_retina() {
        let map = CaptureMapping::full_display(
            Rect::new(100.0, 50.0, 1280.0, 720.0),
            2560,
            1440,
            1280,
            720,
            2.0,
        );
        let center = map.to_logical(500.0, 500.0, CoordSpace::Norm1000);
        assert!((center.x - 740.0).abs() < 1e-6);
        assert!((center.y - 410.0).abs() < 1e-6);

        let top_left = map.to_logical(0.0, 0.0, CoordSpace::ImagePixels);
        assert!((top_left.x - 100.0).abs() < 1e-6);
        assert!((top_left.y - 50.0).abs() < 1e-6);
    }

    #[test]
    fn patch_aligned_keeps_under_budget() {
        let (tw, th) = fit_patch_aligned(3840, 2160, 1568);
        assert!(tw <= 1568 && th <= 1568);
        assert!(tw.div_ceil(28) * th.div_ceil(28) <= 1568);
    }
}
