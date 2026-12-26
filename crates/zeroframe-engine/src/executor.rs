use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use zeroframe_core::{
    BackgroundInput, CaptureMapping, CaptureTarget, CapturedFrame, ChangeDetector, CoordSpace,
    CursorSpeed, ExecutionMode, Point, StableDetector, TargetWindow, TestTraceRecorder, TraceEvent,
    WaitBudget,
};
use zeroframe_core::motion::{MotionMask, change_score};
use zeroframe_dsl::{Action, DEFAULT_WAIT_CHANGE_MS};
use zeroframe_platform::{DesktopPlatform, PlatformError, pin_target, resolve_target_window};
use serde::Serialize;

use crate::review::is_another_screen;
use crate::screen::{FURTHER_CHANGE_MS, Reacted, ScreenWatch};

#[derive(Debug, Clone)]
pub struct ExecutionContext {
    pub mode: ExecutionMode,
    pub coord_space: CoordSpace,
    pub cursor_speed: CursorSpeed,
    pub typing_interval_us: u64,
    pub target: CaptureTarget,
    pub max_image_width: u32,
    pub jpeg_quality: u8,
    pub mapping: CaptureMapping,
    /// Screen before the latest input and its own animation; share one per target and session.
    pub watch: ScreenWatch,
}

#[derive(Debug, Clone, Serialize)]
pub struct ActionOutcome {
    pub dsl: String,
    pub ok: bool,
    pub exec_ms: u64,
    pub wait_saved_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Input was refused because it could have reached another app. The run must stop.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub blocked: bool,
    /// Screenshot taken by a `checkpoint`.
    #[serde(skip)]
    pub keyframe: Option<Keyshot>,
}

/// A captured frame that prints as its size.
#[derive(Clone)]
pub struct Keyshot(pub Box<CapturedFrame>);

impl std::fmt::Debug for Keyshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Keyshot({}x{}, {} bytes)", self.0.width, self.0.height, self.0.jpeg.len())
    }
}

impl ActionOutcome {
    /// One line for the model: what was sent and what actually happened.
    pub fn history_line(&self) -> String {
        match (&self.error, &self.note) {
            (Some(e), _) => format!("{} -> FAILED: {e}", self.dsl),
            (None, Some(n)) => format!("{} -> {n}", self.dsl),
            (None, None) => format!("{} -> ok", self.dsl),
        }
    }
}

/// Prefix of the error returned when foreground input was refused.
pub const INPUT_BLOCKED: &str = "input not sent";

#[derive(Debug, Clone, Serialize)]
pub struct BatchOutcome {
    pub outcomes: Vec<ActionOutcome>,
    pub total_ms: u64,
    pub stopped: bool,
    pub terminal: Option<String>,
    pub failed_reason: Option<String>,
    pub checkpoints: Vec<String>,
    /// Whether the window visibly reacted to the input in this batch (background mode and
    /// auto-fallback foreground bursts).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screen_changed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// True if `Auto` mode tried background input first, saw no visible reaction, and degraded
    /// to a brief foreground burst for this batch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub degraded_to_foreground: bool,
    /// The concrete execution mode that actually delivered this batch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_mode: Option<ExecutionMode>,
}

/// Shown when background input was delivered but the window did not visibly react.
pub const BACKGROUND_NO_EFFECT_HINT: &str = "The window did not visibly react to background input. \
If that is unexpected, this game may only read hardware-level input: rerun in foreground mode \
(`--foreground`, or `desktop_set_mode` with mode=foreground), which takes over the mouse and keyboard.";

/// Shown when the picture changed after background input, but goes on changing just as much without.
pub const SCREEN_CHANGES_BY_ITSELF_HINT: &str = "Cannot tell whether the window reacted: its picture keeps \
changing by itself. Look at it before sending more; if nothing came of the input, this app may only take \
input in foreground mode.";

/// Shown when nothing came of background input in a window that has taken such input before.
pub const TOOK_IT_BEFORE_HINT: &str = "Nothing visible happened, although this window took such input \
before. It was sent once and not repeated: look at the window before sending it again.";

/// Shown when only a few characters' worth of the picture changed after background input.
pub const SMALL_CHANGE_HINT: &str = "Only a small part of the picture changed. That may be what the input \
did, so it was not repeated: look at the window before sending it again. If nothing came of it, this app \
may only take input in foreground mode.";

/// Shown when neither background nor foreground input changed anything.
pub const NO_EFFECT_EITHER_WAY_HINT: &str = "The window did not visibly react, neither in the background \
nor in the foreground. Look at it before sending more: the target may be wrong, or the app may be busy.";

/// How long a window may take to show anything at all before its silence counts as ignoring
/// background input. Input is sent a second time then, so being hasty here means that a button
/// is pressed twice in an app that only took a moment to answer.
const SILENT_FOR: Duration = Duration::from_millis(2000);

/// Longest untouched time compared with the time after an input.
const CONTROL_MS: u64 = 1000;

/// Why a run ends when nothing it sent in background mode ever showed: that is no fault of the app.
pub fn background_input_ignored(steps: u32) -> String {
    format!(
        "NOT CONFIRMED: the window showed no reaction to any input in {steps} steps. It seems to take input only from the real mouse and keyboard, which background mode never touches. Rerun with `--foreground` (it takes over the mouse and keyboard, best on a computer nobody is using)"
    )
}

/// Lock the session onto one window and make sure the execution mode can work with it.
pub async fn bind_target(
    platform: &Arc<dyn DesktopPlatform>,
    target: &CaptureTarget,
    mode: ExecutionMode,
) -> anyhow::Result<CaptureTarget> {
    if mode.starts_in_background() && !target.is_window() {
        anyhow::bail!(NO_BACKGROUND_WINDOW);
    }
    Ok(pin_target(platform.as_ref(), target).await?)
}

