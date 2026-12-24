//! Clicks that land where the agent meant.
//!
//! Before a click is sent, the latest frame of the hot capture stream is compared with the
//! screenshot the agent planned the click on: the window must still have the same size and scale,
//! and the area around the target must look the same. If the window only moved, the click follows
//! it. Otherwise the click is held back and the agent looks again.
//!
//! The area is compared leaving out only what animates on and on: a popup that appeared while the
//! agent was thinking counts as a change. Before a click is held back for that, the area is watched
//! for up to 0.4 s: if it never rests, it is animation that had not been learned yet, and the click
//! is sent. When it is held because the screen changed for real, what was learned meanwhile as the
//! screen's own animation is forgotten, so the change does not hide later reactions.
//!
//! A click that follows another input of the same reply waits until that input had [`FOLLOW_MS`] to
//! show: a list it opened may be about to cover the target. The target may be as plain as the list
//! (dark on dark), so such a click is also held back when the whole area shifted a little and
//! something plainly new was drawn right around it. A target clicked again in the same reply is not
//! compared: its own reaction would look like a change.
//!
//! A button often looks different while the pointer is on it, as in the screenshot after it was
//! clicked. Once the pointer has moved on, such a target counts as unchanged when it looks again as
//! it did before that click.
//!
//! After a click held back for a new window size, the guard waits until the window has drawn itself
//! at that size, so the agent does not plan on the old picture.
//!
//! The guard does not judge what a click did, and never holds one back for being a repeat. Whether
//! a few changed pixels are the click's effect or the screen's own twitch cannot be told reliably
//! (a glint is larger than a `+` appearing on a display), and a wrong "no effect" misleads the agent
//! more than none.
//!
//! Only `click` (single, double, any button) is checked. Keys, typing, holds, chords, drags,
//! scrolls and relative mouse moves pass as they are.
//!
//! With the guard off, the comparison is made once, without any waiting, and only recorded in the
//! trace. `would not send` there is an estimate: the guard would have looked longer.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use zeroframe_core::motion::{CHANGE_DELTA, MOTION_DELTA};
use zeroframe_core::{
    AmbientModel, CaptureMapping, CaptureTarget, CapturedFrame, ExecutionMode, LumaGrid, MotionMask, TestTraceRecorder, TraceEvent,
};
use zeroframe_dsl::Action;
use zeroframe_platform::DesktopPlatform;

use crate::executor::{ActionOutcome, ExecutionContext, learn_if_unknown};

/// How long an input has to show what it does before the next click of the same reply is compared.
pub const FOLLOW_MS: u64 = 300;
const FOLLOW_LOOK_MS: u64 = 25;
/// Before a click is held back for a changed target area: looks at whether the area just keeps
/// moving, and the time between them. Together longer than a popup takes to fade in.
const MOVING_LOOKS: u32 = 8;
const MOVING_LOOK_MS: u64 = 50;
/// Cells (of the 256x160 grid) around the target compared before a click: a 9x9 area.
const AREA_RADIUS: isize = 4;
/// Share of that area that may differ before the target counts as moved or covered.
const TARGET_CHANGED_SHARE: f32 = 0.25;
/// A layer drawn over a plain target: nearly all of the area differs by at least a little, and this
/// share of the wider surroundings (25x25 cells) differs plainly.
const LAYER_DELTA: u8 = MOTION_DELTA - 1;
const LAYER_AREA_SHARE: f32 = 0.75;
const LAYER_RADIUS: isize = 12;
const LAYER_NEAR_SHARE: f32 = 0.15;
/// The longest wait for a resized window to draw itself, from [`FOLLOW_MS`] on.
const RESIZED_LOOKS: u32 = 8;
/// Clicks this close (share of the width, of the height) aim at the same target.
const SAME_TARGET: (f64, f64) = (0.016, 0.02);
/// Around the pointer, on whole-display captures that show it, changes do not count.
const POINTER_RADIUS: isize = 2;

