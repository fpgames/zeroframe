//! Telling a screen's own animation apart from changes caused by input.
//!
//! Many game screens never stand still (animated backgrounds, particles, idle characters), so
//! "some pixels changed" says nothing about whether a click did anything. Cells that move by
//! themselves are collected in a [`MotionMask`]; a change only counts when it shows up outside that
//! mask, or when the whole picture shifts far more than the animation alone ever does (fades,
//! scene cuts over a fully animated 3D view).

use std::collections::VecDeque;

use crate::luma::LumaGrid;

/// Luma difference between two frames that counts as motion. Low, so slow drifts count as animation.
pub const MOTION_DELTA: u8 = 4;
/// Luma difference from the reference screen that counts as a changed cell.
pub const CHANGE_DELTA: u8 = 12;

/// Cells of a [`LumaGrid`] that were seen moving.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MotionMask {
    cols: usize,
    rows: usize,
    cells: Vec<bool>,
}

impl MotionMask {
    pub fn new(cols: usize, rows: usize) -> Self {
        Self { cols, rows, cells: vec![false; cols * rows] }
    }

    pub fn for_grid(g: &LumaGrid) -> Self {
        Self::new(g.cols, g.rows)
    }

    fn fits(&self, g: &LumaGrid) -> bool {
        g.cols == self.cols && g.rows == self.rows && g.samples.len() == self.cells.len()
    }

    /// Mark cells that differ between `a` and `b` by more than `delta`, plus their neighbours:
    /// moving edges wander by a cell or so from one frame to the next.
    pub fn mark_changes(&mut self, a: &LumaGrid, b: &LumaGrid, delta: u8) {
        if !self.fits(a) || !self.fits(b) {
            return;
        }
        for (i, (&x, &y)) in a.samples.iter().zip(&b.samples).enumerate() {
            if x.abs_diff(y) > delta {
                self.mark_around(i);
            }
        }
    }

    fn mark_around(&mut self, i: usize) {
        let (r, c) = (i / self.cols, i % self.cols);
        for rr in r.saturating_sub(1)..=(r + 1).min(self.rows - 1) {
            for cc in c.saturating_sub(1)..=(c + 1).min(self.cols - 1) {
                self.cells[rr * self.cols + cc] = true;
            }
        }
    }

    pub fn union(&mut self, other: &MotionMask) {
        if other.cells.len() == self.cells.len() {
            for (a, &b) in self.cells.iter_mut().zip(&other.cells) {
                *a |= b;
            }
        }
    }

    pub fn contains(&self, i: usize) -> bool {
        self.cells.get(i).copied().unwrap_or(false)
    }

    /// Mark the cells within `radius` cells of (`col`, `row`).
    pub fn mark_disc(&mut self, col: isize, row: isize, radius: isize) {
        for r in row - radius..=row + radius {
            for c in col - radius..=col + radius {
                if r >= 0 && c >= 0 && (r as usize) < self.rows && (c as usize) < self.cols {
                    self.cells[r as usize * self.cols + c as usize] = true;
                }
            }
        }
    }

    /// Grow marked cells to whole blocks of `block`x`block` cells. An animation seen for a moment
    /// (a scrolling band, particles, a waving flag) soon moves over the rest of its area, so the
    /// whole area is treated as animated. Blocks with fewer than `min_marked` marked cells are
    /// left out, so a stray cell does not hide a block.
    pub fn to_regions(&self, block: usize, min_marked: usize) -> MotionMask {
        let block = block.max(1);
        let mut out = MotionMask::new(self.cols, self.rows);
        for br in (0..self.rows).step_by(block) {
            for bc in (0..self.cols).step_by(block) {
                let (r_end, c_end) = ((br + block).min(self.rows), (bc + block).min(self.cols));
                let marked = (br..r_end)
                    .flat_map(|r| (bc..c_end).map(move |c| r * self.cols + c))
                    .filter(|&i| self.cells[i])
                    .count();
                if marked >= min_marked {
                    for r in br..r_end {
                        for c in bc..c_end {
                            out.cells[r * self.cols + c] = true;
                        }
                    }
                }
            }
        }
        out
    }

    /// So much moves by itself (a camera that never rests) that leaving it out leaves nothing to
    /// compare: "nothing else changed" then says nothing.
    pub fn hides_most(&self) -> bool {
        self.coverage() > 0.5
    }

