//! Clicks that land where the agent meant, and are not repeated blindly.
//!
//! Before a click is sent, the latest frame of the hot capture stream is compared with the
//! screenshot the agent planned the click on: the window must still have the same size and scale,
//! and the area around the target must look the same (the screen's own animation ignored). If the
//! window only moved, the click follows it. After a click is sent, frames are watched in the
//! background for the screen's reaction, so a click that was sent is told apart from one that did
//! something. A click waits a moment for the effect of the click before it, so a late reaction is
//! not credited to the wrong click; a change that cannot be told apart is recorded as unclear. On
//! the same target and the same unchanged screen, a click is not sent again while the last one's
//! effect is still unknown, not repeated in the same reply after it did nothing, and never sent a
//! third time after two did nothing.
//!
//! Many game screens twitch now and then (a glint every few seconds, a flickering outline, drifting
//! sparks), too rarely to be learned beforehand. A small change away from the target therefore only
//! counts as the click's effect once it has stayed for a moment ([`HOLD_MS`]); a large one, or one
//! right at the target, counts at once. Places that were seen twitching are left out from then on.
//!
//! The area around the target is compared leaving out only what animates on and on: a popup that
//! appeared while the agent was thinking still counts as a change. Before a click is held back
//! for that, the area is watched for up to 0.4 s: if it never rests, it is animation that had not
//! been learned yet, and the click is sent (with the guard off this extra look is skipped, so
//! `would not send` in the trace may name a few clicks the guard would have sent). When it is held
//! because the screen changed for real, what was learned meanwhile as the screen's own animation
//! is forgotten, so the change does not hide later effects.
//!
//! Only `click` (single, double, any button) is checked. Keys, typing, holds, chords, drags,
//! scrolls and relative mouse moves pass as they are, and so does a click on a target that did
//! react before (a `+` button pressed again).
//!
//! With the guard off, the same checks run and are recorded in the trace, and nothing is held
//! back or told to the agent: the two can be compared on equal terms.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use zeroframe_core::motion::{CHANGE_DELTA, MOTION_DELTA};
use zeroframe_core::{
    AmbientModel, CaptureMapping, CaptureTarget, CapturedFrame, ExecutionMode, LumaGrid, MotionMask, TestTraceRecorder, TraceEvent,
    change_score,
};
use zeroframe_dsl::Action;
use zeroframe_platform::DesktopPlatform;

use crate::executor::{ActionOutcome, ExecutionContext, learn_if_unknown};

/// How long after a click the screen is watched for its reaction.
pub const EFFECT_WINDOW_MS: u64 = 1500;
const EFFECT_SAMPLE_MS: u64 = 25;
/// How long a click waits for the effect of an earlier click that is still unanswered.
const PENDING_GRACE_MS: u64 = 250;
/// Before a click is held back for a changed target area: looks at whether the area just keeps
/// moving, and the time between them. Together longer than a popup takes to fade in.
const MOVING_LOOKS: u32 = 8;
const MOVING_LOOK_MS: u64 = 50;
/// Cells (of the 256x160 grid) around the target compared before a click: a 9x9 area.
const AREA_RADIUS: isize = 4;
/// Share of that area that may differ before the target counts as moved or covered.
const TARGET_CHANGED_SHARE: f32 = 0.25;
/// Clicks this close (share of the width, of the height) aim at the same target.
const SAME_TARGET: (f64, f64) = (0.016, 0.02);
/// Cells that must change, beyond the screen's own animation, for a click to have done something.
const EFFECT_CELLS: usize = 16;
/// A change of up to this many cells (1% of the picture) away from the target may be the screen's
/// own: it has to stay to count.
const SMALL_CHANGE_CELLS: usize = 400;
/// How long it has to stay: longer than a glint or flicker lasts.
pub const HOLD_MS: u64 = 700;
/// Cells this close to the target (columns, rows) are where a click's own effect shows.
const NEAR_TARGET: (isize, isize) = (16, 12);
/// Fewest looks in a row that must show a change for it to have stayed. On a busy computer looks
/// come seldom, and two may each catch a twitch of their own.
const MIN_LOOKS: u32 = 3;
/// Around the pointer, on whole-display captures that show it, changes do not count.
const POINTER_RADIUS: isize = 2;
/// Clicks without effect on one target and screen after which a further click is refused.
const MAX_NO_EFFECT: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Effect {
    Pending,
    /// The screen reacted, this many ms after the click was sent.
    Seen(u64),
    None,
    Unknown,
    /// The screen changed this many ms after the click, but an earlier click was still unanswered
    /// when it was sent: either may have done it.
    Unclear(u64),
}

impl Effect {
    fn name(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Seen(_) => "seen",
            Self::None => "none",
            Self::Unknown | Self::Unclear(_) => "unknown",
        }
    }

    fn after_ms(self) -> Option<u64> {
        match self {
            Self::Seen(ms) | Self::Unclear(ms) => Some(ms),
            _ => None,
        }
    }
}

/// What a sent click does to the screen, worked out look by look.
#[derive(Debug)]
struct EffectState {
    effect: Effect,
    how: &'static str,
    /// Changed cells when the change was seen.
    cells: Option<u32>,
    /// The screen right before the click, and what animates on it.
    before: LumaGrid,
    mask: MotionMask,
    at: (f64, f64),
    /// The agent's screenshot, when other inputs were sent since. Small places that go back to how
    /// it shows them may have been caught twitching right before the click.
    rest: Option<LumaGrid>,
    /// An earlier click was still unanswered when it was sent.
    overlapped: bool,
    /// Another input was sent after it: what changes from then on is not its doing.
    followed: bool,
    /// Per cell: 1 + the time it changed and the number of that look, while it stays changed;
    /// 0 otherwise.
    since: Vec<(u32, u32)>,
    /// A small change away from the target is on show, first seen at this time: not known yet
    /// whether it stays.
    small: Option<u64>,
    last_look: u64,
    looks: u32,
    /// Cells that changed and went back by themselves.
    flicker: Option<MotionMask>,
}