const NO_BACKGROUND_WINDOW: &str = "background-first mode operates one window, but none is selected. \
Pass a window (`--window <title>` / `--window-id <id>`, or `window_id` over MCP; list them with \
`zeroframe windows` / `desktop_windows`). To control the whole desktop with the real mouse, use \
foreground mode.";

/// Ensure a resolved target window is brought to the foreground before HID input injection.
/// No-op in DryRun/Guide/Background/Auto modes or when the target window is already focused (0 ms overhead).
pub async fn ensure_target_focused(
    platform: &Arc<dyn DesktopPlatform>,
    window: Option<&TargetWindow>,
    mode: ExecutionMode,
) {
    if mode != ExecutionMode::Foreground {
        return;
    }
    if let Some(win) = window
        && !win.is_focused
        && platform.focus_window(win.window_id, win.pid).await.is_ok()
    {
        // Give engines like Unity enough time to wake from background throttling before the
        // first foreground click lands.
        tokio::time::sleep(Duration::from_millis(90)).await;
    }
}

pub fn keep_focus_enabled() -> bool {
    std::env::var("ZEROFRAME_KEEP_FOCUS")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

fn human_yield_enabled() -> bool {
    if let Ok(v) = std::env::var("ZEROFRAME_HUMAN_YIELD")
        && matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        )
    {
        return false;
    }
    true
}

const HUMAN_POINTER_YIELD_PX: f64 = 64.0;

/// Manages a short, non-intrusive foreground input burst on a target window.
///
/// - No-op when `active_mode != ExecutionMode::Foreground` (0 ms overhead, never touches focus or
///   cursor in background mode).
/// - Snapshots the user's current foreground window right before the first input action (never
///   while the LLM is thinking or waiting).
/// - Focuses the target window only for the brief input burst, propagating `PermissionDenied`
///   without stealing focus.
/// - Yields immediately (`Err(...)`) if the user physically moves the mouse (`> 64 px`,
///   `ZEROFRAME_HUMAN_YIELD=0` opt-out) or switches away from the target window mid-burst.
/// - Restores the user's previous foreground window in `finish()` unless `keep_focus` is enabled
///   or the user switched windows themselves.
#[derive(Debug, Default)]
pub struct ForegroundBurst {
    active: bool,
    keep_focus: bool,
    prev_focus: Option<(u64, u32)>,
    target_pid: Option<u32>,
    track_human_yield: bool,
    expected_cursor: Option<Point>,
    inputs_sent: u32,
}

impl ForegroundBurst {
    pub fn new(keep_focus: bool) -> Self {
        Self {
            keep_focus,
            ..Self::default()
        }
    }

    pub fn from_env() -> Self {
        Self::new(keep_focus_enabled())
    }

    /// Arm physical cursor movement detection before a non-input action (such as `wait`) inside a
    /// turn or batch, without focusing any window.
    pub fn arm_cursor_watch(
        &mut self,
        platform: &Arc<dyn DesktopPlatform>,
        active_mode: ExecutionMode,
    ) {
        if active_mode != ExecutionMode::Foreground || self.expected_cursor.is_some() {
            return;
        }
        self.track_human_yield = human_yield_enabled();
        if self.track_human_yield {
            self.expected_cursor = platform.cursor_position().ok();
        }
    }

    /// Check whether the user physically moved the mouse (`> 64 px`) since our last snapshot.
    pub fn check_human_yield(
        &self,
        platform: &Arc<dyn DesktopPlatform>,
    ) -> Result<(), String> {
        if self.track_human_yield
            && let (Some(prev), Ok(now)) = (self.expected_cursor, platform.cursor_position())
        {
            let moved = ((now.x - prev.x).powi(2) + (now.y - prev.y).powi(2)).sqrt();
            if moved > HUMAN_POINTER_YIELD_PX {
                return Err(format!(
                    "{INPUT_BLOCKED}: user moved the mouse ({moved:.0} px) — yielding control (human input active)"
                ));
            }
        }
        Ok(())
    }

    /// Call immediately before executing an input action.
    pub async fn before_input(
        &mut self,
        platform: &Arc<dyn DesktopPlatform>,
        target: &CaptureTarget,
        active_mode: ExecutionMode,
    ) -> Result<(), String> {
        if active_mode != ExecutionMode::Foreground {
            return Ok(());
        }
        // Check if the user moved the mouse since we armed/completed the previous action.
        self.check_human_yield(platform)?;

        // If we already borrowed focus earlier in this burst and the user manually switched away
        // to another app, yield cleanly instead of wrestling focus back from them.
        if self.active
            && self.inputs_sent > 0
            && let Some(tp) = self.target_pid
            && platform.foreground_pid() != Some(tp)
        {
            return Err(format!(
                "{INPUT_BLOCKED}: user switched away from the target window — yielding control (human input active)"
            ));
        }

        if !self.active {
            let win = resolve_target_window(platform.as_ref(), target).ok().flatten();
            if !self.keep_focus {
                self.prev_focus = capture_user_focus(platform, win.as_ref(), ExecutionMode::Foreground);
            }
            self.target_pid = win.as_ref().map(|w| w.pid);
            if let Some(ref w) = win
                && platform.foreground_pid() != Some(w.pid)
            {
                match platform.focus_window(w.window_id, w.pid).await {
                    Ok(()) => {
                        tokio::time::sleep(Duration::from_millis(90)).await;
                        self.active = true;
                    }
                    Err(e @ PlatformError::PermissionDenied(_)) => {
                        return Err(e.to_string());
                    }
                    Err(_) => {
                        // Let `guard_foreground` produce the standard blocked error message.
                        return Ok(());
                    }
                }
            } else {
                self.active = true;
            }
            self.track_human_yield = human_yield_enabled();
            if self.track_human_yield {
                self.expected_cursor = platform.cursor_position().ok();
            }
        }
        Ok(())
    }

