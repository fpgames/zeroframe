//! Screenshots and checks for the review that decides whether a run passed.
//!
//! Many expectations are about a moment that is over by the time the agent says `done` ("the
//! training screen opened, then closing it returned to the menu"). The reviewer therefore sees the
//! screens of the run in time order, numbered, next to the current one, and has to cite the
//! screenshot that proves each check. It is told only what the engine measured: the step each
//! screenshot comes from and how much of the picture changed, never the tester's checkpoint names
//! or claims.

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{ImageFormat, Rgb, RgbImage};
use serde::{Deserialize, Serialize};
use zeroframe_core::{AmbientModel, CapturedFrame, LumaGrid, MotionMask, change_score};
use zeroframe_dsl::Action;

use crate::executor::ActionOutcome;

/// Most screenshots one review usually looks at, the current screen included.
pub const MAX_REVIEW_FRAMES: usize = 9;
/// Most when the run went through more distinct screens or states than that fit: then every one is
/// shown, the screenshots smaller.
pub const MAX_REVIEW_FRAMES_WIDE: usize = 12;
/// The same for a review that gets its screenshots on several images.
pub const MAX_REVIEW_FRAMES_PAGED: usize = 20;
/// Screenshots that differ by less than this share of the picture show the same but for a detail:
/// the second one waits until everything else has its place.
const NEAR_SHARE: f32 = 0.02;
/// Cells of the 256x160 grid that must differ, beyond the screen's own animation, for two
/// screenshots to count as different pictures. Low enough that a few typed characters count.
pub const SAME_PICTURE_CELLS: usize = 16;
/// The same for a screenshot taken right after typing, where a character or two may be all that
/// changed: more than a blinking text cursor.
pub const TYPED_TEXT_CELLS: usize = 6;
/// A change over this share of the picture starts a new stage of the run (another page or screen).
const NEW_STAGE_SHARE: f32 = 0.2;
/// Within one screen, a change over this share of the picture is a new state of it (a seat filled,
/// a panel opened): its first screenshot is kept as well as its last.
const NEW_STATE_SHARE: f32 = 0.1;
/// Screenshots on one image when small text has to be readable.
const PAGE_SHOTS: usize = 4;
/// Input log lines the reviewer sees, in time order.
pub const REVIEW_LOG_LINES: usize = 100;
/// Of those, the first lines of the run (how it began, e.g. the login), kept however long it gets.
const REVIEW_LOG_HEAD: usize = 20;
/// The last different screens before the current one that are always shown: how the run came to its
/// end is often what is to be proven, also when those pages were shown before.
const LAST_SCREENS: usize = 3;

/// The input log lines the reviewer sees: all of them, or for a long run its first
/// `REVIEW_LOG_HEAD` lines and the latest, with how many were left out between.
pub fn review_log(lines: &[String]) -> Vec<String> {
    if lines.len() <= REVIEW_LOG_LINES {
        return lines.to_vec();
    }
    let tail = REVIEW_LOG_LINES - REVIEW_LOG_HEAD;
    let mut out = lines[..REVIEW_LOG_HEAD].to_vec();
    out.push(format!("... ({} more inputs) ...", lines.len() - REVIEW_LOG_LINES));
    out.extend_from_slice(&lines[lines.len() - tail..]);
    out
}

/// How the reviewer looks at a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewMode {
    /// One review of the run's screenshots.
    #[default]
    Standard,
    /// The reviewer first writes what each screenshot shows, then judges.
    Describe,
    /// As `describe`; then each check it passed is looked at again on its cited screenshots alone,
    /// shown larger, and has to be confirmed there.
    CloseLook,
}

impl ReviewMode {
    /// The mode when none was explicitly requested. Describing each screenshot before judging
    /// keeps verdicts honest across both single-model and separate-reviewer runs with zero extra
    /// round-trips.
    pub fn default_for(_separate_reviewer: bool) -> Self {
        Self::Describe
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Describe => "describe",
            Self::CloseLook => "close_look",
        }
    }

    pub fn describes(self) -> bool {
        self != Self::Standard
    }

    /// Most screenshots a review of this kind looks at.
    pub fn max_shots(self) -> usize {
        if self.describes() { MAX_REVIEW_FRAMES_PAGED } else { MAX_REVIEW_FRAMES_WIDE }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "standard" | "标准" => Some(Self::Standard),
            "describe" | "描述" | "先描述" => Some(Self::Describe),
            "close_look" | "closelook" | "细看" | "复看" => Some(Self::CloseLook),
            _ => None,
        }
    }
}

#[derive(Clone)]
struct Keyframe {
    first_step: u32,
    last_step: u32,
    jpeg: Vec<u8>,
    luma: LumaGrid,
    /// The screen's own animation, learned while it was on show.
    mask: Option<Idle>,
    /// Checkpoints taken on this picture. For the human report only: the reviewer never sees them.
    checkpoints: Vec<String>,
    /// Taken right after typing, before the step's next input.
    typed: bool,
}

/// What a screen was seen doing by itself.
#[derive(Clone)]
pub(crate) struct Idle {
    /// Everything that moved while no input was sent.
    all: MotionMask,
    /// Only what moved again and again. A page that came up while the screen was watched (a login
    /// going through while the tester waits) moved once: it is in `all`, not in here.
    steady: MotionMask,
}

/// Frame pairs that must have been seen before "moved only once" can be told from animation.
const STEADY_PAIRS: u32 = 6;

impl Idle {
    fn union(&mut self, other: &Idle) {
        self.all.union(&other.all);
        self.steady.union(&other.steady);
    }
}

pub(crate) fn mask_of(ambient: Option<&AmbientModel>) -> Option<Idle> {
    let ambient = ambient.filter(|a| a.is_ready())?;
    let all = ambient.mask()?;
    let steady = ambient.repeating_mask().filter(|_| ambient.pairs() >= STEADY_PAIRS).unwrap_or_else(|| all.clone());
    Some(Idle { all, steady })
}

/// Cells that differ between two screens, ignoring what either was seen animating. What moved only
/// once while being watched is ignored too, unless a good part of the picture is different. Where
/// most of the picture keeps moving (a fight with a moving camera), nothing is ignored if a good
/// part differs: the moments of a fight are not one and the same picture.
pub(crate) fn changed_cells(a: &LumaGrid, a_idle: Option<&Idle>, b: &LumaGrid, b_idle: Option<&Idle>) -> usize {
    let ignored = |of: fn(&Idle) -> &MotionMask| {
        let mut mask = MotionMask::for_grid(b);
        for idle in [a_idle, b_idle].into_iter().flatten() {
            mask.union(of(idle));
        }
        mask
    };
    if ignored(|i| &i.steady).hides_most() {
        let whole = change_score(a, b, &MotionMask::for_grid(b)).outside;
        if share(whole, b) >= NEW_STATE_SHARE {
            return whole;
        }
    }
    let outside = |of: fn(&Idle) -> &MotionMask| change_score(a, b, &ignored(of)).outside;
    let steady = outside(|i| &i.steady);
    if share(steady, b) >= NEW_STATE_SHARE { steady } else { outside(|i| &i.all) }
}

/// Whether `now` plainly shows another screen than `shown`: a good part of the picture is different,
/// beyond what keeps moving by itself and beyond what still moves from `now` to `next`.
pub(crate) fn is_another_screen(shown: &LumaGrid, now: &LumaGrid, next: &LumaGrid, ambient: Option<&AmbientModel>) -> bool {
    let steady = ambient.filter(|a| a.pairs() >= STEADY_PAIRS).and_then(AmbientModel::repeating_mask);
    let mask = steady.unwrap_or_else(|| MotionMask::for_grid(now));
    let changed = |a, b| share(change_score(a, b, &mask).outside, now);
    changed(shown, now) - changed(now, next) >= NEW_STATE_SHARE
}