    /// Share of the screen that is animating, `0.0..=1.0`.
    pub fn coverage(&self) -> f32 {
        self.cells.iter().filter(|&&c| c).count() as f32 / self.cells.len().max(1) as f32
    }
}

/// How `frame` differs from `reference`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChangeScore {
    /// Changed cells outside the motion mask.
    pub outside: usize,
    /// Mean absolute luma difference over the whole frame.
    pub mean_delta: f32,
}

pub fn change_score(reference: &LumaGrid, frame: &LumaGrid, mask: &MotionMask) -> ChangeScore {
    if reference.samples.len() != frame.samples.len() {
        return ChangeScore { outside: frame.samples.len(), mean_delta: 255.0 };
    }
    let mut outside = 0usize;
    let mut total = 0u64;
    for (i, (&a, &b)) in reference.samples.iter().zip(&frame.samples).enumerate() {
        let d = a.abs_diff(b);
        total += d as u64;
        if d > CHANGE_DELTA && !mask.contains(i) {
            outside += 1;
        }
    }
    ChangeScore { outside, mean_delta: total as f32 / frame.samples.len().max(1) as f32 }
}

fn mean_delta(a: &LumaGrid, b: &LumaGrid) -> f32 {
    if a.samples.len() != b.samples.len() || a.samples.is_empty() {
        return 0.0;
    }
    let total: u64 = a.samples.iter().zip(&b.samples).map(|(&x, &y)| x.abs_diff(y) as u64).sum();
    total as f32 / a.samples.len() as f32
}

/// A whole-picture shift this large cannot come from the screen's own animation.
fn is_global_shift(score: &ChangeScore, motion_level: f32) -> bool {
    score.mean_delta >= 3.0 * motion_level + 20.0
}

/// Learns a screen's own animation from frames captured while no input is sent.
#[derive(Debug, Clone, Default)]
pub struct AmbientModel {
    first: Option<LumaGrid>,
    last: Option<LumaGrid>,
    mask: Option<MotionMask>,
    /// Largest mean per-frame change seen from the animation alone.
    motion_level: f32,
    pairs: u32,
    /// Per block of `REGION_BLOCK` cells: in how many frame pairs something in it moved.
    block_moves: Vec<u8>,
    /// Per cell: its largest change between two frames.
    largest_step: Vec<u8>,
}

/// Frame pairs a block must move in to count as animating on and on, not changing once: more than
/// a popup takes to fade in.
const REPEAT_PAIRS: u8 = 4;

impl AmbientModel {
    pub fn learn(&mut self, frame: &LumaGrid) {
        let Some(first) = self.first.as_ref() else {
            self.first = Some(frame.clone());
            self.last = Some(frame.clone());
            self.mask = Some(MotionMask::for_grid(frame));
            self.block_moves = vec![0; frame.cols.div_ceil(REGION_BLOCK) * frame.rows.div_ceil(REGION_BLOCK)];
            self.largest_step = vec![0; frame.samples.len()];
            return;
        };
        let (Some(last), Some(mask)) = (self.last.as_ref(), self.mask.as_mut()) else { return };
        mask.mark_changes(last, frame, MOTION_DELTA);
        // A slow drift never crosses the threshold between two frames, but does against the first.
        mask.mark_changes(first, frame, CHANGE_DELTA);
        if mask.fits(last) && mask.fits(frame) {
            let block_cols = frame.cols.div_ceil(REGION_BLOCK);
            let mut moved = vec![0u8; self.block_moves.len()];
            for (i, (&a, &b)) in last.samples.iter().zip(&frame.samples).enumerate() {
                let d = a.abs_diff(b);
                self.largest_step[i] = self.largest_step[i].max(d);
                if d > MOTION_DELTA {
                    let block = i / frame.cols / REGION_BLOCK * block_cols + i % frame.cols / REGION_BLOCK;
                    moved[block] = moved[block].saturating_add(1);
                }
            }
            for (total, &cells) in self.block_moves.iter_mut().zip(&moved) {
                // One stray cell is not motion.
                *total = total.saturating_add((cells >= 2) as u8);
            }
        }
        self.motion_level = self.motion_level.max(mean_delta(last, frame));
        self.pairs += 1;
        self.last = Some(frame.clone());
    }