const OVERLAPPED: &str = "the screen changed, but an earlier click was still unanswered when this one was sent";
const WENT_BACK: &str = "a small place away from the target went back to how the screenshot showed it: maybe the end of a twitch";
const WENT_AWAY: &str = "only small changes away from the target, which went away again";

impl EffectState {
    fn new(before: LumaGrid, mask: MotionMask, at: (f64, f64), overlapped: bool) -> Self {
        Self {
            effect: Effect::Pending,
            how: "",
            cells: None,
            since: vec![(0, 0); before.samples.len()],
            before,
            mask,
            at,
            rest: None,
            overlapped,
            followed: false,
            small: None,
            last_look: 0,
            looks: 0,
            flicker: None,
        }
    }

    /// Settle a pending effect; a settled one stays as it is.
    fn settle(&mut self, effect: Effect, how: &'static str) {
        if self.effect == Effect::Pending {
            self.effect = effect;
            self.how = how;
            self.small = None;
            self.since = Vec::new();
        }
    }

    /// The screen changed `ms` after the click, by `cells` cells.
    fn changed(&mut self, ms: u64, cells: usize, how: &'static str) {
        if self.effect == Effect::Pending {
            if self.overlapped {
                self.settle(Effect::Unclear(ms), OVERLAPPED);
            } else {
                self.settle(Effect::Seen(ms), how);
            }
            self.cells = Some(cells.min(u32::MAX as usize) as u32);
            // Not the screen's own doing after all.
            self.flicker = None;
        }
    }

    /// How many cells `now` shows changed, when that is an effect beyond doubt: a large change, or
    /// one right at the target.
    fn plain_change(&self, now: &LumaGrid) -> Option<usize> {
        let cells = changed_cells(&self.before, now, &self.mask);
        if cells > SMALL_CHANGE_CELLS {
            return Some(cells);
        }
        if cells < EFFECT_CELLS {
            return None;
        }
        let near = (0..now.samples.len())
            .filter(|&i| !self.mask.contains(i) && is_near(now, i, self.at))
            .filter(|&i| now.samples[i].abs_diff(self.before.samples[i]) > CHANGE_DELTA)
            .count();
        (near >= EFFECT_CELLS).then_some(cells)
    }

    /// The screen `ms` after the click.
    fn look(&mut self, now: &LumaGrid, ms: u64, how: &'static str) {
        if self.effect != Effect::Pending {
            return;
        }
        if !self.followed
            && let Some(cells) = self.plain_change(now)
        {
            return self.changed(ms, cells, how);
        }
        if now.samples.len() != self.since.len() {
            return;
        }
        if self.followed && changed_cells(&self.before, now, &self.mask) > SMALL_CHANGE_CELLS {
            return self.settle(Effect::Unknown, "another input changed the screen before it was known whether a small change stays");
        }
        // Later changes are another input's doing, or too late to be told from a twitch.
        let closed = self.followed || ms > EFFECT_WINDOW_MS;
        let gap = ms.saturating_sub(self.last_look) > HOLD_MS;
        self.last_look = ms;
        self.looks += 1;
        let stamp = ms.min(u32::MAX as u64 - 1) as u32 + 1;
        let rest = self.rest.as_ref().filter(|r| r.samples.len() == now.samples.len());
        let mut stayed: Vec<u32> = Vec::new();
        let mut went_back = 0usize;
        let (mut cells, mut first) = (0usize, u32::MAX);
        for i in 0..self.since.len() {
            let changed = now.samples[i].abs_diff(self.before.samples[i]) > CHANGE_DELTA && !self.mask.contains(i);
            match (changed, self.since[i].0) {
                (false, 0) => continue,
                (false, _) => {
                    self.since[i] = (0, 0);
                    if !self.followed && !is_near(now, i, self.at) {
                        self.flicker
                            .get_or_insert_with(|| MotionMask::for_grid(now))
                            .mark_disc((i % now.cols) as isize, (i / now.cols) as isize, 1);
                    }
                    continue;
                }
                (true, 0) if closed => continue,
                (true, 0) => self.since[i] = (stamp, self.looks),
                (true, _) if gap => self.since[i] = (stamp, self.looks),
                (true, _) => {}
            }
            cells += 1;
            let (from, look) = self.since[i];
            first = first.min(from);
            if stamp.saturating_sub(from) as u64 >= HOLD_MS && self.looks - look + 1 >= MIN_LOOKS {
                if rest.is_some_and(|r| now.samples[i].abs_diff(r.samples[i]) <= CHANGE_DELTA) {
                    went_back += 1;
                } else {
                    stayed.push(from);
                }
            }
        }
        if stayed.len() >= EFFECT_CELLS {
            stayed.sort_unstable();
            return self.changed(stayed[EFFECT_CELLS - 1] as u64 - 1, stayed.len(), "a small change that stayed");
        }
        if went_back >= EFFECT_CELLS {
            return self.settle(Effect::Unknown, WENT_BACK);
        }
        self.small = (cells >= EFFECT_CELLS).then(|| first as u64 - 1);
        if self.small.is_none() {
            if self.followed {
                self.settle(Effect::Unknown, "a small change went away again after another input followed");
            } else if ms >= EFFECT_WINDOW_MS {
                let how = if self.flicker.is_some() { WENT_AWAY } else { "within the effect window" };
                self.settle(Effect::None, how);
            }
        }
    }

    /// Another input follows. Without any change so far, what this click did stays unknown; a small
    /// change on show is still watched, to see whether it stays.
    fn follow(&mut self, how: &'static str) {
        if !self.followed {
            self.followed = true;
            if self.small.is_none() {
                self.settle(Effect::Unknown, how);
            }
        }
    }
}

struct Attempt {
    id: u32,
    step: u32,
    reply: u32,
    dsl: String,
    at: (f64, f64),
    before: LumaGrid,
    mask: MotionMask,
    sent: Instant,
    sent_ms: u64,
    state: Arc<Mutex<EffectState>>,
    /// The click before it, when a small change was on show after that one and it was not known yet
    /// whether it stays. If it does not, that click was in truth still unanswered.
    after: Option<Arc<Mutex<EffectState>>>,
    reported: bool,
}