/// Cells that must differ for two screenshots to count as different pictures.
fn picture_cells(typed: bool) -> usize {
    if typed { TYPED_TEXT_CELLS } else { SAME_PICTURE_CELLS }
}

fn share(cells: usize, grid: &LumaGrid) -> f32 {
    cells as f32 / grid.samples.len().max(1) as f32
}

impl Keyframe {
    fn label(&self) -> String {
        let steps = step_label(self.first_step, self.last_step);
        match self.typed {
            false => steps,
            true if self.first_step == self.last_step => format!("{steps}, right after typing"),
            true => format!("{steps}, first seen right after typing"),
        }
    }

    fn detail(&self) -> String {
        with_checkpoints(self.label(), &self.checkpoints)
    }
}

fn step_label(first: u32, last: u32) -> String {
    if first == last {
        format!("step {first}")
    } else {
        format!("steps {first}-{last}")
    }
}

fn with_checkpoints(mut label: String, names: &[String]) -> String {
    if !names.is_empty() {
        let quoted: Vec<String> = names.iter().map(|n| format!("\"{n}\"")).collect();
        label.push_str(&format!(" (checkpoint {})", quoted.join(", ")));
    }
    label
}

/// Screens worth showing the reviewer, in the order they happened. A screen that looks like the
/// one before it is merged into it, whether it was observed or a checkpoint.
#[derive(Clone, Default)]
pub struct KeyframeLog {
    frames: Vec<Keyframe>,
    /// How many of them there were each time a review sent the tester back.
    sent_back: Vec<usize>,
}

/// The image sent to the reviewer and what the engine knows about each numbered screenshot in it.
#[derive(Debug, Clone)]
pub struct ReviewImage {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// What the reviewer is told about screenshot `#i+1`: its step, nothing the tester wrote.
    pub labels: Vec<String>,
    /// The same with the tester's checkpoint names, for the report.
    pub details: Vec<String>,
    /// Share of the picture that differs from the screenshot before it (`None` for the first).
    pub changed: Vec<Option<f32>>,
    /// `same[a * n + b]`: screenshots `#a+1` and `#b+1` are the same picture.
    same: Vec<bool>,
    /// `similar[a * n + b]`: screenshots `#a+1` and `#b+1` show the same screen (the same page,
    /// perhaps with small changes), so the reviewer cannot tell them apart by what screen it is.
    similar: Vec<bool>,
    /// Taken right after typing.
    typed: Vec<bool>,
    /// Each screenshot on its own, for a closer look.
    tiles: Vec<Vec<u8>>,
    tile_aspect: f64,
    tile_width: u32,
}

impl ReviewImage {
    /// Screenshots known only by their labels, all different pictures.
    pub fn described(labels: Vec<String>) -> Self {
        let n = labels.len();
        Self {
            jpeg: Vec::new(),
            width: 0,
            height: 0,
            details: labels.clone(),
            changed: (0..n).map(|i| (i > 0).then_some(1.0)).collect(),
            same: (0..n * n).map(|k| k / n == k % n).collect(),
            similar: (0..n * n).map(|k| k / n == k % n).collect(),
            typed: vec![false; n],
            tiles: Vec::new(),
            tile_aspect: 9.0 / 16.0,
            tile_width: 1280,
            labels,
        }
    }

    /// What the reviewer gets to see: all screenshots in one image for a quick `standard` review,
    /// else spread over several, so that small text can be read.
    pub fn pages(&self, mode: ReviewMode) -> Vec<(Vec<u8>, u32, u32)> {
        let all: Vec<usize> = (1..=self.tiles.len()).collect();
        let pages: Option<Vec<_>> = (mode.describes() && all.len() > PAGE_SHOTS)
            .then(|| all.chunks(PAGE_SHOTS).map(|shots| self.close_sheet(shots)).collect())
            .flatten();
        pages.unwrap_or_else(|| vec![(self.jpeg.clone(), self.width, self.height)])
    }

    /// Only the screenshots `shots` (numbered from 1), larger, each badge keeping its number in the
    /// run: `(jpeg, width, height)`. `None` when a screenshot is not available.
    pub fn close_sheet(&self, shots: &[usize]) -> Option<(Vec<u8>, u32, u32)> {
        let tiles: Vec<&[u8]> = shots
            .iter()
            .map(|&k| self.tiles.get(k.wrapping_sub(1)).map(Vec::as_slice))
            .collect::<Option<_>>()?;
        let numbers: Vec<u32> = shots.iter().map(|&k| k as u32).collect();
        contact_sheet(&tiles, &numbers, self.tile_aspect, self.tile_width)
    }

    /// Like [`described`](Self::described), with the given pairs (numbered from 1) known to be
    /// the same picture.
    #[doc(hidden)]
    pub fn described_with_same(labels: Vec<String>, pairs: &[(usize, usize)]) -> Self {
        let mut img = Self::described(labels);
        let n = img.len();
        for &(a, b) in pairs {
            if a >= 1 && b >= 1 && a <= n && b <= n {
                for k in [(a - 1) * n + (b - 1), (b - 1) * n + (a - 1)] {
                    img.same[k] = true;
                    img.similar[k] = true;
                }
            }
        }
        img
    }

    #[doc(hidden)]
    pub fn described_with_same_screen(labels: Vec<String>, pairs: &[(usize, usize)]) -> Self {
        let mut img = Self::described(labels);
        let n = img.len();
        for &(a, b) in pairs {
            if a >= 1 && b >= 1 && a <= n && b <= n {
                img.similar[(a - 1) * n + (b - 1)] = true;
                img.similar[(b - 1) * n + (a - 1)] = true;
            }
        }
        img
    }

    pub fn len(&self) -> usize {
        self.labels.len()
    }

    pub fn is_empty(&self) -> bool {
        self.labels.is_empty()
    }

    /// Whether screenshots `#a` and `#b` (numbered from 1) show the same picture.
    pub fn same_picture(&self, a: usize, b: usize) -> bool {
        let n = self.len();
        a >= 1 && b >= 1 && a <= n && b <= n && self.same.get((a - 1) * n + (b - 1)).copied().unwrap_or(false)
    }

    /// Whether screenshots `#a` and `#b` (numbered from 1) show the same screen, as when a page is
    /// left and returned to.
    pub fn same_screen(&self, a: usize, b: usize) -> bool {
        let n = self.len();
        a >= 1 && b >= 1 && a <= n && b <= n && self.similar.get((a - 1) * n + (b - 1)).copied().unwrap_or(false)
    }

    /// One line per screenshot for the reviewer: its step and how much it differs from the one
    /// before it, as measured by the engine.
    pub fn shot_lines(&self) -> Vec<String> {
        (0..self.len())
            .map(|i| {
                let mut line = format!("#{} {}", i + 1, self.labels[i]);
                if let Some(share) = self.changed.get(i).copied().flatten() {
                    if self.same_picture(i, i + 1) {
                        line.push_str(&format!(": same picture as #{i}"));
                    } else if share < 0.01 && self.typed.get(i) == Some(&true) {
                        line.push_str(&format!(": {:.2}% of the picture differs from #{i} (text was typed in between)", share * 100.0));
                    } else if share < 0.01 {
                        line.push_str(&format!(": {:.1}% of the picture differs from #{i} (almost the same)", share * 100.0));
                    } else {
                        line.push_str(&format!(": {:.0}% of the picture differs from #{i}", share * 100.0));
                    }
                }
                line
            })
            .collect()
    }