    /// Call immediately after executing an input action to refresh the expected cursor location.
    pub fn after_input(&mut self, platform: &Arc<dyn DesktopPlatform>) {
        if !self.active {
            return;
        }
        self.inputs_sent += 1;
        if self.track_human_yield {
            self.expected_cursor = platform.cursor_position().ok();
        }
    }

    /// End the foreground burst and hand focus back to the user's previous window (unless
    /// `keep_focus` is set or the user switched windows themselves).
    pub async fn finish(&mut self, platform: &Arc<dyn DesktopPlatform>) {
        if self.active {
            restore_user_focus(platform, self.prev_focus.take(), self.target_pid).await;
        }
        self.active = false;
        self.prev_focus = None;
        self.target_pid = None;
        self.expected_cursor = None;
        self.inputs_sent = 0;
    }
}

/// Snapshot the user's current foreground window before a foreground batch so focus can be
/// returned once the batch (and post-action screenshot) finishes.
pub fn capture_user_focus(
    platform: &Arc<dyn DesktopPlatform>,
    target: Option<&TargetWindow>,
    mode: ExecutionMode,
) -> Option<(u64, u32)> {
    if mode != ExecutionMode::Foreground || keep_focus_enabled() {
        return None;
    }
    let (fg_id, fg_pid) = platform.foreground_window()?;
    if let Some(win) = target
        && (win.window_id == fg_id || win.pid == fg_pid)
    {
        return None;
    }
    Some((fg_id, fg_pid))
}

/// Hand keyboard focus back to the user's previous window after a foreground batch if the target
/// window is still the active one (never overrides if the user switched windows themselves).
pub async fn restore_user_focus(
    platform: &Arc<dyn DesktopPlatform>,
    previous: Option<(u64, u32)>,
    target_pid: Option<u32>,
) {
    let Some((prev_id, prev_pid)) = previous else {
        return;
    };
    if let Some(tp) = target_pid
        && platform.foreground_pid() != Some(tp)
    {
        return;
    }
    let _ = platform.focus_window(prev_id, prev_pid).await;
}

pub async fn execute_batch(
    platform: &Arc<dyn DesktopPlatform>,
    ctx: &ExecutionContext,
    actions: &[Action],
    credit: &mut WaitBudget,
    stop: &AtomicBool,
    step: u32,
    trace: Option<&mut TestTraceRecorder>,
) -> BatchOutcome {
    execute_batch_with_focus(
        platform,
        ctx,
        actions,
        credit,
        stop,
        step,
        trace,
        keep_focus_enabled(),
    )
    .await
}

/// Like [`execute_batch`], with explicit control over whether a foreground fallback burst keeps
/// focus on the target window afterwards (default `false` restores the user's previous window).
#[allow(clippy::too_many_arguments)]
pub async fn execute_batch_with_focus(
    platform: &Arc<dyn DesktopPlatform>,
    ctx: &ExecutionContext,
    actions: &[Action],
    credit: &mut WaitBudget,
    stop: &AtomicBool,
    step: u32,
    mut trace: Option<&mut TestTraceRecorder>,
    keep_focus: bool,
) -> BatchOutcome {
    if ctx.mode == ExecutionMode::Auto {
        let bg_ctx = ExecutionContext {
            mode: ExecutionMode::Background,
            ..ctx.clone()
        };
        let mut bg = execute_single_batch(
            platform,
            &bg_ctx,
            actions,
            credit,
            stop,
            step,
            trace.as_deref_mut(),
            None,
            false,
        )
        .await;
        bg.effective_mode = Some(ExecutionMode::Background);
        if bg.screen_changed == Some(true) {
            ctx.watch.background_showed(actions, true);
        }
        let silent_so_far = bg.screen_changed == Some(false)
            && !bg.stopped
            && bg.terminal.is_none()
            && bg.outcomes.iter().all(|o| o.ok);
        if !silent_so_far {
            return bg;
        }
        if !ctx.watch.silence_would_tell(actions) {
            bg.hint = Some(TOOK_IT_BEFORE_HINT.into()).filter(|_| ctx.watch.has_proof());
            return bg;
        }
        // The batch is sent again below, so be sure that the window did not take it.
        match watch_for_reaction(platform, &bg_ctx, stop).await.map(|(reacted, _)| reacted) {
            Some(Reacted::No) => ctx.watch.background_showed(actions, false),
            Some(Reacted::Yes) => {
                ctx.watch.background_showed(actions, true);
                bg.screen_changed = Some(true);
                bg.hint = None;
                return bg;
            }
            Some(Reacted::Barely) => {
                bg.screen_changed = None;
                bg.hint = Some(SMALL_CHANGE_HINT.into());
                return bg;
            }
            Some(Reacted::CannotTell) => {
                bg.screen_changed = None;
                bg.hint = Some(SCREEN_CHANGES_BY_ITSELF_HINT.into());
                return bg;
            }
            None => {
                bg.stopped = stop.load(Ordering::Relaxed);
                return bg;
            }
        }

        // Background input demonstrably had no visible effect: degrade to a brief foreground burst
        // that restores the user's previous foreground window & cursor right after this batch.
        tracing::info!(
            "background batch produced no visible reaction; automatically degrading to gentle foreground burst"
        );
        let fg_ctx = ExecutionContext {
            mode: ExecutionMode::Foreground,
            ..ctx.clone()
        };
        let mut burst = ForegroundBurst::new(keep_focus);
        let mut fg = execute_single_batch(
            platform,
            &fg_ctx,
            actions,
            credit,
            stop,
            step,
            trace.as_deref_mut(),
            Some(&mut burst),
            true,
        )
        .await;
        burst.finish(platform).await;
        fg.degraded_to_foreground = true;
        fg.effective_mode = Some(ExecutionMode::Foreground);
        match fg.screen_changed {
            Some(true) => fg.hint = None,
            Some(false) => fg.hint = Some(NO_EFFECT_EITHER_WAY_HINT.into()),
            None => {}
        }
        return fg;
    }

    let mut res = execute_single_batch(
        platform,
        ctx,
        actions,
        credit,
        stop,
        step,
        trace,
        None,
        false,
    )
    .await;
    res.effective_mode = Some(ctx.mode);
    res
}