impl Attempt {
    fn state(&self) -> MutexGuard<'_, EffectState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn effect(&self) -> Effect {
        let effect = self.state().effect;
        match effect {
            Effect::Seen(ms) if self.before_it().is_some_and(|e| !matches!(e, Effect::Pending | Effect::Seen(_))) => Effect::Unclear(ms),
            e => e,
        }
    }

    /// What the click in `after` did.
    fn before_it(&self) -> Option<Effect> {
        self.after.as_ref().map(|s| s.lock().unwrap_or_else(|e| e.into_inner()).effect)
    }

    /// The effect, how it was told and how many cells had changed, for the record.
    fn outcome(&self) -> (Effect, &'static str, Option<u32>) {
        let effect = self.effect();
        let st = self.state();
        let how = if matches!(effect, Effect::Unclear(_)) { OVERLAPPED } else { st.how };
        (effect, how, st.cells)
    }

    /// Nothing has shown yet, and no other input followed.
    fn open(&self) -> bool {
        let st = self.state();
        st.effect == Effect::Pending && st.small.is_none() && !st.followed
    }

    /// A small change is on show, and it is not known yet whether it stays.
    fn undecided(&self) -> bool {
        let st = self.state();
        st.effect == Effect::Pending && st.small.is_some()
    }

    fn since_sent(&self) -> u64 {
        self.sent.elapsed().as_millis() as u64
    }

    /// Mark what was seen twitching after this click, when the click itself did nothing.
    fn mark_flicker(&self, mask: &mut MotionMask) {
        let st = self.state();
        if !matches!(st.effect, Effect::Seen(_) | Effect::Unclear(_))
            && let Some(f) = &st.flicker
        {
            mask.union(f);
        }
    }
}

/// A click checked and about to be sent, or held back.
pub struct PlannedClick {
    id: u32,
    step: u32,
    dsl: String,
    at: (f64, f64),
    observed: (u64, u64),
    preclick: Option<(u64, u64)>,
    before: Option<LumaGrid>,
    /// The agent's screenshot, when other inputs were sent since.
    rest: Option<LumaGrid>,
    mask: MotionMask,
    target_change: Option<f32>,
    attempt: u32,
    earlier_no_effect: u32,
    decided_ms: u64,
    /// For the agent when held back; for the trace otherwise.
    reason: Option<String>,
    /// The window moved since the screenshot: send with its current position.
    pub mapping: Option<CaptureMapping>,
}

impl PlannedClick {
    /// Why the click was held back.
    pub fn reason(&self) -> &str {
        self.reason.as_deref().unwrap_or("")
    }
}

pub enum ClickCheck {
    /// Not a click, or not sent to a live target: nothing to check.
    NotAClick,
    Send(PlannedClick),
    Hold(PlannedClick),
}

/// Remembers the clicks of a run and what they did. One per run.
pub struct ClickGuard {
    enabled: bool,
    attempts: Vec<Attempt>,
    next_id: u32,
    reply: u32,
    /// Bumped before every input: a click's watcher stops when another input follows it.
    inputs: Arc<AtomicU64>,
    /// Clicks held back because their target's area had changed: where, and in which reply.
    stale: Vec<((f64, f64), u32)>,
    /// An input was sent since the agent's latest screenshot.
    input_since_look: bool,
}

fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

fn cell_of(g: &LumaGrid, at: (f64, f64)) -> (isize, isize) {
    (
        ((at.0 * g.cols as f64) as isize).min(g.cols as isize - 1),
        ((at.1 * g.rows as f64) as isize).min(g.rows as isize - 1),
    )
}

/// Share of the cells around `at` that differ by more than `delta` between `a` and `b`, cells in
/// `mask` left out.
fn area_change(a: &LumaGrid, b: &LumaGrid, at: (f64, f64), mask: &MotionMask, delta: u8) -> f32 {
    if a.cols != b.cols || a.rows != b.rows || a.samples.len() != b.samples.len() {
        return 1.0;
    }
    let (cx, cy) = cell_of(a, at);
    let (mut total, mut changed) = (0u32, 0u32);
    for y in cy - AREA_RADIUS..=cy + AREA_RADIUS {
        for x in cx - AREA_RADIUS..=cx + AREA_RADIUS {
            if x < 0 || y < 0 || x as usize >= a.cols || y as usize >= a.rows {
                continue;
            }
            let i = y as usize * a.cols + x as usize;
            if mask.contains(i) {
                continue;
            }
            total += 1;
            if a.samples[i].abs_diff(b.samples[i]) > delta {
                changed += 1;
            }
        }
    }
    if total == 0 { 0.0 } else { changed as f32 / total as f32 }
}

/// Cells in which `now` differs from `before`, cells in `mask` left out.
fn changed_cells(before: &LumaGrid, now: &LumaGrid, mask: &MotionMask) -> usize {
    if before.cols != now.cols || before.rows != now.rows || before.samples.len() != now.samples.len() {
        return now.samples.len().max(EFFECT_CELLS);
    }
    change_score(before, now, mask).outside
}

/// Whether the screen is another than `before`, beyond `mask`: cells that differ in `now` and, when
/// given, also in the `earlier` look at it (a twitch is rarely on show in both).
fn other_screen(before: &LumaGrid, now: &LumaGrid, earlier: Option<&LumaGrid>, mask: &MotionMask) -> bool {
    let cells = changed_cells(before, now, mask);
    let Some(earlier) = earlier.filter(|e| e.samples.len() == before.samples.len() && now.samples.len() == before.samples.len())
    else {
        return cells >= EFFECT_CELLS;
    };
    let differs = |g: &LumaGrid, i: usize| g.samples[i].abs_diff(before.samples[i]) > CHANGE_DELTA;
    cells >= EFFECT_CELLS
        && (0..before.samples.len()).filter(|&i| !mask.contains(i) && differs(now, i) && differs(earlier, i)).count() >= EFFECT_CELLS
}