    fn measured(&mut self, shots: &[(&LumaGrid, Option<&Idle>)]) {
        let n = shots.len();
        let cells = |a: usize, b: usize| changed_cells(shots[a].0, shots[a].1, shots[b].0, shots[b].1);
        self.changed = (0..n).map(|i| (i > 0).then(|| share(cells(i - 1, i), shots[i].0))).collect();
        let pairs: Vec<Option<usize>> = (0..n * n)
            .map(|k| {
                let (a, b) = (k / n, k % n);
                (a != b).then(|| cells(a.min(b), a.max(b)))
            })
            .collect();
        self.same = (0..n * n)
            .map(|k| pairs[k].is_none_or(|c| c < picture_cells(self.typed[k / n] || self.typed[k % n])))
            .collect();
        self.similar = (0..n * n)
            .map(|k| pairs[k].is_none_or(|c| share(c, shots[k % n].0) < NEW_STAGE_SHARE))
            .collect();
    }
}

impl KeyframeLog {
    /// The screen the agent saw at the start of `step`.
    pub fn observed(&mut self, step: u32, frame: &CapturedFrame, ambient: Option<&AmbientModel>) {
        self.add(step, frame, None, false, ambient);
    }

    /// The screen right after text was typed, kept when another input follows in the same step.
    pub fn typed(&mut self, step: u32, frame: &CapturedFrame, ambient: Option<&AmbientModel>) {
        self.add(step, frame, None, true, ambient);
    }

    /// A checkpoint screenshot. `name` goes to the report only: it is the tester's own words.
    pub fn checkpoint(&mut self, step: u32, name: &str, frame: &CapturedFrame, ambient: Option<&AmbientModel>) {
        self.add(step, frame, Some(name), false, ambient);
    }

    /// What the screen did by itself while the latest screen was on show (learned before the
    /// step's first input): ignored when comparing it with other screens.
    pub fn learned(&mut self, ambient: Option<&AmbientModel>) {
        if let (Some(last), Some(mask)) = (self.frames.last_mut(), mask_of(ambient)) {
            match last.mask.as_mut() {
                Some(m) => m.union(&mask),
                None => last.mask = Some(mask),
            }
        }
    }

    fn add(&mut self, step: u32, frame: &CapturedFrame, name: Option<&str>, typed: bool, ambient: Option<&AmbientModel>) {
        let now_mask = mask_of(ambient);
        if let Some(last) = self.frames.last_mut() {
            let mut known = last.mask.clone();
            if let (Some(k), Some(n)) = (known.as_mut(), now_mask.as_ref()) {
                k.union(n);
            } else if known.is_none() {
                known = now_mask.clone();
            }
            if changed_cells(&last.luma, known.as_ref(), &frame.luma, None) < picture_cells(typed || last.typed) {
                last.last_step = step;
                last.checkpoints.extend(name.map(str::to_string));
                return;
            }
        }
        self.frames.push(Keyframe {
            first_step: step,
            last_step: step,
            jpeg: frame.jpeg.clone(),
            luma: frame.luma.clone(),
            mask: None,
            checkpoints: name.map(str::to_string).into_iter().collect(),
            typed,
        });
    }