#[allow(clippy::too_many_arguments)]
async fn execute_single_batch(
    platform: &Arc<dyn DesktopPlatform>,
    ctx: &ExecutionContext,
    actions: &[Action],
    credit: &mut WaitBudget,
    stop: &AtomicBool,
    step: u32,
    mut trace: Option<&mut TestTraceRecorder>,
    mut burst: Option<&mut ForegroundBurst>,
    check_reaction_in_foreground: bool,
) -> BatchOutcome {
    let started = Instant::now();
    let mut outcomes = Vec::with_capacity(actions.len());
    let mut stopped = false;
    let mut terminal = None;
    let mut failed_reason = None;
    let mut checkpoints = Vec::new();

    let sends_input = actions.iter().any(Action::is_input) && is_live(ctx.mode);
    // The screen before the input, if nothing is known yet of how it moves by itself.
    let mut untouched = None;
    if sends_input {
        ctx.watch.new_batch();
        // Know what the screen looked like right before the input, and how it animates by itself,
        // so waits and the reaction check below are not fooled by background animation.
        let waits = actions
            .iter()
            .any(|a| matches!(a, Action::WaitChange { .. } | Action::WaitStable { .. }));
        if waits && !ctx.watch.has_ambient() {
            learn_animation(platform, ctx, 4).await;
        } else if let Some(luma) = grab_luma(platform, ctx).await {
            ctx.watch.saw(&luma);
            if !ctx.watch.has_ambient() {
                untouched = Some((luma, Instant::now()));
            }
        }
    }

    let track_human_yield =
        burst.is_none() && ctx.mode == ExecutionMode::Foreground && human_yield_enabled();
    let mut expected_cursor = if track_human_yield {
        platform.cursor_position().ok()
    } else {
        None
    };

    for (idx, action) in actions.iter().enumerate() {
        if stop.load(Ordering::Relaxed) {
            stopped = true;
            break;
        }
        if let Some(ref mut b) = burst {
            if action.is_input() {
                if let Err(reason) = b.before_input(platform, &ctx.target, ctx.mode).await {
                    outcomes.push(ActionOutcome {
                        dsl: action.to_dsl(),
                        ok: false,
                        exec_ms: 0,
                        wait_saved_ms: 0,
                        note: None,
                        error: Some(reason.clone()),
                        blocked: true,
                        keyframe: None,
                    });
                    failed_reason = Some(reason);
                    stopped = true;
                    break;
                }
            } else {
                b.arm_cursor_watch(platform, ctx.mode);
            }
        } else if track_human_yield
            && idx > 0
            && action.is_input()
            && let (Some(prev), Ok(now)) = (expected_cursor, platform.cursor_position())
        {
            let moved = ((now.x - prev.x).powi(2) + (now.y - prev.y).powi(2)).sqrt();
            if moved > HUMAN_POINTER_YIELD_PX {
                let reason = format!(
                    "{INPUT_BLOCKED}: user moved the mouse ({:.0} px) — yielding control (human input active)",
                    moved
                );
                outcomes.push(ActionOutcome {
                    dsl: action.to_dsl(),
                    ok: false,
                    exec_ms: 0,
                    wait_saved_ms: 0,
                    note: None,
                    error: Some(reason.clone()),
                    blocked: true,
                    keyframe: None,
                });
                failed_reason = Some(reason);
                stopped = true;
                break;
            }
        }
        let outcome = execute_action(
            platform,
            ctx,
            action,
            credit,
            stop,
            step,
            trace.as_deref_mut(),
        )
        .await;
        if action.is_input() {
            if let Some(ref mut b) = burst {
                b.after_input(platform);
            } else if track_human_yield {
                expected_cursor = platform.cursor_position().ok();
            }
        }

        if let Action::Checkpoint { label } = action {
            checkpoints.push(label.clone());
        }
        match action {
            Action::Done { summary } => terminal = Some(summary.clone()),
            Action::Fail { reason } => {
                failed_reason = Some(reason.clone());
                terminal = Some(format!("FAIL: {reason}"));
            }
            _ => {}
        }

        let stop_here = !outcome.ok || action.is_terminal();
        outcomes.push(outcome);
        if stop_here {
            break;
        }
        // A wait ends early when it is stopped, also when nothing comes after it.
        if stop.load(Ordering::Relaxed) {
            stopped = true;
            break;
        }
    }

    let mut hint = None;
    let screen_changed = if (ctx.mode == ExecutionMode::Background || check_reaction_in_foreground)
        && sends_input
        && !stopped
        && outcomes.iter().all(|o| o.ok)
    {
        let mut changed = None;
        // Give the game a few frames to draw its reaction.
        for _ in 0..4 {
            tokio::time::sleep(Duration::from_millis(40)).await;
            if let Some(after) = grab_luma(platform, ctx).await {
                ctx.watch.saw(&after);
                changed = ctx.watch.reacted(&after);
                if changed.is_none() {
                    hint = Some(SCREEN_CHANGES_BY_ITSELF_HINT.to_string());
                }
                if changed == Some(true) {
                    if let Some((before, at)) = &untouched
                        && changes_as_much_untouched(platform, ctx, before, &after, at.elapsed()).await
                    {
                        changed = None;
                        hint = Some(SCREEN_CHANGES_BY_ITSELF_HINT.to_string());
                    } else {
                        hint = None;
                    }
                    break;
                }
            }
        }
        changed
    } else {
        None
    };

    let no_effect_hint = (ctx.mode == ExecutionMode::Background && screen_changed == Some(false))
        .then(|| BACKGROUND_NO_EFFECT_HINT.to_string());

    BatchOutcome {
        outcomes,
        total_ms: started.elapsed().as_millis() as u64,
        stopped,
        terminal,
        failed_reason,
        checkpoints,
        screen_changed,
        hint: hint.or(no_effect_hint),
        degraded_to_foreground: false,
        effective_mode: None,
    }
}