/// Whether cell `i` lies where a click on `at` would show its own effect.
fn is_near(g: &LumaGrid, i: usize, at: (f64, f64)) -> bool {
    let (cx, cy) = cell_of(g, at);
    ((i % g.cols) as isize - cx).abs() <= NEAR_TARGET.0 && ((i / g.cols) as isize - cy).abs() <= NEAR_TARGET.1
}

/// Mark the small changes away from `at` between two looks with no input in between: one of them
/// caught the screen twitching. A larger change is a real one and stays visible.
fn mark_twitch(mask: &mut MotionMask, a: &LumaGrid, b: &LumaGrid, at: (f64, f64)) {
    if a.samples.len() != b.samples.len() || !(1..=SMALL_CHANGE_CELLS).contains(&changed_cells(a, b, mask)) {
        return;
    }
    for i in 0..a.samples.len() {
        if a.samples[i].abs_diff(b.samples[i]) > CHANGE_DELTA && !is_near(a, i, at) {
            mask.mark_disc((i % a.cols) as isize, (i / a.cols) as isize, 1);
        }
    }
}

/// Two points close enough to aim at the same target.
fn near(a: (f64, f64), b: (f64, f64)) -> bool {
    (a.0 - b.0).abs() <= SAME_TARGET.0 && (a.1 - b.1).abs() <= SAME_TARGET.1
}

fn same_window(a: &CaptureMapping, b: &CaptureMapping) -> bool {
    (a.target_rect.width - b.target_rect.width).abs() <= 1.0
        && (a.target_rect.height - b.target_rect.height).abs() <= 1.0
        && (a.scale_factor - b.scale_factor).abs() < 0.01
}

fn moved(a: &CaptureMapping, b: &CaptureMapping) -> bool {
    (a.target_rect.x - b.target_rect.x).abs() > 0.5 || (a.target_rect.y - b.target_rect.y).abs() > 0.5
}

impl ClickGuard {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            attempts: Vec::new(),
            next_id: 1,
            reply: 0,
            inputs: Arc::new(AtomicU64::new(0)),
            stale: Vec::new(),
            input_since_look: false,
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// The screen the agent sees for its next reply. Settles what earlier clicks did, records it,
    /// and returns what to tell the agent (nothing with the guard off).
    pub fn observed(&mut self, frame: &CapturedFrame, step: u32, mut trace: Option<&mut TestTraceRecorder>) -> Vec<String> {
        self.reply += 1;
        self.input_since_look = false;
        let mut lines = Vec::new();
        for a in self.attempts.iter_mut().filter(|a| !a.reported) {
            {
                // `frame` may be a little older than the watcher's latest look: only a change
                // beyond doubt is read off it.
                let mut st = a.state();
                let plain = if st.followed { None } else { st.plain_change(&frame.luma) };
                let ms = a.sent.elapsed().as_millis() as u64;
                match (st.effect, plain) {
                    (Effect::Pending, Some(cells)) => st.changed(ms, cells, "by the next look"),
                    (Effect::Pending, None) if st.small.is_some() => {
                        if self.enabled {
                            lines.push(format!(
                                "effect of `{}` (step {}): a small change away from the target; not known yet whether it stays",
                                a.dsl, a.step
                            ));
                        }
                        continue;
                    }
                    (Effect::Pending, None) if ms >= EFFECT_WINDOW_MS => st.settle(Effect::None, "by the next look"),
                    (Effect::Pending, None) => continue,
                    (Effect::None, Some(cells)) => {
                        // A slow screen (loading) reacted after the effect window.
                        st.effect = Effect::Pending;
                        st.changed(ms, cells, "late, by the next look");
                    }
                    _ => {}
                }
            }
            if a.before_it() == Some(Effect::Pending) {
                continue;
            }
            a.reported = true;
            let (effect, how, cells) = a.outcome();
            if let Some(rec) = trace.as_deref_mut() {
                let _ = rec.record(&TraceEvent::ClickEffect {
                    step,
                    id: a.id,
                    effect: effect.name().into(),
                    after_ms: effect.after_ms(),
                    cells,
                    how: how.into(),
                });
            }
            if self.enabled {
                lines.push(match effect {
                    Effect::Seen(ms) => format!("effect of `{}` (step {}): the screen reacted after {ms} ms", a.dsl, a.step),
                    Effect::None => format!(
                        "effect of `{}` (step {}): NO VISIBLE EFFECT - the screen did not change (its own animation ignored)",
                        a.dsl, a.step
                    ),
                    Effect::Unclear(ms) => format!(
                        "effect of `{}` (step {}): unclear - the screen changed {ms} ms after it, but the click before it had not shown its effect yet, so either may have caused it",
                        a.dsl, a.step
                    ),
                    _ => continue,
                });
            }
        }
        lines
    }