    /// A review did not confirm the run and the tester goes on. What it does over is evidence of its
    /// own, also on pages that were shown before.
    pub fn sent_back(&mut self) {
        self.sent_back.push(self.frames.len());
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// Of the first `end` screens at most `max - 1`, back in time order. What came after a review last
    /// sent the tester back is chosen by itself and has more than half of the places; what came
    /// before keeps the others, for often only the last step had to be done over.
    fn pick(&self, end: usize, now: (&LumaGrid, Option<&Idle>), max: usize) -> Vec<usize> {
        let most = max - 1;
        let Some(&redo) = self.sent_back.iter().rev().find(|&&n| n > 0 && n < end) else {
            return self.pick_from(0, end, now, most);
        };
        let later = self.pick_from(redo, end, now, most - redo.min(most * 2 / 5));
        let mut keep = self.pick_from(0, redo, now, most - later.len());
        keep.extend(later);
        keep
    }

    /// Of the screens from `from` to `end`, back in time order: the first screen; the last few
    /// different ones ([`LAST_SCREENS`]), shown before or not; the tester's checkpoints,
    /// the latest first (what was done over after a review sent it back is what counts now); one of
    /// every distinct screen of the run (a page left and returned to is one screen), those on show
    /// longest first, then the latest; latest first, the first state of a screen that changed state
    /// notably while on show, what was typed on it, and any other screen that
    /// differs notably from all of those and from `now` (the same page with other content, as on a
    /// revisit, or a dialog on it); then how each stage ended and began and other screens spread over the run. One that
    /// hardly differs from a screenshot already kept comes after all others.
    /// `most` of them if that many are needed, else fewer.
    fn pick_from(&self, from: usize, end: usize, now: (&LumaGrid, Option<&Idle>), most: usize) -> Vec<usize> {
        // Where the screenshots are spread over several images there is room for more to begin with.
        let least = if most >= MAX_REVIEW_FRAMES_WIDE { MAX_REVIEW_FRAMES_WIDE - 1 } else { MAX_REVIEW_FRAMES - 1 }.min(most);
        if end - from <= least {
            return (from..end).collect();
        }
        let differs = |a: usize, b: usize| {
            let (a, b) = (&self.frames[a], &self.frames[b]);
            share(changed_cells(&a.luma, a.mask.as_ref(), &b.luma, b.mask.as_ref()), &b.luma)
        };
        let other_screen = |a: usize, b: usize| differs(a, b) >= NEW_STAGE_SHARE;
        let mut stages: Vec<(usize, usize)> = Vec::new();
        let mut start = from;
        for i in from + 1..end {
            if other_screen(start, i) {
                stages.push((start, i - 1));
                start = i;
            }
        }
        stages.push((start, end - 1));
        let lasts: Vec<usize> = stages.iter().map(|s| s.1).collect();
        let firsts: Vec<usize> = stages.iter().map(|s| s.0).collect();
        // Stages showing the same screen again, grouped; each screen shown by how its first visit
        // ended.
        let mut screens: Vec<Vec<usize>> = Vec::new();
        for (si, &(_, last)) in stages.iter().enumerate() {
            match screens.iter_mut().find(|g| !other_screen(stages[g[0]].1, last)) {
                Some(g) => g.push(si),
                None => screens.push(vec![si]),
            }
        }
        let on_show = |g: &[usize]| -> u32 {
            g.iter()
                .map(|&si| {
                    let (a, b) = stages[si];
                    self.frames[b].last_step.saturating_sub(self.frames[a].first_step) + 1
                })
                .sum()
        };
        let mut order: Vec<usize> = (0..screens.len()).collect();
        order.sort_by_key(|&g| (std::cmp::Reverse(on_show(&screens[g])), std::cmp::Reverse(g)));
        let one_each: Vec<usize> = order.into_iter().map(|g| stages[screens[g][0]].1).collect();
        let states: Vec<usize> = stages
            .iter()
            .filter(|&&(a, b)| a != b && differs(a, b) >= NEW_STATE_SHARE)
            .map(|s| s.0)
            .collect();
        let mut needed: Vec<usize> = Vec::new();
        for i in std::iter::once(from).chain(one_each.iter().copied()).chain(states.iter().copied()) {
            if !needed.contains(&i) {
                needed.push(i);
            }
        }
        let one_per_screen = needed.len();
        // Content none of those show: a stage's end or start, then any other screen, unlike every
        // screenshot kept so far.
        let unlike_now = |i: usize| {
            let f = &self.frames[i];
            share(changed_cells(now.0, now.1, &f.luma, f.mask.as_ref()), &f.luma) >= NEW_STATE_SHARE
        };
        let mut unseen: Vec<usize> = Vec::new();
        for i in stages.iter().flat_map(|&(a, b)| [b, a]).chain(from..end) {
            if !needed.contains(&i) && unlike_now(i) && needed.iter().all(|&k| differs(k, i) >= NEW_STATE_SHARE) {
                needed.push(i);
                unseen.push(i);
            }
        }
        // What was typed last on each screen, however little of the picture it changed.
        for &(a, b) in &stages {
            if let Some(i) = (a..=b).rev().find(|&i| self.frames[i].typed)
                && !needed.contains(&i)
            {
                needed.push(i);
            }
        }
        // How it came to its end.
        let mut closing: Vec<usize> = Vec::new();
        for i in (from + 1..end).rev() {
            if closing.len() == LAST_SCREENS.min(most / 3) {
                break;
            }
            if unlike_now(i) || !closing.is_empty() {
                let next = closing.last().copied();
                if next.is_none_or(|n| differs(i, n) >= NEW_STATE_SHARE) {
                    closing.push(i);
                }
            }
        }
        let near = |keep: &[usize], i: usize| {
            !self.frames[i].typed && keep.iter().any(|&k| differs(k.min(i), k.max(i)) < NEAR_SHARE)
        };
        // Checkpoints that show something of their own.
        let mut marked: Vec<usize> = Vec::new();
        for i in (from + 1..end).rev().filter(|&i| !self.frames[i].checkpoints.is_empty()) {
            if !near(&[from], i) && !near(&marked, i) {
                marked.push(i);
            }
        }
        let mut all_wanted = needed.clone();
        all_wanted.extend(marked.iter().chain(&closing));
        all_wanted.sort_unstable();
        all_wanted.dedup();
        let wanted = all_wanted.len();
        let room = wanted.clamp(least, most);
        if end - from <= room {
            return (from..end).collect();
        }
        // Beyond one per screen, other states and contents of a screen, latest first: the run's
        // early screens (login, start, lobby) already have theirs, and what the case is about
        // tends to come later.
        let mut extras: Vec<usize> = needed.iter().skip(one_per_screen).copied().chain(unseen).collect();
        extras.sort_unstable_by(|a, b| b.cmp(a));
        extras.dedup();
        let checkpoints: Vec<usize> = (from..end).filter(|&i| !self.frames[i].checkpoints.is_empty()).collect();
        let all: Vec<usize> = (from..end).collect();
        // The other screens keep a place too, however many checkpoints there are.
        marked.truncate(room * 3 / 5);
        let order: Vec<usize> = marked
            .into_iter()
            .chain(one_each)
            .chain(extras)
            .chain(spread(&lasts, room.saturating_sub(1)))
            .chain(firsts)
            .chain(spread(&checkpoints, room))
            .chain(spread(&all, room))
            .chain(all.iter().copied())
            .collect();
        let mut keep: Vec<usize> = std::iter::once(from).chain(closing).collect();
        for alike in [false, true] {
            for &i in &order {
                if keep.len() < room && !keep.contains(&i) && (alike || !near(&keep, i)) {
                    keep.push(i);
                }
            }
        }
        keep.sort_unstable();
        keep
    }

    /// One image for the reviewer: the earlier screens and `now` (always last) as numbered tiles in
    /// time order. With no earlier screens, `now` is sent as it is.
    pub fn review_image(&self, now: &CapturedFrame, ambient: Option<&AmbientModel>) -> ReviewImage {
        self.review_image_up_to(now, ambient, MAX_REVIEW_FRAMES_WIDE)
    }

    /// [`review_image`](Self::review_image) with at most `max` screenshots.
    pub fn review_image_up_to(&self, now: &CapturedFrame, ambient: Option<&AmbientModel>, max: usize) -> ReviewImage {
        // The latest screen may still be on show: then it is the current one.
        let now_mask = mask_of(ambient);
        let mut end = self.frames.len();
        let mut now_label = "now".to_string();
        let mut now_detail = now_label.clone();
        if let Some(last) = self.frames.last()
            && changed_cells(&last.luma, last.mask.as_ref(), &now.luma, now_mask.as_ref()) < picture_cells(last.typed)
        {
            end -= 1;
            now_label = format!("now (same picture since step {})", last.first_step);
            now_detail = with_checkpoints(now_label.clone(), &last.checkpoints);
        }
        let earlier: Vec<&Keyframe> =
            self.pick(end, (&now.luma, now_mask.as_ref()), max).into_iter().map(|i| &self.frames[i]).collect();
        let mut labels: Vec<String> = earlier.iter().map(|k| k.label()).collect();
        let mut details: Vec<String> = earlier.iter().map(|k| k.detail()).collect();
        let mut typed: Vec<bool> = earlier.iter().map(|k| k.typed).collect();
        typed.push(false);
        labels.push(now_label.clone());
        details.push(now_detail.clone());
        let mut measures: Vec<(&LumaGrid, Option<&Idle>)> =
            earlier.iter().map(|k| (&k.luma, k.mask.as_ref())).collect();
        measures.push((&now.luma, now_mask.as_ref()));

        let alone = |label: String, detail: String| {
            let mut img = ReviewImage::described(vec![label]);
            img.details = vec![detail];
            img.jpeg = now.jpeg.clone();
            img.width = now.width;
            img.height = now.height;
            img.tiles = vec![now.jpeg.clone()];
            img.tile_aspect = now.height.max(1) as f64 / now.width.max(1) as f64;
            img.tile_width = now.width;
            img
        };
        if earlier.is_empty() {
            return alone(now_label, now_detail);
        }
        let mut tiles: Vec<&[u8]> = earlier.iter().map(|k| k.jpeg.as_slice()).collect();
        tiles.push(&now.jpeg);
        let aspect = now.height.max(1) as f64 / now.width.max(1) as f64;
        let numbers: Vec<u32> = (1..=tiles.len() as u32).collect();
        match contact_sheet(&tiles, &numbers, aspect, now.width) {
            Some((jpeg, width, height)) => {
                let mut img = ReviewImage {
                    jpeg,
                    width,
                    height,
                    labels,
                    details,
                    changed: Vec::new(),
                    same: Vec::new(),
                    similar: Vec::new(),
                    typed,
                    tiles: tiles.iter().map(|t| t.to_vec()).collect(),
                    tile_aspect: aspect,
                    tile_width: now.width,
                };
                img.measured(&measures);
                img
            }
            None => alone(now_label, now_detail),
        }
    }
}

/// `k` of `items` spread evenly, the last always included (and the first when `k > 1`).
fn spread(items: &[usize], k: usize) -> Vec<usize> {
    if k == 0 || items.is_empty() {
        return Vec::new();
    }
    if items.len() <= k {
        return items.to_vec();
    }
    if k == 1 {
        return vec![items[items.len() - 1]];
    }
    (0..k).map(|j| items[j * (items.len() - 1) / (k - 1)]).collect()
}

/// What the reviewer checks, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckKind {
    /// Must hold for the run to count at all (e.g. the account it is logged in with).
    Precondition,
    /// A step of the case, checked in order: `n` of `of`.
    Step { n: usize, of: usize },
    /// An expected outcome.
    Expected,
}