/// Watch the window until it shows any reaction to the input just sent, however small, or has shown
/// none for [`SILENT_FOR`]. Returns what was seen and the last picture; `None` if the run was stopped
/// or the window could not be seen.
pub(crate) async fn watch_for_reaction(
    platform: &Arc<dyn DesktopPlatform>,
    ctx: &ExecutionContext,
    stop: &AtomicBool,
) -> Option<(Reacted, CapturedFrame)> {
    let mut end = Instant::now() + SILENT_FOR;
    let mut a_little = false;
    loop {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        let frame = platform
            .capture(&ctx.target, ctx.max_image_width, ctx.jpeg_quality)
            .await
            .ok()?;
        ctx.watch.saw(&frame.luma);
        let shown = ctx.watch.shown(&frame.luma)?;
        if shown == Reacted::Barely && !a_little {
            // Often the first picture of a bigger change, which takes a few more to be sure of. If
            // it goes away again, as a button lighting up does, it was a reaction all the same.
            a_little = true;
            end = Instant::now() + Duration::from_millis(300);
        }
        if matches!(shown, Reacted::Yes | Reacted::CannotTell) || Instant::now() >= end {
            let shown = if a_little && shown == Reacted::No { Reacted::Barely } else { shown };
            return Some((shown, frame));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Whether the picture goes on changing without input about as much as it did from `before` to
/// `after`, over the same `time`. Then that change says nothing about the input.
async fn changes_as_much_untouched(
    platform: &Arc<dyn DesktopPlatform>,
    ctx: &ExecutionContext,
    before: &zeroframe_core::LumaGrid,
    after: &zeroframe_core::LumaGrid,
    time: Duration,
) -> bool {
    tokio::time::sleep(time.min(Duration::from_millis(CONTROL_MS))).await;
    let Some(later) = grab_luma(platform, ctx).await else { return false };
    let none = MotionMask::for_grid(after);
    let changed = |a, b| change_score(a, b, &none).outside;
    changed(after, &later) * 2 >= changed(before, after)
}

async fn grab_luma(
    platform: &Arc<dyn DesktopPlatform>,
    ctx: &ExecutionContext,
) -> Option<zeroframe_core::LumaGrid> {
    platform
        .capture(&ctx.target, ctx.max_image_width, ctx.jpeg_quality)
        .await
        .ok()
        .map(|f| f.luma)
}

fn is_live(mode: ExecutionMode) -> bool {
    mode.is_live()
}

/// If nothing is known yet about how this screen animates by itself (the model answered before
/// enough frames were seen), watch it briefly before an input changes it.
pub(crate) async fn learn_if_unknown(platform: &Arc<dyn DesktopPlatform>, ctx: &ExecutionContext) {
    if ctx.watch.is_learning() && !ctx.watch.has_ambient() {
        for _ in 0..2 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if let Some(luma) = grab_luma(platform, ctx).await {
                ctx.watch.saw(&luma);
            }
        }
    }
}

/// Watch the untouched screen for a moment to learn what it animates by itself.
pub async fn learn_animation(platform: &Arc<dyn DesktopPlatform>, ctx: &ExecutionContext, frames: u32) {
    for i in 0..frames {
        if i > 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let Some(luma) = grab_luma(platform, ctx).await else { return };
        if i == 0 {
            ctx.watch.begin(&luma);
        } else {
            ctx.watch.saw(&luma);
        }
    }
}

/// Fewest changed cells that count as a screen change. Whole-display captures include the mouse
/// pointer, which alone changes a couple of dozen cells when it moves.
fn min_change_cells(ctx: &ExecutionContext) -> usize {
    if ctx.target.is_window() { 16 } else { 48 }
}

/// Points an action aims at, in global logical coordinates.
fn pointer_targets(ctx: &ExecutionContext, action: &Action) -> Vec<Point> {
    let at = |x: f64, y: f64| ctx.mapping.to_logical(x, y, ctx.coord_space);
    match action {
        Action::Click { x, y, .. } | Action::Move { x, y } => vec![at(*x, *y)],
        Action::Drag { x1, y1, x2, y2, .. } => vec![at(*x1, *y1), at(*x2, *y2)],
        Action::Scroll { at: Some((x, y)), .. } => vec![at(*x, *y)],
        _ => Vec::new(),
    }
}

fn describe_pid(platform: &Arc<dyn DesktopPlatform>, pid: Option<u32>) -> String {
    let Some(pid) = pid else { return "an unknown window".into() };
    platform
        .list_windows()
        .ok()
        .and_then(|ws| ws.into_iter().find(|w| w.pid == pid))
        .map_or_else(
            || format!("pid {pid}"),
            |w| format!("`{}` ({}, pid {pid})", w.title, w.app_name),
        )
}

/// Foreground input goes to whatever is under the real cursor and to the active app. Before each
/// input make sure that is the target window, otherwise refuse: typing into the user's chat window
/// or clicking another program is far worse than stopping the test.
async fn guard_foreground(
    platform: &Arc<dyn DesktopPlatform>,
    ctx: &ExecutionContext,
    action: &Action,
) -> Result<(), String> {
    let Some(win) = resolve_target_window(platform.as_ref(), &ctx.target).map_err(|e| {
        format!("{INPUT_BLOCKED}: the target window could not be found ({e})")
    })?
    else {
        // A whole-display target has no window to protect.
        return Ok(());
    };
    let mut front = platform.foreground_pid();
    if front != Some(win.pid) {
        if let Err(e @ PlatformError::PermissionDenied(_)) =
            platform.focus_window(win.window_id, win.pid).await
        {
            return Err(e.to_string());
        }
        front = platform.foreground_pid();
    }
    if front != Some(win.pid) {
        return Err(format!(
            "{INPUT_BLOCKED}: the target window `{}` is not the active window ({} is) and could not be brought to the front",
            win.title,
            describe_pid(platform, front)
        ));
    }
    for p in pointer_targets(ctx, action) {
        let at = format!("point ({:.0}, {:.0}) of the target window", p.x, p.y);
        match platform.window_at(p) {
            // Another window of the same app counts as covering, unless it belongs to the target
            // (its own dialog or popup). With only the process known, the process must match.
            Ok(Some((id, pid))) => {
                let ours = if id != 0 {
                    id == win.window_id || platform.is_part_of_window(id, win.window_id)
                } else {
                    pid == win.pid
                };
                if !ours {
                    let by = if pid == win.pid {
                        format!("another window of the same app (window_id={id})")
                    } else {
                        describe_pid(platform, Some(pid))
                    };
                    return Err(format!("{INPUT_BLOCKED}: {at} is covered by {by}"));
                }
            }
            Ok(None) => return Err(format!("{INPUT_BLOCKED}: no window takes clicks at {at}")),
            Err(e) => return Err(format!("{INPUT_BLOCKED}: could not check which window is at {at}: {e}")),
        }
    }
    Ok(())
}

/// The window-level gesture for an action, or `None` if the action sends no input.
fn background_input_for(ctx: &ExecutionContext, action: &Action) -> Option<BackgroundInput> {
    let at = |x: f64, y: f64| ctx.mapping.to_fraction(x, y, ctx.coord_space);
    Some(match action {
        Action::Click { x, y, button, count } => BackgroundInput::Click {
            at: at(*x, *y),
            button: *button,
            count: *count,
        },
        Action::Move { x, y } => BackgroundInput::Move { at: at(*x, *y) },
        Action::MoveRel { dx, dy, steps } => BackgroundInput::MoveRelative {
            dx: *dx,
            dy: *dy,
            steps: *steps,
        },
        Action::Drag { x1, y1, x2, y2, duration_ms } => BackgroundInput::Drag {
            from: at(*x1, *y1),
            to: at(*x2, *y2),
            duration_ms: *duration_ms,
        },
        Action::Scroll { dx, dy, at: pos } => BackgroundInput::Scroll {
            dx: *dx,
            dy: *dy,
            at: pos.map(|(x, y)| at(x, y)),
        },
        Action::Type { text } => BackgroundInput::Text {
            text: text.clone(),
            interval_us: ctx.typing_interval_us,
        },
        Action::Press { keys } => BackgroundInput::Keys { keys: keys.clone(), hold_ms: 16 },
        Action::Hold { keys, duration_ms } => BackgroundInput::Keys {
            keys: keys.clone(),
            hold_ms: *duration_ms,
        },
        Action::KeyDown { key } => BackgroundInput::KeyDown { key: key.clone() },
        Action::KeyUp { key } => BackgroundInput::KeyUp { key: key.clone() },
        _ => return None,
    })
}

async fn send_background(
    platform: &Arc<dyn DesktopPlatform>,
    ctx: &ExecutionContext,
    input: BackgroundInput,
    blocked: &mut bool,
) -> Result<(), String> {
    // Looked up per action so input follows the window if the user moves or resizes it.
    match resolve_target_window(platform.as_ref(), &ctx.target).map_err(|e| e.to_string())? {
        Some(win) => platform
            .background_input(&win, input)
            .await
            .map_err(|e| input_err(e, blocked)),
        None => Err(NO_BACKGROUND_WINDOW.into()),
    }
}

fn input_err(err: PlatformError, blocked: &mut bool) -> String {
    if matches!(err, PlatformError::PermissionDenied(_)) {
        *blocked = true;
    }
    err.to_string()
}

pub async fn execute_action(
    platform: &Arc<dyn DesktopPlatform>,
    ctx: &ExecutionContext,
    action: &Action,
    credit: &mut WaitBudget,
    stop: &AtomicBool,
    step: u32,
    mut trace: Option<&mut TestTraceRecorder>,
) -> ActionOutcome {
    let started = Instant::now();
    let dsl = action.to_dsl();
    let mut saved_ms = 0u64;
    let mut note = None;
    let mut blocked = false;
    let mut keyframe = None;

    let live_input = action.is_input() && is_live(ctx.mode);
    if live_input {
        learn_if_unknown(platform, ctx).await;
        ctx.watch.input();
    }
    let guard = if live_input && ctx.mode == ExecutionMode::Foreground {
        guard_foreground(platform, ctx, action).await
    } else {
        Ok(())
    };

    let res: Result<(), String> = match action {
        _ if guard.is_err() => {
            blocked = true;
            guard.clone()
        }
        Action::Wait { duration_ms } => {
            let (actual, covered) = credit.consume(Duration::from_millis(*duration_ms));
            saved_ms = covered.as_millis() as u64;
            if !actual.is_zero() {
                sleep_interruptible(actual, stop).await;
            }
            if saved_ms > 0 {
                note = Some(format!("{saved_ms}ms covered by WaitBudget"));
            }
            Ok(())
        }
        Action::WaitChange { timeout_ms } => {
            // On its own after a reply whose input has already shown: only something more can come.
            // Who asks for longer than usual expects that (a match to be found, a level to load).
            let already = ctx.watch.has_already_shown();
            let usual = *timeout_ms <= DEFAULT_WAIT_CHANGE_MS;
            let timeout = if already && usual { (*timeout_ms).min(FURTHER_CHANGE_MS) } else { *timeout_ms };
            wait_for_screen_change(platform, ctx, Duration::from_millis(timeout), stop)
                .await
                .map(|changed| {
                    let ms = started.elapsed().as_millis();
                    note = Some(if changed {
                        format!("screen changed after {ms} ms")
                    } else if already {
                        format!("nothing more changed in {ms} ms. Your input before had already changed the screen: the screenshot shows the result, there is no need to repeat it. If something more is still to come, give it longer, e.g. `wait_change 30000`")
                    } else if ctx.watch.ambient().and_then(|a| a.mask()).is_some_and(|m| m.hides_most()) {
                        format!("waited {ms} ms, cannot tell whether the screen changed: most of the picture keeps moving by itself. Look yourself, and use `wait <ms>` on such a screen")
                    } else {
                        format!("TIMED OUT after {ms} ms: the screen did not change (its own animation ignored)")
                    });
                })
        }
        Action::WaitStable { timeout_ms } => {
            let timeout = Duration::from_millis(*timeout_ms);
            wait_for_screen_stable(platform, ctx, timeout, stop).await.map(|_| {
                let ms = started.elapsed().as_millis();
                note = Some(if started.elapsed() >= timeout {
                    format!("TIMED OUT after {ms} ms: the screen kept changing")
                } else {
                    format!("screen settled after {ms} ms")
                });
            })
        }
        Action::Checkpoint { label } => {
            // A checkpoint is evidence only with its screenshot: without one it fails.
            match platform
                .capture(&ctx.target, ctx.max_image_width, ctx.jpeg_quality)
                .await
            {
                Err(e) => Err(format!("checkpoint `{label}` has no screenshot: {e}")),
                Ok(frame) => {
                    let saved = match trace.as_deref() {
                        None => Ok(None),
                        Some(rec) => rec
                            .save_screenshot(&format!("step{step:03}_{label}"), &frame.jpeg)
                            .map(|p| Some(p.display().to_string()))
                            .map_err(|e| format!("checkpoint `{label}` screenshot could not be saved: {e}")),
                    };
                    saved.map(|shot_path| {
                        if let Some(rec) = trace.as_deref_mut() {
                            let _ = rec.record(&TraceEvent::Checkpoint {
                                step,
                                label: label.clone(),
                                screenshot_path: shot_path.clone(),
                            });
                        }
                        note = Some(shot_path.map_or_else(|| "screenshot taken".into(), |p| format!("saved {p}")));
                        keyframe = Some(Keyshot(Box::new(frame)));
                    })
                }
            }
        }
        Action::Assert { expectation } => {
            // Only the agent's own statement. Nothing checks it here, so it never counts as a pass;
            // expectations are verified against the screen before a run may pass.
            if let Some(rec) = trace.as_deref_mut() {
                let _ = rec.record(&TraceEvent::Assertion {
                    step,
                    expectation: expectation.clone(),
                    passed: false,
                    verified: false,
                    detail: UNVERIFIED_CLAIM.into(),
                });
            }
            note = Some("recorded as an unverified claim (not evidence)".into());
            Ok(())
        }
        Action::Inspect { at } => {
            let pt = at.map(|(x, y)| ctx.mapping.to_logical(x, y, ctx.coord_space));
            match platform.inspect_ui(&ctx.target, pt).await {
                Ok(elems) => {
                    note = Some(format!("{} UI elements", elems.len()));
                    Ok(())
                }
                Err(e) => Err(e.to_string()),
            }
        }
        Action::Say { text } => {
            note = Some(text.clone());
            Ok(())
        }
        Action::Done { summary } => {
            note = Some(summary.clone());
            Ok(())
        }
        Action::Fail { reason } => {
            note = Some(reason.clone());
            Ok(())
        }
        // --- Input-injecting actions gated by ExecutionMode ---
        _ if matches!(ctx.mode, ExecutionMode::DryRun | ExecutionMode::Guide) => {
            note = Some(format!("skipped ({:?} mode)", ctx.mode));
            Ok(())
        }
        _ if ctx.mode.starts_in_background() => match background_input_for(ctx, action) {
            Some(input) => send_background(platform, ctx, input, &mut blocked).await,
            None => Ok(()),
        },
        Action::Click {
            x,
            y,
            button,
            count,
        } => {
            let p = ctx.mapping.to_logical(*x, *y, ctx.coord_space);
            platform
                .click(p, *button, *count, ctx.cursor_speed)
                .await
                .map_err(|e| input_err(e, &mut blocked))
        }
        Action::Move { x, y } => {
            let p = ctx.mapping.to_logical(*x, *y, ctx.coord_space);
            platform
                .move_mouse(p, ctx.cursor_speed)
                .await
                .map_err(|e| input_err(e, &mut blocked))
        }
        Action::MoveRel { dx, dy, steps } => platform
            .move_mouse_relative(*dx, *dy, *steps)
            .await
            .map_err(|e| input_err(e, &mut blocked)),
        Action::Drag {
            x1,
            y1,
            x2,
            y2,
            duration_ms,
        } => {
            let from = ctx.mapping.to_logical(*x1, *y1, ctx.coord_space);
            let to = ctx.mapping.to_logical(*x2, *y2, ctx.coord_space);
            platform
                .drag(from, to, *duration_ms, ctx.cursor_speed)
                .await
                .map_err(|e| input_err(e, &mut blocked))
        }
        Action::Scroll { dx, dy, at } => {
            let pt = at.map(|(x, y)| ctx.mapping.to_logical(x, y, ctx.coord_space));
            platform
                .scroll(*dx, *dy, pt)
                .await
                .map_err(|e| input_err(e, &mut blocked))
        }
        Action::Type { text } => platform
            .type_text(text, ctx.typing_interval_us)
            .await
            .map_err(|e| input_err(e, &mut blocked)),
        Action::Press { keys } => platform
            .press_keys(keys, 16)
            .await
            .map_err(|e| input_err(e, &mut blocked)),
        Action::KeyDown { key } => platform
            .key_down(key)
            .await
            .map_err(|e| input_err(e, &mut blocked)),
        Action::KeyUp { key } => platform
            .key_up(key)
            .await
            .map_err(|e| input_err(e, &mut blocked)),
        Action::Hold { keys, duration_ms } => platform
            .press_keys(keys, *duration_ms)
            .await
            .map_err(|e| input_err(e, &mut blocked)),
    };

    if live_input {
        // Model latency from before the reply cannot cover waiting for this input's effect.
        credit.forfeit();
        if res.is_ok() && note.is_none() {
            note = Some("sent".into());
        }
    }
    let exec_ms = started.elapsed().as_millis() as u64;
    let (ok, error) = match res {
        Ok(()) => (true, None),
        Err(e) => (false, Some(e)),
    };

    if let Some(rec) = trace {
        let _ = rec.record(&TraceEvent::Action {
            step,
            dsl: dsl.clone(),
            exec_ms,
            wait_saved_ms: saved_ms,
            ok,
            error: error.clone(),
            note: note.clone(),
        });
    }

    ActionOutcome {
        dsl,
        ok,
        exec_ms,
        wait_saved_ms: saved_ms,
        note,
        error,
        blocked,
        keyframe,
    }
}

/// Detail recorded for an `assert` line: the agent said so, nothing checked it.
pub const UNVERIFIED_CLAIM: &str = "model's own claim, not verified";

async fn sleep_interruptible(dur: Duration, stop: &AtomicBool) {
    let deadline = Instant::now() + dur;
    while Instant::now() < deadline {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        tokio::time::sleep(rem.min(Duration::from_millis(25))).await;
    }
}

/// Wait until the screen really changes compared with how it looked before the latest input (or, if
/// nothing was sent since, now), ignoring the screen's own animation. What the agent is waiting for
/// may have come while it was thinking: a screen plainly other than the one it was shown counts.
pub async fn wait_for_screen_change(
    platform: &Arc<dyn DesktopPlatform>,
    ctx: &ExecutionContext,
    timeout: Duration,
    stop: &AtomicBool,
) -> Result<bool, String> {
    let reference = ctx.watch.reference();
    // Frames from here on may show a transition, which must not be learned as animation.
    ctx.watch.stop_learning();
    let ambient = ctx.watch.ambient();
    let deadline = Instant::now() + timeout;
    if reference.is_none()
        && let Some(shown) = ctx.watch.shown_to_agent()
        && let Some(now) = grab_luma(platform, ctx).await
    {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Some(next) = grab_luma(platform, ctx).await
            && is_another_screen(&shown, &now, &next, ambient.as_ref())
        {
            ctx.watch.saw(&next);
            return Ok(true);
        }
    }
    let mut detector = None;
    loop {
        let frame = platform
            .capture(&ctx.target, ctx.max_image_width, ctx.jpeg_quality)
            .await
            .map_err(|e| e.to_string())?;
        ctx.watch.saw(&frame.luma);
        let det = detector.get_or_insert_with(|| {
            let base = reference.clone().unwrap_or_else(|| frame.luma.clone());
            ChangeDetector::new(base, ambient.as_ref(), min_change_cells(ctx))
        });
        if det.feed(&frame.luma) {
            ctx.watch.rebase(&frame.luma);
            return Ok(true);
        }
        if Instant::now() >= deadline || stop.load(Ordering::Relaxed) {
            return Ok(false);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Adaptive settling: waits until nothing but the screen's own looping animation moves, and returns
/// that frame directly to avoid an extra capture round-trip. Returns the last frame on timeout.
pub async fn wait_for_screen_stable(
    platform: &Arc<dyn DesktopPlatform>,
    ctx: &ExecutionContext,
    timeout: Duration,
    stop: &AtomicBool,
) -> Result<CapturedFrame, String> {
    ctx.watch.stop_learning();
    let deadline = Instant::now() + timeout;
    let mut detector = StableDetector::new(ctx.watch.ambient().as_ref(), min_change_cells(ctx));
    tokio::time::sleep(Duration::from_millis(80)).await;
    loop {
        let frame = platform
            .capture(&ctx.target, ctx.max_image_width, ctx.jpeg_quality)
            .await
            .map_err(|e| e.to_string())?;
        ctx.watch.saw(&frame.luma);
        if detector.feed(&frame.luma) || Instant::now() >= deadline || stop.load(Ordering::Relaxed) {
            return Ok(frame);
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
}