    /// Check `action` before it is sent. `observed` is the screenshot the agent planned it on.
    pub async fn check(
        &mut self,
        platform: &Arc<dyn DesktopPlatform>,
        ctx: &ExecutionContext,
        observed: &CapturedFrame,
        action: &Action,
        step: u32,
    ) -> ClickCheck {
        let Action::Click { x, y, .. } = action else { return ClickCheck::NotAClick };
        if !matches!(ctx.mode, ExecutionMode::Background | ExecutionMode::Foreground) {
            return ClickCheck::NotAClick;
        }
        let decided_ms = unix_ms();
        // Otherwise the animation would pass for a changed target or for the click's effect. (The
        // executor does the same before any input: this only does it earlier.)
        learn_if_unknown(platform, ctx).await;
        let at = ctx.mapping.to_fraction(*x, *y, ctx.coord_space);
        let at = (at.x, at.y);
        // The screen's own animation: all of it for telling an effect, only what keeps moving for
        // telling whether the target's area changed (a popup that appeared once is a change).
        let ambient = ctx.watch.ambient().filter(|a| a.is_ready());
        let mut mask = ambient
            .as_ref()
            .and_then(|a| a.mask())
            .unwrap_or_else(|| MotionMask::for_grid(&observed.luma));
        let mut area_mask = ambient
            .as_ref()
            .and_then(|a| a.repeating_mask())
            .unwrap_or_else(|| MotionMask::for_grid(&observed.luma));
        let mut planned = PlannedClick {
            id: self.next_id,
            step,
            dsl: action.to_dsl(),
            at,
            observed: (observed.seq, observed.timestamp_ms),
            preclick: None,
            before: None,
            rest: None,
            mask: mask.clone(),
            target_change: None,
            attempt: 1,
            earlier_no_effect: 0,
            decided_ms,
            reason: None,
            mapping: None,
        };
        self.next_id += 1;

        let capture = || platform.capture(&ctx.target, ctx.max_image_width, ctx.jpeg_quality);
        let Ok(mut now) = capture().await else {
            planned.reason = Some("the screen could not be captured before the click: sent unchecked".into());
            return ClickCheck::Send(planned);
        };
        self.look_at_open(&now.luma, "before the next click");
        // The click before may still be on its way to the screen: give it a moment, so its effect
        // is not taken for this click's (with the guard off, timing stays as it was).
        if self.enabled && self.any_open() {
            let deadline = Instant::now() + Duration::from_millis(PENDING_GRACE_MS);
            while self.any_open() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(EFFECT_SAMPLE_MS)).await;
                if let Ok(f) = capture().await {
                    self.look_at_open(&f.luma, "before the next click");
                    now = f;
                }
            }
        }
        // A small change after the last click on this same target: find out whether it stays before
        // deciding if this click repeats one that did nothing.
        if self.enabled && self.repeats_undecided(at) {
            let deadline = Instant::now() + Duration::from_millis(HOLD_MS + 2 * EFFECT_SAMPLE_MS);
            while self.repeats_undecided(at) && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(EFFECT_SAMPLE_MS)).await;
            }
            if let Ok(f) = capture().await {
                now = f;
            }
        }
        ctx.watch.saw(&now.luma);
        // Too little of an animation may have been learned (a quick model, a slow computer). Before
        // holding the click back, look whether the area just keeps moving: that is no change.
        if self.enabled
            && same_window(&observed.mapping, &now.mapping)
            && area_change(&observed.luma, &now.luma, at, &area_mask, CHANGE_DELTA) >= TARGET_CHANGED_SHARE
            && !self.reacted_here(at)
            && !self.changed_again(at)
        {
            let none = MotionMask::for_grid(&now.luma);
            let mut moving = AmbientModel::default();
            moving.learn(&now.luma);
            let mut still = 0;
            for _ in 0..MOVING_LOOKS {
                tokio::time::sleep(Duration::from_millis(MOVING_LOOK_MS)).await;
                let Ok(f) = capture().await else { continue };
                ctx.watch.saw(&f.luma);
                moving.learn(&f.luma);
                let moved = area_change(&now.luma, &f.luma, at, &none, MOTION_DELTA) > 0.0;
                still = if moved { 0 } else { still + 1 };
                now = f;
                // Two looks alike: it changed once (a popup) and has come to rest.
                if still >= 2 || !same_window(&observed.mapping, &now.mapping) {
                    break;
                }
            }
            if still < 2
                && let Some(m) = moving.repeating_mask()
            {
                mask.union(&m);
                area_mask.union(&m);
            }
        }
        planned.preclick = Some((now.seq, now.timestamp_ms));
        for a in &self.attempts {
            if changed_cells(&a.before, &now.luma, &a.mask) <= SMALL_CHANGE_CELLS {
                a.mark_flicker(&mut mask);
            }
        }
        let untouched = (!self.input_since_look).then_some(&observed.luma);
        match untouched {
            Some(seen) => mark_twitch(&mut mask, seen, &now.luma, at),
            None => planned.rest = Some(observed.luma.clone()),
        }
        if pointer_shown(&ctx.target, ctx.mode) {
            // The pointer itself moves to the target and is part of the picture.
            let (cx, cy) = cell_of(&now.luma, at);
            mask.mark_disc(cx, cy, POINTER_RADIUS);
            area_mask.mark_disc(cx, cy, POINTER_RADIUS);
            if let Ok(p) = platform.cursor_position() {
                let f = now.mapping.to_norm1000(p);
                let (px, py) = cell_of(&now.luma, (f.x / 1000.0, f.y / 1000.0));
                mask.mark_disc(px, py, POINTER_RADIUS);
                area_mask.mark_disc(px, py, POINTER_RADIUS);
            }
        }
        planned.mask = mask.clone();
        planned.before = Some(now.luma.clone());

        let mut hold: Option<String> = None;
        // Held back because the screen changed for real (`true`: a new window size or scale).
        let mut real_change: Option<bool> = None;
        if !same_window(&observed.mapping, &now.mapping) {
            real_change = Some(true);
            hold = Some(format!(
                "the window changed size or scale since the screenshot ({:.0}x{:.0} at {:.2}x, now {:.0}x{:.0} at {:.2}x)",
                observed.mapping.target_rect.width,
                observed.mapping.target_rect.height,
                observed.mapping.scale_factor,
                now.mapping.target_rect.width,
                now.mapping.target_rect.height,
                now.mapping.scale_factor
            ));
        } else {
            let change = area_change(&observed.luma, &now.luma, at, &area_mask, CHANGE_DELTA);
            planned.target_change = Some(change);
            if change < TARGET_CHANGED_SHARE || self.reacted_here(at) {
                // Unchanged, or changed by a click on this same target in this reply (a button
                // pressed again on purpose).
            } else if self.changed_again(at) {
                planned.reason = Some(format!(
                    "the area around the target changed again ({:.0}%) after a fresh look: it changes by itself; sent",
                    change * 100.0
                ));
            } else {
                real_change = Some(false);
                hold = Some(format!(
                    "the area around the target changed since the screenshot ({:.0}% of it differs): the target may have moved, changed or been covered",
                    change * 100.0
                ));
                if self.enabled {
                    self.stale.push((at, self.reply));
                }
            }
        }

        if hold.is_none() {
            hold = self.repeat_hold(&now.luma, untouched, at, &mask, &mut planned);
        }
        if hold.is_none() && moved(&observed.mapping, &now.mapping) {
            if self.enabled {
                planned.mapping = Some(now.mapping);
            }
            planned.reason = Some(format!(
                "the window moved by ({:.0}, {:.0}) since the screenshot{}",
                now.mapping.target_rect.x - observed.mapping.target_rect.x,
                now.mapping.target_rect.y - observed.mapping.target_rect.y,
                if self.enabled { ": sent at its new position" } else { "" }
            ));
        }
        match hold {
            Some(why) if self.enabled => {
                if let Some(new_layout) = real_change {
                    // The change is not the screen's own animation: do not let it hide effects.
                    ctx.watch.discard_learning(new_layout);
                }
                planned.reason = Some(why);
                ClickCheck::Hold(planned)
            }
            Some(why) => {
                planned.reason = Some(format!("guard off; would not send: {why}"));
                ClickCheck::Send(planned)
            }
            None => ClickCheck::Send(planned),
        }
    }

    /// Tell the last click's watcher what `now`, just captured, shows.
    fn look_at_open(&self, now: &LumaGrid, how: &'static str) {
        for a in self.attempts.iter().filter(|a| a.open()) {
            a.state().look(now, a.since_sent(), how);
        }
    }

    /// The last click has shown nothing yet.
    fn any_open(&self) -> bool {
        self.attempts.iter().any(Attempt::open)
    }

    /// The last click was on this target too, in an earlier reply or after one that did nothing, and
    /// it is not known yet whether the small change after it stays.
    fn repeats_undecided(&self, at: (f64, f64)) -> bool {
        self.attempts.last().is_some_and(|last| {
            near(last.at, at)
                && last.undecided()
                && (last.reply < self.reply || self.attempts.iter().any(|a| near(a.at, at) && a.effect() == Effect::None))
        })
    }

    /// A click on this target was held back in the last reply because its area had changed.
    fn changed_again(&self, at: (f64, f64)) -> bool {
        self.stale.iter().any(|&(p, r)| r + 1 == self.reply && near(p, at))
    }

    /// A click on this target in this reply made the screen react.
    fn reacted_here(&self, at: (f64, f64)) -> bool {
        self.attempts
            .iter()
            .any(|a| a.reply == self.reply && near(a.at, at) && matches!(a.effect(), Effect::Seen(_)))
    }

    /// Why a click on `at`, on the screen `now`, would be a blind repeat.
    /// `seen` is the agent's screenshot, when no input was sent since.
    fn repeat_hold(
        &self,
        now: &LumaGrid,
        seen: Option<&LumaGrid>,
        at: (f64, f64),
        mask: &MotionMask,
        planned: &mut PlannedClick,
    ) -> Option<String> {
        // Earlier clicks on this target on this same screen: the target looks as it did then and
        // nothing else changed since (after anything changed, a click may be tried again).
        let same: Vec<usize> = self
            .attempts
            .iter()
            .enumerate()
            .filter(|(_, a)| {
                let mut both = mask.clone();
                both.union(&a.mask);
                a.mark_flicker(&mut both);
                near(a.at, at)
                    && area_change(&a.before, now, a.at, &both, CHANGE_DELTA) < TARGET_CHANGED_SHARE
                    && !other_screen(&a.before, now, seen, &both)
            })
            .map(|(i, _)| i)
            .collect();
        planned.attempt = same.len() as u32 + 1;
        if same.is_empty() {
            return None;
        }
        // The last click here is still unanswered: do not send blindly.
        if let Some(&last) = same.last()
            && self.attempts[last].open()
        {
            return Some(format!(
                "the click on this target {} ms ago has not shown an effect yet; it is not sent again before the screen shows what it did",
                self.attempts[last].since_sent()
            ));
        }
        // A target that reacted before may be clicked again (a `+`, a "next" button).
        if same.iter().any(|&i| self.attempts[i].undecided() || matches!(self.attempts[i].effect(), Effect::Seen(_))) {
            return None;
        }
        let dead: Vec<&Attempt> = same.iter().map(|&i| &self.attempts[i]).filter(|a| a.effect() == Effect::None).collect();
        planned.earlier_no_effect = dead.len() as u32;
        let last = &self.attempts[*same.last().expect("not empty")];
        if last.reply == self.reply && matches!(last.effect(), Effect::None | Effect::Unknown | Effect::Unclear(_)) {
            return Some(
                "the click on this target a moment ago, in this same reply, showed no effect yet; it is not repeated before the new screen is looked at"
                    .into(),
            );
        }
        if dead.len() as u32 >= MAX_NO_EFFECT {
            let first_ms = dead[0].sent_ms;
            let tries: Vec<String> = dead
                .iter()
                .map(|a| format!("`{}` at step {} (+{:.1} s)", a.dsl, a.step, a.sent_ms.saturating_sub(first_ms) as f64 / 1000.0))
                .collect();
            return Some(format!(
                "{} clicks on this target on the same unchanged screen showed no effect ({}); a further click is refused. Try another target or way (keyboard, another spot), or wait for the screen to change",
                dead.len(),
                tries.join(", ")
            ));
        }
        None
    }

    /// A click held back: recorded, nothing sent.
    pub fn held(&mut self, planned: PlannedClick, trace: Option<&mut TestTraceRecorder>) {
        record_click(&planned, false, None, self.enabled, trace);
    }

    /// The click in `planned` was handed to the OS with `outcome`: record it and watch what it does.
    pub fn sent(
        &mut self,
        planned: PlannedClick,
        platform: &Arc<dyn DesktopPlatform>,
        ctx: &ExecutionContext,
        outcome: &ActionOutcome,
        trace: Option<&mut TestTraceRecorder>,
    ) {
        let sent_ms = unix_ms();
        if !outcome.ok || outcome.blocked {
            let mut p = planned;
            p.reason = Some(outcome.error.clone().unwrap_or_else(|| "the click failed".into()));
            record_click(&p, false, None, self.enabled, trace);
            return;
        }
        record_click(&planned, true, Some(sent_ms), self.enabled, trace);
        // Earlier clicks still unanswered can no longer be told apart from this one.
        let overlapped = self.any_open();
        let after = self.attempts.last().filter(|a| a.undecided()).map(|a| a.state.clone());
        self.inputs.fetch_add(1, Ordering::SeqCst);
        self.input_since_look = true;
        for a in &self.attempts {
            a.state().follow("another click followed before the screen changed");
        }
        let Some(before) = planned.before else { return };
        let mut state = EffectState::new(before.clone(), planned.mask.clone(), planned.at, overlapped);
        state.rest = planned.rest;
        let state = Arc::new(Mutex::new(state));
        let sent = Instant::now();
        self.attempts.push(Attempt {
            id: planned.id,
            step: planned.step,
            reply: self.reply,
            dsl: planned.dsl,
            at: planned.at,
            before,
            mask: planned.mask,
            sent,
            sent_ms,
            state: state.clone(),
            after,
            reported: false,
        });
        let epoch = self.inputs.load(Ordering::SeqCst);
        let inputs = self.inputs.clone();
        let platform = platform.clone();
        let target = ctx.target.clone();
        let (width, quality) = (ctx.max_image_width, ctx.jpeg_quality);
        let locked = move |f: &dyn Fn(&mut EffectState) -> bool| f(&mut state.lock().unwrap_or_else(|e| e.into_inner()));
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(EFFECT_SAMPLE_MS)).await;
                // After another input only a small change already on show is still of interest.
                let over = |st: &mut EffectState| {
                    if inputs.load(Ordering::SeqCst) != epoch {
                        st.follow("another input followed before the screen changed");
                    }
                    st.effect != Effect::Pending
                };
                if locked(&over) {
                    return;
                }
                let frame = platform.capture(&target, width, quality).await;
                let ms = sent.elapsed().as_millis() as u64;
                let done = locked(&|st| {
                    if over(st) {
                        return true;
                    }
                    if let Ok(f) = &frame {
                        st.look(&f.luma, ms, "within the effect window");
                    }
                    if ms >= EFFECT_WINDOW_MS + 2 * HOLD_MS {
                        // No frames, or too few of them to tell.
                        st.settle(Effect::Unknown, "the screen could not be watched closely enough");
                    }
                    st.effect != Effect::Pending
                });
                if done {
                    return;
                }
            }
        });
    }

    /// Another input is about to be sent. What the clicks before it did is settled now, except for a
    /// small change on show that may or may not stay: from here on, changes may be the new input's
    /// doing.
    pub async fn before_input(&mut self, platform: &Arc<dyn DesktopPlatform>, ctx: &ExecutionContext) {
        if self.any_open()
            && let Ok(now) = platform.capture(&ctx.target, ctx.max_image_width, ctx.jpeg_quality).await
        {
            self.look_at_open(&now.luma, "before the next input");
        }
        self.inputs.fetch_add(1, Ordering::SeqCst);
        self.input_since_look = true;
        for a in &self.attempts {
            a.state().follow("another input followed before the screen changed");
        }
    }

    /// The run ended: record what is still open.
    pub fn finish(&mut self, step: u32, mut trace: Option<&mut TestTraceRecorder>) {
        for a in self.attempts.iter_mut().filter(|a| !a.reported) {
            a.reported = true;
            a.state().settle(Effect::Unknown, "the run ended before it was looked at");
            let (effect, how, cells) = a.outcome();
            if let Some(rec) = trace.as_deref_mut() {
                let _ = rec.record(&TraceEvent::ClickEffect {
                    step,
                    id: a.id,
                    effect: effect.name().into(),
                    after_ms: effect.after_ms(),
                    cells,
                    how: how.into(),
                });
            }
        }
    }
}

