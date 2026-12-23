use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use zeroframe_core::{
    BackgroundInput, CaptureMapping, CaptureTarget, CapturedFrame, CoordSpace, CursorSpeed,
    ExecutionMode, LumaGrid, TargetWindow, TestTraceRecorder, TraceEvent, WaitBudget,
};
use zeroframe_dsl::Action;
use zeroframe_platform::{DesktopPlatform, pin_target, resolve_target_window};
use serde::Serialize;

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
}

#[derive(Debug, Clone, Serialize)]
pub struct BatchOutcome {
    pub outcomes: Vec<ActionOutcome>,
    pub total_ms: u64,
    pub stopped: bool,
    pub terminal: Option<String>,
    pub failed_reason: Option<String>,
    pub checkpoints: Vec<String>,
    /// Background mode only: whether the window visibly reacted to the input in this batch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screen_changed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// Shown when background input was delivered but the window did not visibly react.
pub const BACKGROUND_NO_EFFECT_HINT: &str = "The window did not visibly react to background input. \
If that is unexpected, this game may only read hardware-level input: rerun in foreground mode \
(`--foreground`, or `desktop_set_mode` with mode=foreground), which takes over the mouse and keyboard.";

/// Lock the session onto one window and make sure the execution mode can work with it.
pub async fn bind_target(
    platform: &Arc<dyn DesktopPlatform>,
    target: &CaptureTarget,
    mode: ExecutionMode,
) -> anyhow::Result<CaptureTarget> {
    if mode == ExecutionMode::Background && !target.is_window() {
        anyhow::bail!(NO_BACKGROUND_WINDOW);
    }
    Ok(pin_target(platform.as_ref(), target).await?)
}

const NO_BACKGROUND_WINDOW: &str = "background mode operates one window, but none is selected. \
Pass a window (`--window <title>` / `--window-id <id>`, or `window_id` over MCP; list them with \
`zeroframe windows` / `desktop_windows`). To control the whole desktop with the real mouse, use \
foreground mode.";

/// Ensure a resolved target window is brought to the foreground before HID input injection.
/// No-op in DryRun/Guide/Background modes or when the target window is already focused (0 ms overhead).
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
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
}

