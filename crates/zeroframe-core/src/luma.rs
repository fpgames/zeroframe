use serde::{Deserialize, Serialize};

/// Dense 256x160 luma grid (~5px spacing on 1280p frames).
/// Fine enough to catch single typed characters, HP bars, or small HUD counters in games,
/// while tiny (~40 KB) and fast (< 0.2 ms) to compare.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LumaGrid {
    pub cols: usize,
    pub rows: usize,
    pub samples: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DirtyRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub changed_cells: usize,
    pub change_ratio: f32,
}

impl LumaGrid {
    pub const DEFAULT_COLS: usize = 256;
    pub const DEFAULT_ROWS: usize = 160;

    /// Sample from 32-bit BGRA pixel buffer (macOS ScreenCaptureKit / Windows DXGI D3D11 native format).
    pub fn from_bgra(bytes: &[u8], width: u32, height: u32, stride: usize) -> Self {
        let cols = Self::DEFAULT_COLS;
        let rows = Self::DEFAULT_ROWS;
        let mut samples = vec![0u8; cols * rows];
        if width == 0 || height == 0 || bytes.is_empty() {
            return Self {
                cols,
                rows,
                samples,
            };
        }
        let w = width as usize;
        let h = height as usize;
        let xs: Vec<usize> = (0..cols)
            .map(|c| ((c * w + w / 2) / cols).min(w - 1) * 4)
            .collect();

        for r in 0..rows {
            let y = ((r * h + h / 2) / rows).min(h - 1);
            let row_off = y * stride;
            if row_off >= bytes.len() {
                continue;
            }
            for (c, &x_off) in xs.iter().enumerate() {
                let idx = row_off + x_off;
                if idx + 2 < bytes.len() {
                    let b = bytes[idx] as u32;
                    let g = bytes[idx + 1] as u32;
                    let red = bytes[idx + 2] as u32;
                    samples[r * cols + c] = ((b * 29 + g * 150 + red * 77) >> 8) as u8;
                }
            }
        }
        Self {
            cols,
            rows,
            samples,
        }
    }

    /// Sample from 24-bit RGB buffer (e.g. decoded image or mock renderer).
    pub fn from_rgb(bytes: &[u8], width: u32, height: u32) -> Self {
        let cols = Self::DEFAULT_COLS;
        let rows = Self::DEFAULT_ROWS;
        let mut samples = vec![0u8; cols * rows];
        if width == 0 || height == 0 || bytes.is_empty() {
            return Self {
                cols,
                rows,
                samples,
            };
        }
        let w = width as usize;
        let h = height as usize;
        let stride = w * 3;
        let xs: Vec<usize> = (0..cols)
            .map(|c| ((c * w + w / 2) / cols).min(w - 1) * 3)
            .collect();
        for r in 0..rows {
            let y = ((r * h + h / 2) / rows).min(h - 1);
            let row_off = y * stride;
            for (c, &x_off) in xs.iter().enumerate() {
                let idx = row_off + x_off;
                if idx + 2 < bytes.len() {
                    let red = bytes[idx] as u32;
                    let g = bytes[idx + 1] as u32;
                    let b = bytes[idx + 2] as u32;
                    samples[r * cols + c] = ((b * 29 + g * 150 + red * 77) >> 8) as u8;
                }
            }
        }
        Self {
            cols,
            rows,
            samples,
        }
    }

    pub fn solid(luma: u8) -> Self {
        Self {
            cols: Self::DEFAULT_COLS,
            rows: Self::DEFAULT_ROWS,
            samples: vec![luma; Self::DEFAULT_COLS * Self::DEFAULT_ROWS],
        }
    }

    /// Compare two grids and compute changed bounding rectangle in pixel coordinates.
    pub fn diff(
        &self,
        other: &Self,
        frame_width: u32,
        frame_height: u32,
        threshold: u8,
        min_changed_cells: usize,
    ) -> Option<DirtyRect> {
        if self.cols != other.cols
            || self.rows != other.rows
            || self.samples.len() != other.samples.len()
        {
            return Some(DirtyRect {
                x: 0,
                y: 0,
                width: frame_width,
                height: frame_height,
                changed_cells: self.samples.len(),
                change_ratio: 1.0,
            });
        }

        let mut min_c = usize::MAX;
        let mut min_r = usize::MAX;
        let mut max_c = 0usize;
        let mut max_r = 0usize;
        let mut changed = 0usize;

        for (i, (&a, &b)) in self.samples.iter().zip(&other.samples).enumerate() {
            if a.abs_diff(b) > threshold {
                let r = i / self.cols;
                let c = i % self.cols;
                min_c = min_c.min(c);
                max_c = max_c.max(c);
                min_r = min_r.min(r);
                max_r = max_r.max(r);
                changed += 1;
            }
        }

        if changed < min_changed_cells || min_c == usize::MAX {
            return None;
        }

        let cw = frame_width as f64 / self.cols as f64;
        let rh = frame_height as f64 / self.rows as f64;
        let x = (min_c as f64 * cw).floor() as u32;
        let y = (min_r as f64 * rh).floor() as u32;
        let x2 = (((max_c + 1) as f64 * cw).ceil() as u32).min(frame_width);
        let y2 = (((max_r + 1) as f64 * rh).ceil() as u32).min(frame_height);

        Some(DirtyRect {
            x,
            y,
            width: x2.saturating_sub(x).max(1),
            height: y2.saturating_sub(y).max(1),
            changed_cells: changed,
            change_ratio: changed as f32 / self.samples.len().max(1) as f32,
        })
    }
}

/// Stateful frame change gate keeping the baseline until a real change crosses threshold,
/// preventing small incremental changes from disappearing between heartbeats.
#[derive(Debug, Clone)]
pub struct FrameGate {
    pub threshold: u8,
    pub min_changed_cells: usize,
    last: Option<LumaGrid>,
}

impl Default for FrameGate {
    fn default() -> Self {
        Self::new(6, 2)
    }
}

impl FrameGate {
    pub fn new(threshold: u8, min_changed_cells: usize) -> Self {
        Self {
            threshold,
            min_changed_cells,
            last: None,
        }
    }

    pub fn feed(&mut self, grid: LumaGrid, width: u32, height: u32) -> Option<DirtyRect> {
        match &self.last {
            None => {
                let total = grid.samples.len();
                self.last = Some(grid);
                Some(DirtyRect {
                    x: 0,
                    y: 0,
                    width,
                    height,
                    changed_cells: total,
                    change_ratio: 1.0,
                })
            }
            Some(prev) => {
                let dirty = prev.diff(&grid, width, height, self.threshold, self.min_changed_cells);
                if dirty.is_some() {
                    self.last = Some(grid);
                }
                dirty
            }
        }
    }

    pub fn reset(&mut self) {
        self.last = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_gate_detects_small_hud_change_and_ignores_identical() {
        let mut gate = FrameGate::default();
        let g1 = LumaGrid::solid(20);
        let first = gate.feed(g1.clone(), 1280, 720);
        assert!(first.is_some());
        assert!(gate.feed(g1.clone(), 1280, 720).is_none());

        let mut g2 = g1;
        g2.samples[10 * LumaGrid::DEFAULT_COLS + 20] = 200;
        g2.samples[10 * LumaGrid::DEFAULT_COLS + 21] = 200;
        let dirty = gate.feed(g2, 1280, 720).expect("must detect 2-cell HUD delta");
        assert_eq!(dirty.changed_cells, 2);
        assert!(dirty.width < 100 && dirty.height < 50);
    }
}