    /// Like [`mask`](Self::mask), but only what animates on and on: blocks in which something moved
    /// in several frame pairs (a sweep passes each cell only now and then, but its area never
    /// rests), and cells that drifted away from the first frame without ever jumping. A change
    /// that happened once while learning (a popup appeared) is left out, so it still counts as a
    /// change of the screen.
    pub fn repeating_mask(&self) -> Option<MotionMask> {
        let (first, last) = (self.first.as_ref()?, self.last.as_ref()?);
        let mut drift = MotionMask::for_grid(first);
        if !drift.fits(last) {
            return Some(drift);
        }
        for i in 0..first.samples.len() {
            if first.samples[i].abs_diff(last.samples[i]) > CHANGE_DELTA && self.largest_step[i] <= CHANGE_DELTA {
                drift.mark_around(i);
            }
        }
        let mut m = drift.to_regions(REGION_BLOCK, 2);
        let block_cols = first.cols.div_ceil(REGION_BLOCK);
        for (i, cell) in m.cells.iter_mut().enumerate() {
            let block = i / first.cols / REGION_BLOCK * block_cols + i % first.cols / REGION_BLOCK;
            *cell |= self.block_moves[block] >= REPEAT_PAIRS;
        }
        Some(m)
    }

    /// At least two frame pairs were seen.
    pub fn is_ready(&self) -> bool {
        self.pairs >= 2
    }

    /// Areas that animate by themselves: moving cells grown to blocks of 8x8 cells (about 40 px on
    /// a 1280 px wide capture).
    pub fn mask(&self) -> Option<MotionMask> {
        self.mask.as_ref().map(|m| m.to_regions(REGION_BLOCK, 2))
    }

    /// Frame pairs seen.
    pub fn pairs(&self) -> u32 {
        self.pairs
    }

    pub fn motion_level(&self) -> f32 {
        self.motion_level
    }
}

const REGION_BLOCK: usize = 8;

/// Number of recent frame pairs used to spot cells that are animating right now.
const RECENT_PAIRS: usize = 6;

/// Decides when a screen has really changed compared with `reference`, ignoring its own animation.
///
/// Uses the animation learned beforehand (if any) plus cells that moved in at least two of the last
/// few frame pairs. A one-off change (a menu appearing) is therefore seen at once, while a fade is
/// seen as soon as it settles. A change has to hold for two frames in a row.
#[derive(Debug, Clone)]
pub struct ChangeDetector {
    reference: LumaGrid,
    ambient: Option<MotionMask>,
    ambient_level: Option<f32>,
    min_cells: usize,
    prev: Option<LumaGrid>,
    recent: VecDeque<(MotionMask, f32)>,
    hits: u32,
}

impl ChangeDetector {
    pub fn new(reference: LumaGrid, ambient: Option<&AmbientModel>, min_cells: usize) -> Self {
        let ready = ambient.filter(|a| a.is_ready());
        Self {
            reference,
            ambient: ready.and_then(|a| a.mask()),
            ambient_level: ready.map(|a| a.motion_level()),
            min_cells,
            prev: None,
            recent: VecDeque::new(),
            hits: 0,
        }
    }

    /// Most of the picture moves by itself: only a change of the whole scene can be seen.
    pub fn is_blind(&self) -> bool {
        self.ambient.as_ref().is_some_and(MotionMask::hides_most)
    }

    /// Feed the next frame. Returns `true` once a real change has held for two frames.
    pub fn feed(&mut self, frame: &LumaGrid) -> bool {
        if let Some(prev) = self.prev.as_ref() {
            let mut pair = MotionMask::for_grid(frame);
            pair.mark_changes(prev, frame, MOTION_DELTA);
            self.recent.push_back((pair, mean_delta(prev, frame)));
            if self.recent.len() > RECENT_PAIRS {
                self.recent.pop_front();
            }
        }
        self.prev = Some(frame.clone());
        // Without a learned model, first watch the screen for two frame pairs to see what animates.
        if self.ambient.is_none() && self.recent.len() < 2 {
            return false;
        }

        let mut live = MotionMask::for_grid(frame);
        let mut counts = vec![0u8; frame.samples.len()];
        for (pair, _) in &self.recent {
            for (i, n) in counts.iter_mut().enumerate() {
                *n += pair.contains(i) as u8;
            }
        }
        for (i, &n) in counts.iter().enumerate() {
            if n >= 2 {
                live.cells[i] = true;
            }
        }
        if let Some(a) = &self.ambient {
            live.union(a);
        }
        let level = self.ambient_level.unwrap_or_else(|| {
            let n = self.recent.len().max(1) as f32;
            self.recent.iter().map(|(_, d)| d).sum::<f32>() / n
        });
        let score = change_score(&self.reference, frame, &live);
        if score.outside >= self.min_cells || is_global_shift(&score, level) {
            self.hits += 1;
        } else {
            self.hits = 0;
        }
        self.hits >= 2
    }
}