pub async fn execute_batch(
    platform: &Arc<dyn DesktopPlatform>,
    ctx: &ExecutionContext,
    actions: &[Action],
    credit: &mut WaitBudget,
    stop: &AtomicBool,
    step: u32,
    mut trace: Option<&mut TestTraceRecorder>,
) -> BatchOutcome {
    let started = Instant::now();
    let mut outcomes = Vec::with_capacity(actions.len());
    let mut stopped = false;
    let mut terminal = None;
    let mut failed_reason = None;
    let mut checkpoints = Vec::new();

    let before = if ctx.mode == ExecutionMode::Background
        && actions.iter().any(|a| background_input_for(ctx, a).is_some())
    {
        grab_luma(platform, ctx).await
    } else {
        None
    };

    for action in actions {
        if stop.load(Ordering::Relaxed) {
            stopped = true;
            break;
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
    }

    let screen_changed = match before {
        Some(before) if outcomes.iter().all(|o| o.ok) => {
            let mut changed = false;
            // Give the game a few frames to draw its reaction.
            for _ in 0..4 {
                tokio::time::sleep(Duration::from_millis(40)).await;
                if let Some(after) = grab_luma(platform, ctx).await {
                    changed = before.diff(&after, 1000, 1000, 6, 1).is_some();
                    if changed {
                        break;
                    }
                }
            }
            Some(changed)
        }
        _ => None,
    };

    BatchOutcome {
        outcomes,
        total_ms: started.elapsed().as_millis() as u64,
        stopped,
        terminal,
        failed_reason,
        checkpoints,
        screen_changed,
        hint: (screen_changed == Some(false)).then(|| BACKGROUND_NO_EFFECT_HINT.to_string()),
    }
}

async fn grab_luma(platform: &Arc<dyn DesktopPlatform>, ctx: &ExecutionContext) -> Option<LumaGrid> {
    platform
        .capture(&ctx.target, ctx.max_image_width, ctx.jpeg_quality)
        .await
        .ok()
        .map(|f| f.luma)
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
) -> Result<(), String> {
    // Looked up per action so input follows the window if the user moves or resizes it.
    match resolve_target_window(platform.as_ref(), &ctx.target).map_err(|e| e.to_string())? {
        Some(win) => platform
            .background_input(&win, input)
            .await
            .map_err(|e| e.to_string()),
        None => Err(NO_BACKGROUND_WINDOW.into()),
    }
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

    let res: Result<(), String> = match action {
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
            wait_for_screen_change(platform, ctx, Duration::from_millis(*timeout_ms), stop)
                .await
                .map(|changed| {
                    note = Some(if changed {
                        "screen changed".into()
                    } else {
                        "wait_change timed out without change".into()
                    });
                })
        }
        Action::WaitStable { timeout_ms } => {
            wait_for_screen_stable(platform, ctx, Duration::from_millis(*timeout_ms), stop)
                .await
                .map(|_| {
                    note = Some("screen settled".into());
                })
        }
        Action::Checkpoint { label } => {
            let mut shot_path = None;
            if let Ok(frame) = platform
                .capture(&ctx.target, ctx.max_image_width, ctx.jpeg_quality)
                .await
                && let Some(rec) = trace.as_deref()
                && let Ok(p) = rec.save_screenshot(&format!("step{step:03}_{label}"), &frame.jpeg)
            {
                shot_path = Some(p.display().to_string());
            }
            if let Some(rec) = trace.as_deref_mut() {
                let _ = rec.record(&TraceEvent::Checkpoint {
                    step,
                    label: label.clone(),
                    screenshot_path: shot_path.clone(),
                });
            }
            note = shot_path.map(|p| format!("saved {p}"));
            Ok(())
        }
        Action::Assert { expectation } => {
            if let Some(rec) = trace.as_deref_mut() {
                let _ = rec.record(&TraceEvent::Assertion {
                    step,
                    expectation: expectation.clone(),
                    passed: true,
                    detail: "asserted by agent".into(),
                });
            }
            note = Some(format!("assert: {expectation}"));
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
        _ if ctx.mode == ExecutionMode::Background => match background_input_for(ctx, action) {
            Some(input) => send_background(platform, ctx, input).await,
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
                .map_err(|e| e.to_string())
        }
        Action::Move { x, y } => {
            let p = ctx.mapping.to_logical(*x, *y, ctx.coord_space);
            platform
                .move_mouse(p, ctx.cursor_speed)
                .await
                .map_err(|e| e.to_string())
        }
        Action::MoveRel { dx, dy, steps } => platform
            .move_mouse_relative(*dx, *dy, *steps)
            .await
            .map_err(|e| e.to_string()),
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
                .map_err(|e| e.to_string())
        }
        Action::Scroll { dx, dy, at } => {
            let pt = at.map(|(x, y)| ctx.mapping.to_logical(x, y, ctx.coord_space));
            platform
                .scroll(*dx, *dy, pt)
                .await
                .map_err(|e| e.to_string())
        }
        Action::Type { text } => platform
            .type_text(text, ctx.typing_interval_us)
            .await
            .map_err(|e| e.to_string()),
        Action::Press { keys } => platform
            .press_keys(keys, 16)
            .await
            .map_err(|e| e.to_string()),
        Action::KeyDown { key } => platform.key_down(key).await.map_err(|e| e.to_string()),
        Action::KeyUp { key } => platform.key_up(key).await.map_err(|e| e.to_string()),
        Action::Hold { keys, duration_ms } => platform
            .press_keys(keys, *duration_ms)
            .await
            .map_err(|e| e.to_string()),
    };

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
        });
    }

    ActionOutcome {
        dsl,
        ok,
        exec_ms,
        wait_saved_ms: saved_ms,
        note,
        error,
    }
}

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

pub async fn wait_for_screen_change(
    platform: &Arc<dyn DesktopPlatform>,
    ctx: &ExecutionContext,
    timeout: Duration,
    stop: &AtomicBool,
) -> Result<bool, String> {
    let base = platform
        .capture(&ctx.target, ctx.max_image_width, ctx.jpeg_quality)
        .await
        .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline && !stop.load(Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_millis(60)).await;
        let next = platform
            .capture(&ctx.target, ctx.max_image_width, ctx.jpeg_quality)
            .await
            .map_err(|e| e.to_string())?;
        if base.luma.diff(&next.luma, next.width, next.height, 6, 4).is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Adaptive settling: waits until two consecutive frames show no luma diff and returns
/// the settled frame directly to avoid an extra capture round-trip.
pub async fn wait_for_screen_stable(
    platform: &Arc<dyn DesktopPlatform>,
    ctx: &ExecutionContext,
    timeout: Duration,
    stop: &AtomicBool,
) -> Result<CapturedFrame, String> {
    let deadline = Instant::now() + timeout;
    tokio::time::sleep(Duration::from_millis(80)).await;
    let mut prev = platform
        .capture(&ctx.target, ctx.max_image_width, ctx.jpeg_quality)
        .await
        .map_err(|e| e.to_string())?;

    while Instant::now() < deadline && !stop.load(Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let curr = platform
            .capture(&ctx.target, ctx.max_image_width, ctx.jpeg_quality)
            .await
            .map_err(|e| e.to_string())?;
        let changed = prev.luma.diff(&curr.luma, curr.width, curr.height, 6, 3);
        if changed.is_none() {
            return Ok(curr);
        }
        prev = curr;
    }
    Ok(prev)
}