/// Whole-display captures show the pointer, and in foreground mode the click moves it.
fn pointer_shown(target: &CaptureTarget, mode: ExecutionMode) -> bool {
    mode == ExecutionMode::Foreground && matches!(target, CaptureTarget::PrimaryDisplay | CaptureTarget::Display(_))
}

fn record_click(p: &PlannedClick, sent: bool, sent_ms: Option<u64>, guard: bool, trace: Option<&mut TestTraceRecorder>) {
    if let Some(rec) = trace {
        let _ = rec.record(&TraceEvent::Click {
            step: p.step,
            id: p.id,
            dsl: p.dsl.clone(),
            at_x: p.at.0,
            at_y: p.at.1,
            observed_seq: p.observed.0,
            observed_ms: p.observed.1,
            preclick_seq: p.preclick.map(|f| f.0),
            preclick_ms: p.preclick.map(|f| f.1),
            target_change: p.target_change,
            attempt: p.attempt,
            earlier_no_effect: p.earlier_no_effect,
            sent,
            reason: p.reason.clone(),
            guard,
            decided_ms: p.decided_ms,
            sent_ms,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: (f64, f64) = (0.46, 0.19); // cell (117, 30)

    /// A plain screen with `n` cells lit in a row starting at (`col`, `row`), for each given.
    fn screen(lit: &[(usize, usize, usize)]) -> LumaGrid {
        let mut g = LumaGrid::solid(60);
        for &(col, row, n) in lit {
            for i in 0..n {
                g.samples[row * g.cols + col + i] = 220;
            }
        }
        g
    }

    fn clicked() -> EffectState {
        let before = screen(&[]);
        let mask = MotionMask::for_grid(&before);
        EffectState::new(before, mask, AT, false)
    }

    /// Look every 25 ms from `from` to `to` at what `lit` gives for the time.
    fn watch(st: &mut EffectState, from: u64, to: u64, lit: impl Fn(u64) -> Vec<(usize, usize, usize)>) {
        for ms in (from..=to).step_by(25) {
            st.look(&screen(&lit(ms)), ms, "within the effect window");
        }
    }

    #[test]
    fn glints_that_overlap_each_other_are_not_an_effect() {
        let mut st = clicked();
        // One place or the other is lit from 100 to 1300 ms, neither for longer than 500 ms.
        watch(&mut st, 25, 1700, |ms| match ms {
            100..=599 => vec![(150, 15, 60)],
            600..=899 => vec![(130, 90, 55)],
            900..=1300 => vec![(150, 15, 60)],
            _ => vec![],
        });
        assert_eq!((st.effect, st.how), (Effect::None, WENT_AWAY));
        // Where it glinted is left out from then on; the rest of the screen is not.
        let flicker = st.flicker.unwrap();
        assert!(flicker.contains(15 * 256 + 170) && flicker.contains(90 * 256 + 150));
        assert!(!flicker.contains(120 * 256 + 150));
    }

    #[test]
    fn a_small_change_counts_once_it_stayed_from_when_it_showed() {
        let mut st = clicked();
        watch(&mut st, 25, 600, |ms| if ms >= 200 { vec![(150, 90, 30)] } else { vec![] });
        assert_eq!((st.effect, st.small), (Effect::Pending, Some(200)));
        watch(&mut st, 625, 1000, |_| vec![(150, 90, 30)]);
        assert_eq!((st.effect, st.cells), (Effect::Seen(200), Some(30)));
        assert!(st.flicker.is_none());
        // One that starts late in the effect window is given the time to stay.
        let mut st = clicked();
        watch(&mut st, 25, 2300, |ms| if ms >= 1400 { vec![(150, 90, 30)] } else { vec![] });
        assert_eq!(st.effect, Effect::Seen(1400));
    }

    #[test]
    fn a_large_change_or_one_at_the_target_counts_at_once() {
        let mut st = clicked();
        st.look(&screen(&[(110, 32, 20)]), 50, "now");
        assert_eq!(st.effect, Effect::Seen(50), "a button lighting up, even for a moment");
        let mut st = clicked();
        st.look(&screen(&[(0, 100, 250), (0, 101, 250)]), 50, "now");
        assert_eq!(st.effect, Effect::Seen(50));
    }

    #[test]
    fn what_shows_after_another_input_is_not_its_doing() {
        // On show before the next input, and staying: its effect.
        let mut st = clicked();
        watch(&mut st, 25, 100, |ms| if ms >= 50 { vec![(150, 90, 30)] } else { vec![] });
        st.follow("followed");
        watch(&mut st, 125, 800, |_| vec![(150, 90, 30), (20, 120, 40)]);
        assert_eq!((st.effect, st.cells), (Effect::Seen(50), Some(30)));
        // Gone again after the next input: nobody can tell.
        let mut st = clicked();
        watch(&mut st, 25, 100, |ms| if ms >= 50 { vec![(150, 90, 30)] } else { vec![] });
        st.follow("followed");
        watch(&mut st, 125, 800, |_| vec![(20, 120, 40)]);
        assert_eq!(st.effect, Effect::Unknown);
        // Nothing on show when it followed.
        let mut st = clicked();
        st.follow("followed");
        assert_eq!((st.effect, st.how), (Effect::Unknown, "followed"));
    }

    #[test]
    fn a_twitch_that_ends_right_after_the_click_is_not_its_effect() {
        // The second click of a reply was sent while a place far away was lit; the screenshot the
        // agent saw shows it dark.
        let glint = (150, 90, 30);
        let caught = || {
            let before = screen(&[glint]);
            let mask = MotionMask::for_grid(&before);
            let mut st = EffectState::new(before, mask, AT, false);
            st.rest = Some(screen(&[]));
            st
        };
        let mut st = caught();
        watch(&mut st, 25, 1500, |ms| if ms < 100 { vec![glint] } else { vec![] });
        assert_eq!((st.effect, st.how), (Effect::Unknown, WENT_BACK));
        // Something new elsewhere is still seen.
        let mut st = caught();
        watch(&mut st, 25, 1500, |ms| if ms < 100 { vec![glint] } else { vec![(20, 120, 40)] });
        assert_eq!(st.effect, Effect::Seen(100));
    }

    #[test]
    fn an_effect_after_a_click_that_only_seemed_answered_is_unclear() {
        let state = |effect| {
            let mut st = clicked();
            st.effect = effect;
            Arc::new(Mutex::new(st))
        };
        let second = |first: Effect| {
            let a = Attempt {
                id: 2,
                step: 1,
                reply: 1,
                dsl: String::new(),
                at: AT,
                before: screen(&[]),
                mask: MotionMask::for_grid(&screen(&[])),
                sent: Instant::now(),
                sent_ms: 0,
                state: state(Effect::Seen(60)),
                after: Some(state(first)),
                reported: false,
            };
            a.effect()
        };
        // What was on show after the first click stayed: that was its effect, this is the second's.
        assert_eq!(second(Effect::Seen(30)), Effect::Seen(60));
        // It went away, a twitch: the change after both may be the first click's, late.
        assert_eq!(second(Effect::Unknown), Effect::Unclear(60));
    }

    #[test]
    fn looks_too_far_apart_do_not_prove_that_a_change_stayed() {
        let at = |times: &[u64]| {
            let mut st = clicked();
            for &ms in times {
                st.look(&screen(&[(150, 90, 30)]), ms, "now");
            }
            st.effect
        };
        assert_eq!(at(&[100, 900, 1700]), Effect::Pending);
        assert_eq!(at(&[100, 800]), Effect::Pending, "two looks may each catch a glint");
        // A slow computer still gets an answer.
        assert_eq!(at(&[100, 500, 900]), Effect::Seen(100));
    }

    #[test]
    fn a_screen_caught_twitching_in_one_look_is_still_the_same_screen() {
        let (rest, lit) = (screen(&[]), screen(&[(150, 15, 60)]));
        let none = MotionMask::for_grid(&rest);
        assert!(!other_screen(&rest, &lit, Some(&rest), &none));
        assert!(other_screen(&rest, &lit, Some(&lit), &none), "it stayed changed");
        assert!(other_screen(&rest, &lit, None, &none));
        // A click sent while it twitched: going back to rest is not its effect.
        let mut mask = none.clone();
        mark_twitch(&mut mask, &rest, &lit, AT);
        assert_eq!(changed_cells(&lit, &rest, &mask), 0);
        // A real change is not hidden that way, nor one at the target.
        let mut mask = none.clone();
        mark_twitch(&mut mask, &rest, &LumaGrid::solid(200), AT);
        mark_twitch(&mut mask, &rest, &screen(&[(110, 32, 20)]), AT);
        assert_eq!(mask, none);
    }
}