/// A click checked and about to be sent, or held back.
pub struct PlannedClick {
    id: u32,
    step: u32,
    dsl: String,
    at: (f64, f64),
    observed: (u64, u64),
    preclick: Option<(u64, u64)>,
    target_change: Option<f32>,
    decided_ms: u64,
    /// For the agent when held back; for the trace otherwise.
    reason: Option<String>,
    /// The screen right before the click.
    look: Option<LumaGrid>,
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

/// Checks the clicks of a run. One per run.
pub struct ClickGuard {
    /// `None`: only clicks that follow another input of the same reply are guarded.
    guard: Option<bool>,
    next_id: u32,
    reply: u32,
    /// Where this reply clicked so far.
    clicked: Vec<(f64, f64)>,
    /// When this reply's latest input was sent.
    last_input: Option<Instant>,
    /// Where the run's last click left the pointer, now and in the screenshot this reply is planned on.
    pointer: Option<(f64, f64)>,
    pointer_seen: Option<(f64, f64)>,
    /// The screen before each target was clicked, with the pointer elsewhere.
    looks: Vec<((f64, f64), LumaGrid)>,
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

/// Share of the cells within `radius` of `at` that differ by more than `delta` between `a` and `b`,
/// cells in `mask` left out.
fn area_change(a: &LumaGrid, b: &LumaGrid, at: (f64, f64), radius: isize, mask: &MotionMask, delta: u8) -> f32 {
    if a.cols != b.cols || a.rows != b.rows || a.samples.len() != b.samples.len() {
        return 1.0;
    }
    let (cx, cy) = cell_of(a, at);
    let (mut total, mut changed) = (0u32, 0u32);
    for y in cy - radius..=cy + radius {
        for x in cx - radius..=cx + radius {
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

/// The share of the target's surroundings that is plainly new, when a layer was drawn over the
/// target that hardly differs from what was there.
fn layer_over(a: &LumaGrid, b: &LumaGrid, at: (f64, f64), mask: &MotionMask) -> Option<f32> {
    let near = area_change(a, b, at, LAYER_RADIUS, mask, CHANGE_DELTA);
    (near >= LAYER_NEAR_SHARE && area_change(a, b, at, AREA_RADIUS, mask, LAYER_DELTA) >= LAYER_AREA_SHARE).then_some(near)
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

/// More of the picture differs than a window at rest shows from one look to the next.
fn changed_plainly(a: &LumaGrid, b: &LumaGrid) -> bool {
    let cells = a.samples.iter().zip(&b.samples).filter(|(x, y)| x.abs_diff(**y) > CHANGE_DELTA).count();
    a.samples.len() != b.samples.len() || cells * 10 > a.samples.len()
}

fn moved(a: &CaptureMapping, b: &CaptureMapping) -> bool {
    (a.target_rect.x - b.target_rect.x).abs() > 0.5 || (a.target_rect.y - b.target_rect.y).abs() > 0.5
}

impl ClickGuard {
    pub fn new(guard: Option<bool>) -> Self {
        Self {
            guard,
            next_id: 1,
            reply: 0,
            clicked: Vec::new(),
            last_input: None,
            pointer: None,
            pointer_seen: None,
            looks: Vec::new(),
            stale: Vec::new(),
        }
    }

    /// Whether the next click is held back if its target changed. The agent has not seen what the
    /// earlier inputs of the same reply did.
    fn guards(&self) -> bool {
        self.guard.unwrap_or(self.last_input.is_some())
    }

    /// The agent is shown a new screen for its next reply.
    pub fn observed(&mut self) {
        self.reply += 1;
        self.pointer_seen = self.pointer;
        self.clicked.clear();
        self.last_input = None;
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
        let guard = self.guards();
        // Otherwise the animation would pass for a changed target. (The executor does the same
        // before any input: this only does it earlier.)
        learn_if_unknown(platform, ctx).await;
        let at = ctx.mapping.to_fraction(*x, *y, ctx.coord_space);
        let at = (at.x, at.y);
        // Only what keeps moving: a popup that appeared once is a change.
        let mut mask = ctx
            .watch
            .ambient()
            .filter(|a| a.is_ready())
            .and_then(|a| a.repeating_mask())
            .unwrap_or_else(|| MotionMask::for_grid(&observed.luma));
        let mut planned = PlannedClick {
            id: self.next_id,
            step,
            dsl: action.to_dsl(),
            at,
            observed: (observed.seq, observed.timestamp_ms),
            preclick: None,
            target_change: None,
            decided_ms,
            reason: None,
            look: None,
            mapping: None,
        };
        self.next_id += 1;

        let capture = || platform.capture(&ctx.target, ctx.max_image_width, ctx.jpeg_quality);
        let Ok(mut now) = capture().await else {
            planned.reason = Some("the screen could not be captured before the click: sent unchecked".into());
            return ClickCheck::Send(planned);
        };
        ctx.watch.saw(&now.luma);
        if pointer_shown(&ctx.target, ctx.mode) {
            // The pointer itself moves to the target and is part of the picture.
            let (cx, cy) = cell_of(&now.luma, at);
            mask.mark_disc(cx, cy, POINTER_RADIUS);
            if let Ok(p) = platform.cursor_position() {
                let f = now.mapping.to_norm1000(p);
                let (px, py) = cell_of(&now.luma, (f.x / 1000.0, f.y / 1000.0));
                mask.mark_disc(px, py, POINTER_RADIUS);
            }
        }
        // Pressed again on purpose: its own reaction is no reason to hold it back.
        let again = self.clicked.iter().any(|&p| near(p, at));
        let follows = self.last_input.is_some();
        let layer = |now: &CapturedFrame, mask: &MotionMask| {
            if follows { layer_over(&observed.luma, &now.luma, at, mask) } else { None }
        };
        // The pointer was on the target in the screenshot: how the target looked without it.
        let without_pointer = self
            .pointer_seen
            .filter(|&p| near(p, at))
            .and_then(|_| self.looks.iter().find(|(p, _)| near(*p, at)))
            .map(|(_, look)| look);
        let differs = |from: &LumaGrid, now: &CapturedFrame, mask: &MotionMask| {
            area_change(from, &now.luma, at, AREA_RADIUS, mask, CHANGE_DELTA) >= TARGET_CHANGED_SHARE
                || (follows && layer_over(from, &now.luma, at, mask).is_some())
        };
        let changed = |now: &CapturedFrame, mask: &MotionMask| {
            !same_window(&observed.mapping, &now.mapping)
                || (!again
                    && differs(&observed.luma, now, mask)
                    && without_pointer.is_none_or(|look| differs(look, now, mask)))
        };
        if guard
            && !again
            && let Some(sent) = self.last_input
        {
            // What the input before it opens may not be drawn yet. The last look starts once the time
            // is up: a slow capture shows the screen as it was when it began.
            let mut last_look = false;
            while !last_look && !changed(&now, &mask) {
                tokio::time::sleep(Duration::from_millis(FOLLOW_LOOK_MS)).await;
                last_look = sent.elapsed() >= Duration::from_millis(FOLLOW_MS);
                if let Ok(f) = capture().await {
                    now = f;
                }
            }
        }
        // A click on this target was held back in the last reply because its area had changed.
        let changed_again = self.stale.iter().any(|&(p, r)| r + 1 == self.reply && near(p, at));
        // Too little of an animation may have been learned (a quick model, a slow computer). Before
        // holding the click back, look whether the area just keeps moving: that is no change.
        if guard && !changed_again && same_window(&observed.mapping, &now.mapping) && changed(&now, &mask) {
            let none = MotionMask::for_grid(&now.luma);
            let mut moving = AmbientModel::default();
            moving.learn(&now.luma);
            let mut still = 0;
            for _ in 0..MOVING_LOOKS {
                tokio::time::sleep(Duration::from_millis(MOVING_LOOK_MS)).await;
                let Ok(f) = capture().await else { continue };
                ctx.watch.saw(&f.luma);
                moving.learn(&f.luma);
                let moved = area_change(&now.luma, &f.luma, at, AREA_RADIUS, &none, MOTION_DELTA) > 0.0;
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
            }
        }
        planned.preclick = Some((now.seq, now.timestamp_ms));
        planned.look = Some(now.luma.clone());

        // Why the click is held back, and whether that is for a new window size or scale.
        let mut hold: Option<(String, bool)> = None;
        if !same_window(&observed.mapping, &now.mapping) {
            let why = format!(
                "the window changed size or scale since the screenshot ({:.0}x{:.0} at {:.2}x, now {:.0}x{:.0} at {:.2}x)",
                observed.mapping.target_rect.width,
                observed.mapping.target_rect.height,
                observed.mapping.scale_factor,
                now.mapping.target_rect.width,
                now.mapping.target_rect.height,
                now.mapping.scale_factor
            );
            hold = Some((why, true));
            if guard {
                // The next look must not show the old picture, or the new one cut off.
                tokio::time::sleep(Duration::from_millis(FOLLOW_MS)).await;
                for _ in 0..RESIZED_LOOKS {
                    let Ok(f) = capture().await else { break };
                    let rests = same_window(&now.mapping, &f.mapping) && !changed_plainly(&now.luma, &f.luma);
                    now = f;
                    if rests {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(MOVING_LOOK_MS)).await;
                }
            }
        } else {
            let change = area_change(&observed.luma, &now.luma, at, AREA_RADIUS, &mask, CHANGE_DELTA);
            planned.target_change = Some(change);
            if !changed(&now, &mask) {
                if change >= TARGET_CHANGED_SHARE && !again {
                    planned.reason = Some("the target looks as it did before the pointer was on it: sent".into());
                }
            } else if changed_again {
                planned.reason = Some(format!(
                    "the area around the target changed again ({:.0}%) after a fresh look: it changes by itself; sent",
                    change * 100.0
                ));
            } else if let Some(near) = layer(&now, &mask).filter(|_| !again && change < TARGET_CHANGED_SHARE) {
                let why = format!(
                    "the area around the target changed since the screenshot (something new is drawn there, {:.0}% of the surroundings differ): the target may be covered",
                    near * 100.0
                );
                hold = Some((why, false));
            } else {
                let why = format!(
                    "the area around the target changed since the screenshot ({:.0}% of it differs): the target may have moved, changed or been covered",
                    change * 100.0
                );
                hold = Some((why, false));
            }
            if hold.is_none() && moved(&observed.mapping, &now.mapping) {
                if guard {
                    planned.mapping = Some(now.mapping);
                }
                planned.reason = Some(format!(
                    "the window moved by ({:.0}, {:.0}) since the screenshot{}",
                    now.mapping.target_rect.x - observed.mapping.target_rect.x,
                    now.mapping.target_rect.y - observed.mapping.target_rect.y,
                    if guard { ": sent at its new position" } else { "" }
                ));
            }
        }
        match hold {
            Some((why, new_layout)) if guard => {
                if !new_layout {
                    self.stale.push((at, self.reply));
                }
                // The change is not the screen's own animation: do not let it hide reactions.
                ctx.watch.discard_learning(new_layout);
                planned.reason = Some(why);
                ClickCheck::Hold(planned)
            }
            Some((why, _)) => {
                planned.reason = Some(format!("guard off; would not send: {why}"));
                ClickCheck::Send(planned)
            }
            None => ClickCheck::Send(planned),
        }
    }

    /// A click held back: recorded, nothing sent.
    pub fn held(&mut self, planned: PlannedClick, trace: Option<&mut TestTraceRecorder>) {
        record_click(&planned, false, None, self.guards(), trace);
    }

    /// An input was handed to the OS with `outcome`; `planned` if it was a click that was checked.
    pub fn sent(&mut self, planned: Option<PlannedClick>, outcome: &ActionOutcome, trace: Option<&mut TestTraceRecorder>) {
        let guard = self.guards();
        self.last_input = Some(Instant::now());
        let Some(mut planned) = planned else { return };
        if !outcome.ok || outcome.blocked {
            planned.reason = Some(outcome.error.clone().unwrap_or_else(|| "the click failed".into()));
            record_click(&planned, false, None, guard, trace);
            return;
        }
        self.clicked.push(planned.at);
        if !self.pointer.is_some_and(|p| near(p, planned.at))
            && let Some(look) = planned.look.take()
        {
            self.looks.retain(|(p, _)| !near(*p, planned.at));
            self.looks.push((planned.at, look));
        }
        self.pointer = Some(planned.at);
        record_click(&planned, true, Some(unix_ms()), guard, trace);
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
            sent,
            reason: p.reason.clone(),
            guard,
            decided_ms: p.decided_ms,
            sent_ms,
        });
    }
}