/// One-shot check: does `frame` show a real change compared with `reference`?
pub fn changed_beyond_animation(
    reference: &LumaGrid,
    frame: &LumaGrid,
    ambient: Option<&AmbientModel>,
    min_cells: usize,
) -> bool {
    let ready = ambient.filter(|a| a.is_ready());
    let mask = ready
        .and_then(|a| a.mask())
        .unwrap_or_else(|| MotionMask::for_grid(frame));
    let score = change_score(reference, frame, &mask);
    score.outside >= min_cells || is_global_shift(&score, ready.map_or(0.0, |a| a.motion_level()))
}

/// Share of the picture (0..=1) that differs between two frames, the screen's own animation
/// ignored. The same measure [`changed_beyond_animation`] compares against a cell count.
pub fn changed_share(reference: &LumaGrid, frame: &LumaGrid, ambient: Option<&AmbientModel>) -> f32 {
    let mask = ambient
        .filter(|a| a.is_ready())
        .and_then(|a| a.mask())
        .unwrap_or_else(|| MotionMask::for_grid(frame));
    change_score(reference, frame, &mask).outside as f32 / frame.samples.len().max(1) as f32
}

/// Decides when a screen has settled, treating endlessly looping animation as settled.
#[derive(Debug, Clone)]
pub struct StableDetector {
    ambient: Option<MotionMask>,
    min_cells: usize,
    prev: Option<LumaGrid>,
    counts: Vec<u16>,
    pairs: u16,
}

/// Pairs seen before a cell that keeps moving is taken for a loop rather than a transition.
const LOOP_AFTER_PAIRS: u16 = 5;

impl StableDetector {
    pub fn new(ambient: Option<&AmbientModel>, min_cells: usize) -> Self {
        Self {
            ambient: ambient.filter(|a| a.is_ready()).and_then(|a| a.mask()),
            min_cells,
            prev: None,
            counts: Vec::new(),
            pairs: 0,
        }
    }

