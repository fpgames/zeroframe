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
use std::sync::{Arc, Mutex};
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

#[derive(Debug)]
struct EffectState {
    effect: Effect,
    how: &'static str,
    /// Changed cells when the change was seen.
    cells: Option<u32>,
}

impl EffectState {
    /// Settle a pending effect; a settled one stays as it is.
    fn settle(&mut self, effect: Effect, how: &'static str) {
        if self.effect == Effect::Pending {
            self.effect = effect;
            self.how = how;
        }
    }

    /// The screen changed `ms` after the click, by `cells` cells.
    fn changed(&mut self, ms: u64, cells: usize, overlapped: bool, how: &'static str) {
        if self.effect == Effect::Pending {
            self.effect = if overlapped { Effect::Unclear(ms) } else { Effect::Seen(ms) };
            self.how = if overlapped { OVERLAPPED } else { how };
            self.cells = Some(cells.min(u32::MAX as usize) as u32);
        }
    }
}

const OVERLAPPED: &str = "the screen changed, but an earlier click was still unanswered when this one was sent";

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
    /// Another input was sent after it: later changes are not its doing.
    followed: bool,
    /// An earlier click was still unanswered when it was sent.
    overlapped: bool,
    reported: bool,
}

impl Attempt {
    fn effect(&self) -> Effect {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).effect
    }

    fn settle(&self, effect: Effect, how: &'static str) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).settle(effect, how);
    }

    fn changed(&self, cells: usize, how: &'static str) {
        let ms = self.since_sent();
        self.state.lock().unwrap_or_else(|e| e.into_inner()).changed(ms, cells, self.overlapped, how);
    }

    fn since_sent(&self) -> u64 {
        self.sent.elapsed().as_millis() as u64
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

/// Whether `now` differs from `before` beyond `mask`.
fn reacted(before: &LumaGrid, now: &LumaGrid, mask: &MotionMask) -> bool {
    changed_cells(before, now, mask) >= EFFECT_CELLS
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
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// The screen the agent sees for its next reply. Settles what earlier clicks did, records it,
    /// and returns what to tell the agent (nothing with the guard off).
    pub fn observed(&mut self, frame: &CapturedFrame, step: u32, mut trace: Option<&mut TestTraceRecorder>) -> Vec<String> {
        self.reply += 1;
        let mut lines = Vec::new();
        for a in self.attempts.iter_mut().filter(|a| !a.reported) {
            let cells = if a.followed { 0 } else { changed_cells(&a.before, &frame.luma, &a.mask) };
            let changed = cells >= EFFECT_CELLS;
            match a.effect() {
                Effect::Pending if changed => a.changed(cells, "by the next look"),
                Effect::Pending if a.since_sent() >= EFFECT_WINDOW_MS => a.settle(Effect::None, "by the next look"),
                Effect::Pending => continue,
                Effect::None if changed => {
                    // A slow screen (loading) reacted after the effect window.
                    let mut st = a.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.effect = Effect::Pending;
                    st.changed(a.sent.elapsed().as_millis() as u64, cells, a.overlapped, "late, by the next look");
                }
                _ => {}
            }
            a.reported = true;
            let (effect, how, cells) = {
                let st = a.state.lock().unwrap_or_else(|e| e.into_inner());
                (st.effect, st.how, st.cells)
            };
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
        self.settle_pending(&now.luma);
        // The click before may still be on its way to the screen: give it a moment, so its effect
        // is not taken for this click's (with the guard off, timing stays as it was).
        if self.enabled && self.pending_any() {
            let deadline = Instant::now() + Duration::from_millis(PENDING_GRACE_MS);
            while self.pending_any() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(EFFECT_SAMPLE_MS)).await;
                if let Ok(f) = capture().await {
                    self.settle_pending(&f.luma);
                    now = f;
                }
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
            hold = self.repeat_hold(&now.luma, at, &mask, &mut planned);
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

    /// Settle what the last click did, as far as `now` shows.
    fn settle_pending(&self, now: &LumaGrid) {
        for a in self.attempts.iter().filter(|a| !a.followed && a.effect() == Effect::Pending) {
            let cells = changed_cells(&a.before, now, &a.mask);
            if cells >= EFFECT_CELLS {
                a.changed(cells, "before the next click");
            }
        }
    }

    /// The last click has no known effect yet.
    fn pending_any(&self) -> bool {
        self.attempts.iter().any(|a| !a.followed && a.effect() == Effect::Pending)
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
    fn repeat_hold(&self, now: &LumaGrid, at: (f64, f64), mask: &MotionMask, planned: &mut PlannedClick) -> Option<String> {
        // Earlier clicks on this target on this same screen: the target looks as it did then and
        // nothing else changed since (after anything changed, a click may be tried again).
        let same: Vec<usize> = self
            .attempts
            .iter()
            .enumerate()
            .filter(|(_, a)| {
                let mut both = mask.clone();
                both.union(&a.mask);
                near(a.at, at)
                    && area_change(&a.before, now, a.at, &both, CHANGE_DELTA) < TARGET_CHANGED_SHARE
                    && !reacted(&a.before, now, &both)
            })
            .map(|(i, _)| i)
            .collect();
        planned.attempt = same.len() as u32 + 1;
        if same.is_empty() {
            return None;
        }
        // The last click here is still unanswered: do not send blindly.
        if let Some(&last) = same.last()
            && self.attempts[last].effect() == Effect::Pending
        {
            return Some(format!(
                "the click on this target {} ms ago has not shown an effect yet; it is not sent again before the screen shows what it did",
                self.attempts[last].since_sent()
            ));
        }
        // A target that reacted before may be clicked again (a `+`, a "next" button).
        if same.iter().any(|&i| matches!(self.attempts[i].effect(), Effect::Seen(_))) {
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
        let overlapped = self.attempts.iter().any(|a| !a.followed && a.effect() == Effect::Pending);
        self.inputs.fetch_add(1, Ordering::SeqCst);
        for a in self.attempts.iter_mut().filter(|a| !a.followed) {
            a.settle(Effect::Unknown, "another click followed before the screen changed");
            a.followed = true;
        }
        let Some(before) = planned.before else { return };
        let state = Arc::new(Mutex::new(EffectState { effect: Effect::Pending, how: "", cells: None }));
        let attempt = Attempt {
            id: planned.id,
            step: planned.step,
            reply: self.reply,
            dsl: planned.dsl,
            at: planned.at,
            before: before.clone(),
            mask: planned.mask.clone(),
            sent: Instant::now(),
            sent_ms,
            state: state.clone(),
            followed: false,
            overlapped,
            reported: false,
        };
        self.attempts.push(attempt);
        let epoch = self.inputs.load(Ordering::SeqCst);
        let inputs = self.inputs.clone();
        let platform = platform.clone();
        let target = ctx.target.clone();
        let (width, quality) = (ctx.max_image_width, ctx.jpeg_quality);
        let mask = planned.mask;
        tokio::spawn(async move {
            let started = Instant::now();
            loop {
                tokio::time::sleep(Duration::from_millis(EFFECT_SAMPLE_MS)).await;
                if inputs.load(Ordering::SeqCst) != epoch {
                    return;
                }
                if let Ok(f) = platform.capture(&target, width, quality).await
                    && inputs.load(Ordering::SeqCst) == epoch
                {
                    let cells = changed_cells(&before, &f.luma, &mask);
                    if cells >= EFFECT_CELLS {
                        // When the frame showing it arrived (to within one sample).
                        let after = started.elapsed().as_millis() as u64;
                        state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .changed(after, cells, overlapped, "within the effect window");
                        return;
                    }
                }
                if started.elapsed() >= Duration::from_millis(EFFECT_WINDOW_MS) {
                    state.lock().unwrap_or_else(|e| e.into_inner()).settle(Effect::None, "within the effect window");
                    return;
                }
            }
        });
    }

    /// Another input is about to be sent. What the clicks before it did is settled now: from here
    /// on, changes may be the new input's doing.
    pub async fn before_input(&mut self, platform: &Arc<dyn DesktopPlatform>, ctx: &ExecutionContext) {
        self.inputs.fetch_add(1, Ordering::SeqCst);
        if !self.attempts.iter().any(|a| !a.followed && a.effect() == Effect::Pending) {
            for a in self.attempts.iter_mut() {
                a.followed = true;
            }
            return;
        }
        let now = platform.capture(&ctx.target, ctx.max_image_width, ctx.jpeg_quality).await.ok();
        for a in self.attempts.iter_mut().filter(|a| !a.followed) {
            if a.effect() == Effect::Pending {
                let cells = now.as_ref().map_or(0, |f| changed_cells(&a.before, &f.luma, &a.mask));
                if cells >= EFFECT_CELLS {
                    a.changed(cells, "before the next input");
                } else {
                    a.settle(Effect::Unknown, "another input followed before the screen changed");
                }
            }
            a.followed = true;
        }
    }

    /// The run ended: record what is still open.
    pub fn finish(&mut self, step: u32, mut trace: Option<&mut TestTraceRecorder>) {
        for a in self.attempts.iter_mut().filter(|a| !a.reported) {
            a.settle(Effect::Unknown, "the run ended before it was looked at");
            a.reported = true;
            let st = a.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rec) = trace.as_deref_mut() {
                let _ = rec.record(&TraceEvent::ClickEffect {
                    step,
                    id: a.id,
                    effect: st.effect.name().into(),
                    after_ms: st.effect.after_ms(),
                    cells: st.cells,
                    how: st.how.into(),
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