impl CheckKind {
    pub fn name(&self) -> String {
        match self {
            Self::Precondition => "precondition".into(),
            Self::Step { n, of } => format!("step {n}/{of}"),
            Self::Expected => "expected".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckItem {
    pub kind: CheckKind,
    pub text: String,
}

/// Preconditions, then the steps in order, then the expected outcomes; the task itself when no
/// outcome is listed.
pub fn checklist(task: &str, preconditions: &[String], steps: &[String], expectations: &[String]) -> Vec<CheckItem> {
    let clean = |list: &[String]| -> Vec<String> {
        list.iter().map(|e| e.trim().to_string()).filter(|e| !e.is_empty()).collect()
    };
    let steps = clean(steps);
    let mut expected = clean(expectations);
    if expected.is_empty() {
        expected.push(format!("The task is complete: {}", task.trim()));
    }
    let mut items: Vec<CheckItem> = clean(preconditions)
        .into_iter()
        .map(|text| CheckItem { kind: CheckKind::Precondition, text })
        .collect();
    let of = steps.len();
    items.extend(
        steps
            .into_iter()
            .enumerate()
            .map(|(i, text)| CheckItem { kind: CheckKind::Step { n: i + 1, of }, text }),
    );
    items.extend(expected.into_iter().map(|text| CheckItem { kind: CheckKind::Expected, text }));
    items
}

/// The engine's record of one action for the reviewer: what was sent and what the engine measured.
/// Actions that only carry the tester's own words (checkpoint names, assert, say, done, fail) and
/// inspection are left out.
pub fn input_log_line(step: u32, action: &Action, outcome: &ActionOutcome) -> Option<String> {
    input_log_text(step, action, &outcome.history_line())
}

/// [`input_log_line`] from an action and its result line (`click 500 500 -> ok`).
pub fn input_log_text(step: u32, action: &Action, result_line: &str) -> Option<String> {
    match action {
        Action::Checkpoint { .. }
        | Action::Assert { .. }
        | Action::Say { .. }
        | Action::Done { .. }
        | Action::Fail { .. }
        | Action::Inspect { .. } => None,
        _ => Some(format!("step {step}: {result_line}")),
    }
}

const GAP: u32 = 6;

/// Lay out JPEG screenshots in a grid, badge each with its number in `numbers`, and stay within
/// the vision patch budget (about 1.2 MP, long edge <= 1568 px). Tiles are never wider than
/// `max_tile_w`, the screenshots' own width.
fn contact_sheet(tiles: &[&[u8]], numbers: &[u32], aspect: f64, max_tile_w: u32) -> Option<(Vec<u8>, u32, u32)> {
    let n = tiles.len() as u32;
    // As many columns as show the screenshots largest.
    let (cols, tile_w, tile_h) = (1..=n.max(1))
        .filter_map(|cols| {
            let rows = n.div_ceil(cols);
            let budget = 1568.0 * 784.0;
            let tallest = (1568.0 - (GAP * (rows + 1)) as f64) / rows as f64;
            let width = (budget * cols as f64 / (rows as f64 * aspect)).sqrt().min(1568.0);
            let tile_w = ((width as u32).saturating_sub(GAP * (cols + 1)) / cols)
                .min((tallest / aspect) as u32)
                .clamp(64, max_tile_w.max(64));
            let tile_h = ((tile_w as f64 * aspect).round() as u32).max(36);
            let fits = tile_w * cols + GAP * (cols + 1) <= 1568 && tile_h * rows + GAP * (rows + 1) <= 1568;
            fits.then_some((cols, tile_w, tile_h))
        })
        .max_by_key(|&(cols, tile_w, _)| (tile_w, cols))?;
    let rows = n.div_ceil(cols);
    let sheet_w = tile_w * cols + GAP * (cols + 1);
    let sheet_h = tile_h * rows + GAP * (rows + 1);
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
        let number = numbers.get(i).copied().unwrap_or(i as u32 + 1);
        draw_number(&mut sheet, x0, y0, (tile_w / 70).clamp(3, 8), number);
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

    fn frame_from(img: RgbImage) -> CapturedFrame {
        let (w, h) = (img.width(), img.height());
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 80)
            .encode(img.as_raw(), w, h, image::ExtendedColorType::Rgb8)
            .unwrap();
        CapturedFrame {
            seq: 0,
            timestamp_ms: 0,
            width: w,
            height: h,
            jpeg,
            luma: LumaGrid::from_rgb(img.as_raw(), w, h),
            mapping: CaptureMapping::full_display(Rect::new(0.0, 0.0, w as f64, h as f64), w, h, w, h, 1.0),
            dirty_rect: None,
            window: None,
        }
    }

    fn frame(shade: u8) -> CapturedFrame {
        frame_from(RgbImage::from_pixel(640, 384, Rgb([shade, shade, shade])))
    }

    /// `shade` everywhere, with a bright box covering `share` of the width at the top.
    fn frame_with_box(shade: u8, share: f32) -> CapturedFrame {
        let mut img = RgbImage::from_pixel(640, 384, Rgb([shade, shade, shade]));
        for y in 0..40 {
            for x in 0..(640.0 * share) as u32 {
                img.put_pixel(x, y, Rgb([255, 255, 255]));
            }
        }
        frame_from(img)
    }

    #[test]
    fn earlier_screens_come_first_in_time_order_and_repeats_merge() {
        let mut log = KeyframeLog::default();
        log.observed(1, &frame(20), None);
        log.observed(2, &frame(20), None); // nothing new
        log.checkpoint(2, "loaded", &frame(20), None); // nor here
        log.checkpoint(3, "training_open", &frame(120), None);
        log.observed(4, &frame(200), None);
        let img = log.review_image(&frame(90), None);
        assert_eq!(img.labels, vec!["steps 1-2", "step 3", "step 4", "now"]);
        // The tester's names never reach the reviewer, only the report.
        assert!(img.shot_lines().iter().all(|l| !l.contains("loaded") && !l.contains("training")));
        assert_eq!(img.details[0], "steps 1-2 (checkpoint \"loaded\")");
        assert_eq!(img.details[1], "step 3 (checkpoint \"training_open\")");
        assert!(img.shot_lines()[1].contains("100% of the picture differs from #1"), "{:?}", img.shot_lines());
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
    fn small_changes_are_measured_and_identical_screens_are_known() {
        let mut log = KeyframeLog::default();
        log.observed(1, &frame(60), None);
        log.observed(2, &frame_with_box(60, 0.05), None); // a few typed characters
        log.observed(3, &frame(60), None); // back to the first picture
        let img = log.review_image(&frame(200), None);
        assert_eq!(img.labels, vec!["step 1", "step 2", "step 3", "now"]);
        let lines = img.shot_lines();
        assert!(lines[1].contains("(almost the same)"), "{lines:?}");
        assert!(img.same_picture(1, 3) && !img.same_picture(1, 2) && !img.same_picture(3, 4));
        assert!(img.same_picture(2, 2));
    }

    /// `shade` with a bright box `cells` cells wide and one high, like a character or two of text.
    fn frame_with_text(shade: u8, cells: u32) -> CapturedFrame {
        let mut f = frame(shade);
        for i in 0..cells as usize {
            f.luma.samples[i] = 255;
        }
        f
    }

    #[test]
    fn a_careful_review_gets_its_screenshots_large_enough_to_read() {
        let mut log = KeyframeLog::default();
        for i in 1..=11u32 {
            log.observed(i, &frame((i * 20) as u8), None);
        }
        let img = log.review_image(&frame(240), None);
        assert_eq!(img.len(), 12);
        assert_eq!(img.pages(ReviewMode::Standard), vec![(img.jpeg.clone(), img.width, img.height)]);
        let pages = img.pages(ReviewMode::Describe);
        assert_eq!(pages.len(), 3);
        for (k, page) in pages.iter().enumerate() {
            // Two by two, each badge keeping its screenshot's number.
            assert_eq!(Some(page), img.close_sheet(&[4 * k + 1, 4 * k + 2, 4 * k + 3, 4 * k + 4]).as_ref());
            assert!(page.1 <= 1568 && page.2 <= 1568 && page.1 / 2 > img.width / 4 * 3 / 2, "{}x{}", page.1, page.2);
        }
        // Few screenshots are large enough already.
        let mut log = KeyframeLog::default();
        log.observed(1, &frame(60), None);
        assert_eq!(log.review_image(&frame(200), None).pages(ReviewMode::Describe).len(), 1);
    }

    #[test]
    fn typed_text_is_its_own_screenshot_however_small() {
        let mut log = KeyframeLog::default();
        log.observed(1, &frame(60), None);
        log.typed(1, &frame_with_text(60, 8), None);
        log.observed(2, &frame(60), None); // the page took it back
        let img = log.review_image(&frame(200), None);
        assert_eq!(img.labels, vec!["step 1", "step 1, right after typing", "step 2", "now"]);
        assert!(!img.same_picture(1, 2) && !img.same_picture(2, 3) && img.same_picture(1, 3));
        let lines = img.shot_lines();
        assert!(lines[1].ends_with("0.02% of the picture differs from #1 (text was typed in between)"), "{lines:?}");

        // A text cursor blinking is not text, and the same change seen without typing is noise.
        let mut log = KeyframeLog::default();
        log.observed(1, &frame(60), None);
        log.typed(1, &frame_with_text(60, 3), None);
        log.observed(2, &frame_with_text(60, 8), None);
        assert_eq!(log.len(), 1);

        // The click after it did nothing: the page stays as it was typed.
        let mut log = KeyframeLog::default();
        log.observed(1, &frame(60), None);
        log.typed(1, &frame_with_text(60, 8), None);
        log.observed(2, &frame_with_text(60, 8), None);
        let img = log.review_image(&frame(200), None);
        assert_eq!(img.labels, vec!["step 1", "steps 1-2, first seen right after typing", "now"]);
    }

    #[test]
    fn typed_text_is_kept_in_a_long_run() {
        // The account is typed on a login page that is left and later returned to, where other
        // text is typed; twelve more pages follow.
        let mut log = KeyframeLog::default();
        log.observed(1, &frame(10), None);
        log.observed(2, &frame(30), None);
        log.observed(3, &frame(10), None);
        log.typed(3, &frame_with_text(10, 8), None);
        for step in 4..=15u32 {
            log.observed(step, &frame(30 + step as u8 * 12), None);
        }
        let img = log.review_image(&frame(250), None);
        assert!(img.labels.len() <= MAX_REVIEW_FRAMES_WIDE);
        assert!(img.labels.iter().any(|l| l == "step 3, right after typing"), "{:?}", img.labels);
    }

    #[test]
    fn a_pages_own_idle_animation_does_not_make_it_a_new_screenshot() {
        // A select page whose character idles (the box at the top flickers), then the same page again.
        let idle = |on: bool| frame_with_box(60, if on { 0.3 } else { 0.0 });
        let mut ambient = zeroframe_core::AmbientModel::default();
        for i in 0..4 {
            ambient.learn(&idle(i % 2 == 0).luma);
        }
        let mut log = KeyframeLog::default();
        log.observed(1, &idle(true), None);
        log.learned(Some(&ambient));
        log.observed(2, &idle(false), None);
        log.checkpoint(2, "still_select", &idle(true), None);
        assert_eq!(log.len(), 1, "idle animation alone is the same picture");
        // Without what the page was seen doing, the flicker would look like a change.
        let mut naive = KeyframeLog::default();
        naive.observed(1, &idle(true), None);
        naive.observed(2, &idle(false), None);
        assert_eq!(naive.len(), 2);
        // A real change (another page) is still a new screenshot.
        log.observed(3, &frame(200), None);
        assert_eq!(log.len(), 2);
        let img = log.review_image(&frame(200), None);
        assert_eq!(img.labels, vec!["steps 1-2", "now (same picture since step 3)"]);
    }

    /// A moment of a fight: the camera moves on with `t`, so all of the picture differs.
    fn fight(t: u32) -> CapturedFrame {
        let mut img = RgbImage::new(640, 384);
        for (x, y, p) in img.enumerate_pixels_mut() {
            let v = if ((x + t * 37) / 40 + (y + t * 23) / 40).is_multiple_of(2) { 40 } else { 200 };
            *p = Rgb([v, v, v]);
        }
        frame_from(img)
    }

    #[test]
    fn the_moments_of_a_fight_are_not_one_picture() {
        let mut ambient = AmbientModel::default();
        (0..12).for_each(|t| ambient.learn(&fight(t).luma));
        assert!(ambient.mask().unwrap().hides_most());
        let mut log = KeyframeLog::default();
        log.observed(1, &frame(10), None);
        for step in 2..30 {
            log.observed(step, &fight(100 + step), Some(&ambient));
            log.learned(Some(&ambient));
            if [9, 15, 21].contains(&step) {
                log.checkpoint(step, "hit", &fight(210 + step), Some(&ambient));
            }
        }
        // Back in the menu.
        let img = log.review_image(&frame(120), Some(&ambient));
        assert_eq!(img.labels.last().unwrap(), "now");
        assert!(img.len() > 8 && img.len() <= MAX_REVIEW_FRAMES_WIDE, "{:?}", img.labels);
        assert_eq!(img.details.iter().filter(|d| d.contains("hit")).count(), 3, "{:?}", img.details);
        assert!(!img.same_picture(3, 4));
    }

    #[test]
    fn checkpoints_have_their_place_however_often_the_run_was_sent_back() {
        // Two attempts that never leave the menus: pages that hardly differ, over and over.
        let mut log = KeyframeLog::default();
        let menu = |i: u32| if i.is_multiple_of(2) { frame_with_text(20, 20 + i) } else { frame_with_text(90, 20 + i) };
        (1..24).for_each(|step| log.observed(step, &menu(step), None));
        // A page shown before, opened again.
        log.observed(24, &menu(2), None);
        log.checkpoint(24, "list open", &frame(160), None);
        log.observed(25, &menu(1), None);
        // The fight, all of it within one step.
        let moments = ["moved right", "moved left", "attacked twice", "skill used"];
        for (i, name) in moments.iter().enumerate() {
            log.checkpoint(26, name, &fight(300 + i as u32), None);
        }
        (27..34).for_each(|step| log.observed(step, &menu(step), None));
        let img = log.review_image_up_to(&menu(40), None, ReviewMode::Describe.max_shots());
        assert!(img.len() <= MAX_REVIEW_FRAMES_PAGED, "{:?}", img.details);
        for name in moments.iter().chain(&["list open"]) {
            assert!(img.details.iter().any(|d| d.contains(name)), "{name} is missing: {:?}", img.details);
        }
        // In the order they were taken, the first screen still there.
        assert_eq!(img.labels[0], "step 1");
        let at = |name: &str| img.details.iter().position(|d| d.contains(name)).unwrap();
        assert!(moments.windows(2).all(|m| at(m[0]) < at(m[1])), "{:?}", img.details);
        // A quick review has less room; the fight is still what it shows.
        let quick = log.review_image(&menu(40), None);
        assert!(quick.len() <= MAX_REVIEW_FRAMES_WIDE);
        assert!(moments.iter().all(|m| quick.details.iter().any(|d| d.contains(m))), "{:?}", quick.details);
    }

    #[test]
    fn the_way_back_to_a_page_shown_before_is_shown() {
        // Menu, choice, then a fight of many different moments, and back the same way.
        let mut log = KeyframeLog::default();
        log.observed(1, &frame(20), None);
        log.observed(2, &frame(120), None);
        (3..30).for_each(|step| log.observed(step, &fight(step), None));
        log.observed(30, &frame(120), None);
        for mode in [ReviewMode::Standard, ReviewMode::Describe] {
            let img = log.review_image_up_to(&frame(20), None, mode.max_shots());
            assert_eq!(img.labels[img.len() - 2..], ["step 30", "now"], "{:?}", img.labels);
            assert!(img.labels.contains(&"step 1".to_string()) && img.labels.contains(&"step 29".to_string()), "{:?}", img.labels);
            assert!(img.len() <= mode.max_shots());
        }
    }

    #[test]
    fn what_is_done_over_is_shown_even_on_pages_seen_before() {
        let dialog = |shade| frame_with_band(shade, 0.15);
        let mut log = KeyframeLog::default();
        // First attempt: the page, the dialog on it, other pages.
        for (step, f) in [frame(20), dialog(20), frame(20), frame(90), frame(160), frame(20)].iter().enumerate() {
            log.observed(step as u32 + 1, f, None);
        }
        (7..16).for_each(|step| log.observed(step, &frame(if step % 2 == 0 { 20 } else { 90 }), None));
        log.sent_back();
        // Done over: the same pages and the same dialog, which covers little of the picture.
        for (step, f) in [frame(160), frame(20), dialog(20), frame(20), frame(90)].iter().enumerate() {
            log.observed(step as u32 + 16, f, None);
        }
        for mode in [ReviewMode::Standard, ReviewMode::Describe] {
            let img = log.review_image_up_to(&frame(20), None, mode.max_shots());
            assert!(img.len() <= mode.max_shots(), "{:?}", img.labels);
            for shown in ["step 1", "step 2", "step 16", "step 18"] {
                assert!(img.labels.iter().any(|l| l == shown), "{shown} is missing: {:?}", img.labels);
            }
        }
    }

    #[test]
    fn a_page_that_came_up_while_waiting_does_not_hide_the_screens_after_it() {
        // The tester waits for a login: while it thinks, the lobby comes up. That is not the
        // login page's animation.
        let mut ambient = AmbientModel::default();
        for i in 0..10 {
            ambient.learn(&frame(if i < 5 { 20 } else { 120 }).luma);
        }
        let mut log = KeyframeLog::default();
        log.observed(14, &frame(20), None);
        log.learned(Some(&ambient));
        for (step, shade) in [(15, 120), (16, 220), (17, 170)] {
            log.observed(step, &frame(shade), Some(&ambient));
        }
        let img = log.review_image(&frame(120), None);
        assert_eq!(img.labels, ["step 14", "step 15", "step 16", "step 17", "now"]);
        assert!(img.changed[1..].iter().all(|c| c.unwrap() > 0.9), "{:?}", img.changed);

        // Seen for too short a time, what moved once cannot be told from animation: ignored, unless
        // the picture is another one all over.
        let look = |shown: [CapturedFrame; 3]| {
            let mut brief = AmbientModel::default();
            shown.iter().for_each(|f| brief.learn(&f.luma));
            let mut log = KeyframeLog::default();
            log.observed(1, &shown[0], None);
            log.learned(Some(&brief));
            log.observed(2, &shown[2], None);
            log.len()
        };
        assert_eq!(look([frame(20), frame(20), frame_with_box(20, 0.9)]), 1);
        assert_eq!(look([frame(20), frame(20), frame(120)]), 2);
    }

    #[test]
    fn a_closer_look_keeps_the_screenshots_numbers() {
        let mut log = KeyframeLog::default();
        log.observed(1, &frame(20), None);
        log.observed(2, &frame(120), None);
        log.observed(3, &frame(220), None);
        let img = log.review_image(&frame(60), None);
        let (jpeg, w, h) = img.close_sheet(&[3]).unwrap();
        assert!(w <= 640 + 2 * GAP && h <= 1568, "{w}x{h}");
        let sheet = image::load_from_memory(&jpeg).unwrap().to_rgb8();
        assert_eq!((sheet.width(), sheet.height()), (w, h));
        let (_, w2, _) = img.close_sheet(&[2, 4]).unwrap();
        assert!(w2 > w, "two tiles side by side");
        assert!(img.close_sheet(&[9]).is_none());
        // Large screenshots are stacked, as wide as they fit, not squeezed side by side.
        let jpeg = |w, h| {
            let mut out = Vec::new();
            JpegEncoder::new_with_quality(&mut out, 80).encode_image(&RgbImage::new(w, h)).unwrap();
            out
        };
        let (wide, tall) = (jpeg(1280, 720), jpeg(484, 801));
        let (_, w, h) = contact_sheet(&[&wide, &wide], &[1, 2], 720.0 / 1280.0, 1280).unwrap();
        assert!(w > 1000 && h <= 1568, "{w}x{h}");
        let (_, w, h) = contact_sheet(&[&tall, &tall], &[1, 2], 801.0 / 484.0, 484).unwrap();
        assert!(w > 960 && h <= 1568, "{w}x{h}");
    }

    #[test]
    fn the_current_screen_absorbs_the_latest_identical_one() {
        let mut log = KeyframeLog::default();
        log.observed(1, &frame(20), None);
        log.checkpoint(3, "result", &frame(150), None);
        let img = log.review_image(&frame(150), None);
        assert_eq!(img.labels, vec!["step 1", "now (same picture since step 3)"]);
        assert_eq!(img.details[1], "now (same picture since step 3) (checkpoint \"result\")");
    }

    #[test]
    fn long_runs_keep_the_start_and_every_stage() {
        let mut log = KeyframeLog::default();
        // Stage A (login): steps 1-6, a box growing as text is typed. Stage B: steps 7-20, a page
        // that changes slightly every step, with a checkpoint every step.
        for step in 1..=6u32 {
            log.observed(step, &frame_with_box(30, step as f32 * 0.1), None);
        }
        for step in 7..=20u32 {
            log.observed(step, &frame_with_box(200, (step - 6) as f32 * 0.05), None);
            log.checkpoint(step, &format!("cp{step}"), &frame_with_box(200, (step - 6) as f32 * 0.05), None);
        }
        let img = log.review_image(&frame(100), None);
        assert_eq!(img.labels.len(), MAX_REVIEW_FRAMES);
        assert_eq!(img.labels[0], "step 1");
        // The end of the login stage and the start of the next one are both kept.
        assert!(img.labels.iter().any(|l| l == "step 6"), "{:?}", img.labels);
        assert!(img.labels.iter().any(|l| l == "step 7"), "{:?}", img.labels);
        assert!(img.labels.iter().any(|l| l == "step 20"), "{:?}", img.labels);
        assert_eq!(img.labels.last().unwrap(), "now");
        let steps: Vec<u32> = img.labels[..8]
            .iter()
            .map(|l| l.trim_start_matches("step ").parse().unwrap())
            .collect();
        assert!(steps.windows(2).all(|w| w[0] < w[1]), "{steps:?}");
    }

    #[test]
    fn every_distinct_screen_is_kept_however_many_stages_the_run_has() {
        // Twelve single-step screens; the room (200) is visited at steps 7 and 11. Spread evenly
        // over the stages alone, both visits would be left out.
        let shades = [10u8, 25, 40, 55, 70, 85, 200, 100, 115, 130, 200, 145];
        let mut log = KeyframeLog::default();
        for (i, &shade) in shades.iter().enumerate() {
            log.observed(i as u32 + 1, &frame(shade), None);
        }
        let img = log.review_image(&frame(240), None);
        // Eleven distinct screens: all are shown, on a wider sheet.
        assert_eq!(img.labels.len(), MAX_REVIEW_FRAMES_WIDE, "{:?}", img.labels);
        assert!(img.labels.iter().any(|l| l == "step 7" || l == "step 11"), "{:?}", img.labels);
        assert_eq!(img.labels[0], "step 1");
        assert!(img.labels.iter().any(|l| l == "step 12"), "{:?}", img.labels);
        let n = img.labels.len() - 1;
        let steps: Vec<u32> = img.labels[..n].iter().map(|l| l.trim_start_matches("step ").parse().unwrap()).collect();
        assert!(steps.windows(2).all(|w| w[0] < w[1]), "{steps:?}");
        assert!(img.width <= 1568 && img.height <= 1568, "{}x{}", img.width, img.height);
        // Revisits are known as the same screen.
        let room: Vec<usize> = (0..n).filter(|&i| img.labels[i] == "step 7" || img.labels[i] == "step 11").collect();
        if let [a, b] = room[..] {
            assert!(img.same_screen(a + 1, b + 1));
        }
    }

    /// `shade` with a bright band over the top `share` of the picture.
    fn frame_with_band(shade: u8, share: f32) -> CapturedFrame {
        let mut img = RgbImage::from_pixel(640, 384, Rgb([shade, shade, shade]));
        for y in 0..(384.0 * share) as u32 {
            for x in 0..640 {
                img.put_pixel(x, y, Rgb([255, 255, 255]));
            }
        }
        frame_from(img)
    }

    #[test]
    fn a_key_screen_on_show_for_one_step_late_in_the_run_is_kept_with_its_states() {
        // Lobby; seven other pages; the room for one step, where a seat then fills (15% of the
        // picture); a dialog; back to the lobby.
        let mut log = KeyframeLog::default();
        log.observed(1, &frame(10), None);
        log.observed(2, &frame(10), None);
        for (i, shade) in [30u8, 50, 70, 90, 110, 130, 150].into_iter().enumerate() {
            log.observed(i as u32 + 3, &frame(shade), None);
        }
        log.observed(10, &frame(200), None);
        log.observed(11, &frame_with_band(200, 0.15), None);
        log.observed(12, &frame(225), None);
        log.observed(13, &frame(10), None);
        let img = log.review_image(&frame(10), None);
        for step in ["step 10", "step 11", "step 12"] {
            assert!(img.labels.iter().any(|l| l == step), "{step} missing: {:?}", img.labels);
        }
        assert_eq!(img.labels.last().unwrap(), "now (same picture since step 13)");
        assert!(img.labels.len() > MAX_REVIEW_FRAMES && img.labels.len() <= MAX_REVIEW_FRAMES_WIDE);
    }

    #[test]
    fn the_same_page_with_other_content_is_kept_when_revisited() {
        // A hero page (100) shown with one hero at step 4 and, after the menu, another at step 6:
        // the same layout, 15% of the picture different, so one screen. Both contents are kept.
        let mut log = KeyframeLog::default();
        for (step, f) in [
            (1, frame(10)),
            (2, frame(30)),
            (3, frame(50)),
            (4, frame(100)),
            (5, frame(150)),
            (6, frame_with_band(100, 0.15)),
            (7, frame(170)),
            (8, frame(190)),
            (9, frame(210)),
            (10, frame(230)),
        ] {
            log.observed(step, &f, None);
        }
        let img = log.review_image(&frame(250), None);
        for step in ["step 4", "step 6"] {
            assert!(img.labels.iter().any(|l| l == step), "{step} missing: {:?}", img.labels);
        }
        assert!(img.same_screen(4, 6), "{:?}", img.labels);
    }

    #[test]
    fn when_too_much_is_new_the_latest_new_content_is_kept_first() {
        // Six early screens, each revisited with other content (15%); then a hero page, a menu,
        // the hero page with another hero, a last page. More than 12 screenshots would be needed.
        let mut log = KeyframeLog::default();
        let mut step = 0u32;
        let mut show = |log: &mut KeyframeLog, f: CapturedFrame| {
            step += 1;
            log.observed(step, &f, None);
        };
        for shade in [20u8, 40, 60, 80, 100, 120] {
            show(&mut log, frame(shade));
        }
        for shade in [20u8, 40, 60, 80] {
            show(&mut log, frame_with_band(shade, 0.15));
        }
        show(&mut log, frame(160)); // step 11: the hero page
        show(&mut log, frame(200)); // step 12: the menu
        show(&mut log, frame_with_band(160, 0.15)); // step 13: the other hero
        show(&mut log, frame(230)); // step 14
        let img = log.review_image(&frame(250), None);
        assert_eq!(img.labels.len(), MAX_REVIEW_FRAMES_WIDE, "{:?}", img.labels);
        for step in ["step 1", "step 11", "step 13", "step 14"] {
            assert!(img.labels.iter().any(|l| l == step), "{step} missing: {:?}", img.labels);
        }
    }

    #[test]
    fn long_input_logs_keep_how_the_run_began() {
        let lines: Vec<String> = (1..=160).map(|i| format!("step {i}: click 1 1 -> ok")).collect();
        let kept = review_log(&lines);
        assert_eq!(kept.len(), REVIEW_LOG_LINES + 1);
        assert_eq!(kept[0], "step 1: click 1 1 -> ok");
        assert_eq!(kept[REVIEW_LOG_HEAD], "... (60 more inputs) ...");
        assert_eq!(kept.last().unwrap(), "step 160: click 1 1 -> ok");
        assert_eq!(review_log(&lines[..100]), lines[..100].to_vec());
    }

    #[test]
    fn without_earlier_screens_the_current_one_is_sent_as_is() {
        let now = frame(30);
        let img = KeyframeLog::default().review_image(&now, None);
        assert_eq!(img.jpeg, now.jpeg);
        assert_eq!(img.labels, vec!["now"]);
        assert_eq!(img.shot_lines(), vec!["#1 now"]);
    }

    #[test]
    fn checks_list_preconditions_then_steps_then_outcomes() {
        let items = checklist(
            "log in",
            &[" account test02 ".into(), "".into()],
            &["switch account".into(), "enter training".into()],
            &[],
        );
        let kinds: Vec<String> = items.iter().map(|c| c.kind.name()).collect();
        assert_eq!(kinds, vec!["precondition", "step 1/2", "step 2/2", "expected"]);
        assert_eq!(items[0].text, "account test02");
        assert_eq!(items[3].text, "The task is complete: log in");
    }
}