    /// Feed the next frame. Returns `true` when nothing but known animation moved since the last one.
    pub fn feed(&mut self, frame: &LumaGrid) -> bool {
        let Some(prev) = self.prev.replace(frame.clone()) else {
            self.counts = vec![0; frame.samples.len()];
            return false;
        };
        if prev.samples.len() != frame.samples.len() || self.counts.len() != frame.samples.len() {
            self.counts = vec![0; frame.samples.len()];
            self.pairs = 0;
            return false;
        }
        self.pairs = self.pairs.saturating_add(1);
        let mut moving = MotionMask::for_grid(frame);
        moving.mark_changes(&prev, frame, MOTION_DELTA);
        let mut outside = 0usize;
        for i in 0..frame.samples.len() {
            if !moving.contains(i) {
                continue;
            }
            self.counts[i] = self.counts[i].saturating_add(1);
            let known = self.ambient.as_ref().is_some_and(|a| a.contains(i));
            // Moving in most pairs so far: a loop, not a transition that will end.
            let looping = self.pairs >= LOOP_AFTER_PAIRS && self.counts[i] * 2 >= self.pairs;
            if !known && !looping {
                outside += 1;
            }
        }
        outside < self.min_cells
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A static UI with an animated band across the top: the band moves every frame.
    fn animated(t: usize, menu_open: bool) -> LumaGrid {
        let mut g = LumaGrid::solid(60);
        for r in 0..40 {
            for c in 0..g.cols {
                g.samples[r * g.cols + c] = (((c + t * 7) % 32) * 8) as u8;
            }
        }
        if menu_open {
            for r in 80..140 {
                for c in 60..200 {
                    g.samples[r * g.cols + c] = 220;
                }
            }
        }
        g
    }

    fn learned(frames: impl Iterator<Item = LumaGrid>) -> AmbientModel {
        let mut a = AmbientModel::default();
        for f in frames {
            a.learn(&f);
        }
        a
    }

    #[test]
    fn a_menu_that_opened_while_learning_is_not_taken_for_animation_that_repeats() {
        // The menu opens halfway through: learned as moving, but it moved only once.
        let ambient = learned((0..8).map(|t| animated(t, t >= 4)));
        let all = ambient.mask().unwrap();
        let repeating = ambient.repeating_mask().unwrap();
        let menu = 110 * 256 + 130;
        let band = 20 * 256 + 100;
        assert!(all.contains(menu) && all.contains(band));
        assert!(!repeating.contains(menu), "a one-off change is not animation");
        assert!(repeating.contains(band), "the band keeps moving");
    }

    #[test]
    fn a_sweep_that_passes_each_cell_only_once_is_animation_that_repeats() {
        // A bright line two cells wide crosses the screen: no cell moves in more than a few pairs.
        let line = |t: usize| {
            let mut g = LumaGrid::solid(60);
            for r in 0..g.rows {
                for c in t * 2..t * 2 + 2 {
                    g.samples[r * g.cols + 64 + c] = 200;
                }
            }
            g
        };
        let repeating = learned((0..5).map(line)).repeating_mask().unwrap();
        assert!(repeating.contains(80 * 256 + 64 + 7), "the block the line went through");
        assert!(!repeating.contains(80 * 256 + 140), "nothing moved here");
    }

    #[test]
    fn background_animation_alone_is_not_a_change() {
        let ambient = learned((0..6).map(|t| animated(t, false)));
        let mut det = ChangeDetector::new(animated(5, false), Some(&ambient), 16);
        assert!(!(6..40).any(|t| det.feed(&animated(t, false))));
        // Without anything learned beforehand, the band is recognised while waiting.
        let mut det = ChangeDetector::new(animated(0, false), None, 16);
        let fired: Vec<usize> = (1..40).filter(|&t| det.feed(&animated(t, false))).collect();
        assert!(fired.is_empty(), "fired at {fired:?}");
    }

    #[test]
    fn a_menu_opening_over_an_animated_screen_is_seen_quickly() {
        let ambient = learned((0..6).map(|t| animated(t, false)));
        let reference = animated(6, false);
        let mut det = ChangeDetector::new(reference.clone(), Some(&ambient), 16);
        assert!(!det.feed(&animated(7, true)));
        assert!(det.feed(&animated(8, true)), "two frames in a row must be enough");
        // Also without a learned model, against the screen from before the click.
        let mut det = ChangeDetector::new(reference, None, 16);
        let first = (7..40).find(|&t| det.feed(&animated(t, true)));
        assert_eq!(first, Some(10), "two frame pairs to learn the animation, then two frames");
    }

    #[test]
    fn a_fade_is_reported_once_it_settles() {
        let reference = LumaGrid::solid(200);
        let mut det = ChangeDetector::new(reference, None, 16);
        let fade = (0..8).map(|i| LumaGrid::solid(200 - i * 20));
        let settled = std::iter::repeat_n(LumaGrid::solid(40), 10);
        let fired = fade.chain(settled).position(|f| det.feed(&f));
        assert!(fired.is_some(), "a whole-screen fade must count as a change");
    }

    #[test]
    fn slow_drift_learned_beforehand_is_ignored() {
        // Moves by less than MOTION_DELTA per frame, but adds up against the reference.
        let drift = |t: usize| {
            let mut g = LumaGrid::solid(60);
            for r in 0..30 {
                for c in 0..g.cols {
                    g.samples[r * g.cols + c] = 60 + (t as u8) * 3;
                }
            }
            g
        };
        let ambient = learned((0..8).map(drift));
        let mut det = ChangeDetector::new(drift(8), Some(&ambient), 16);
        assert!(!(9..14).any(|t| det.feed(&drift(t))));
    }

    #[test]
    fn one_shot_check_matches() {
        let ambient = learned((0..6).map(|t| animated(t, false)));
        assert!(!changed_beyond_animation(&animated(0, false), &animated(9, false), Some(&ambient), 32));
        assert!(changed_beyond_animation(&animated(0, false), &animated(9, true), Some(&ambient), 32));
    }

    #[test]
    fn looping_animation_counts_as_settled_but_a_transition_does_not() {
        let mut det = StableDetector::new(None, 16);
        let stable_at = (0..30).position(|t| det.feed(&animated(t, false)));
        assert!(matches!(stable_at, Some(t) if t <= LOOP_AFTER_PAIRS as usize + 1), "{stable_at:?}");

        let ambient = learned((0..6).map(|t| animated(t, false)));
        let mut det = StableDetector::new(Some(&ambient), 16);
        assert!(!det.feed(&animated(0, false)));
        assert!(det.feed(&animated(1, false)), "known animation is settled at once");
        assert!(!det.feed(&animated(2, true)), "a menu appearing is not settled");
        assert!(det.feed(&animated(3, true)));
    }
}
