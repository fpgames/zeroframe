//! A screenshot of typed text for the reviewer.
//!
//! Filling in a field and pressing the button that leaves the page often happen in one reply. The
//! run's other screenshots are from the start of a step, so none would show what was entered, only
//! the field's old value. When an input follows typing in the same reply, the screen is therefore
//! kept right before that input, once the text is drawn.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use zeroframe_core::{CapturedFrame, ExecutionMode, LumaGrid, TestTraceRecorder, TraceEvent};
use zeroframe_dsl::Action;
use zeroframe_platform::DesktopPlatform;

use crate::executor::{ActionOutcome, ExecutionContext};
use crate::review::{KeyframeLog, TYPED_TEXT_CELLS, changed_cells, mask_of};

/// How often, and how far apart, the screen is looked at for the typed text to be drawn.
const LOOKS: u32 = 6;
const LOOK_MS: u64 = 35;

/// Follows the actions of a run and keeps the screenshots of typed text. Costs one capture per
/// `type`, and a look of usually two or three frames when another input follows it.
#[derive(Default)]
pub struct TypedText {
    /// The screen right before the latest `type` of this step, until its text has a screenshot.
    before: Option<(u32, LumaGrid)>,
    saved: u32,
}

impl TypedText {
    /// Call before running `action`.
    #[allow(clippy::too_many_arguments)]
    pub async fn before_action(
        &mut self,
        platform: &Arc<dyn DesktopPlatform>,
        ctx: &ExecutionContext,
        action: &Action,
        step: u32,
        stop: &AtomicBool,
        keyframes: &mut KeyframeLog,
        trace: Option<&mut TestTraceRecorder>,
    ) {
        if !action.is_input() || !matches!(ctx.mode, ExecutionMode::Background | ExecutionMode::Foreground) {
            return;
        }
        // Text typed in an earlier step is on that next step's own screenshot.
        if let Some((_, before)) = self.before.take().filter(|(s, _)| *s == step)
            && let Some(frame) = text_drawn(platform, ctx, &before, stop).await
        {
            keyframes.typed(step, &frame, ctx.watch.ambient().as_ref());
            if let Some(rec) = trace {
                self.saved += 1;
                let shot = rec.save_screenshot(&format!("step{step:03}_typed{}", self.saved), &frame.jpeg);
                let _ = rec.record(&TraceEvent::Typed {
                    step,
                    screenshot_path: shot.ok().map(|p| p.display().to_string()),
                });
            }
        }
        if matches!(action, Action::Type { .. }) {
            self.before = capture(platform, ctx).await.map(|f| (step, f.luma));
        }
    }

    /// Call with the result of running `action`.
    pub fn after_action(&mut self, action: &Action, outcome: &ActionOutcome) {
        let failed_typing = matches!(action, Action::Type { .. }) && !outcome.ok;
        // A checkpoint is a screenshot of the text already.
        if failed_typing || outcome.keyframe.is_some() {
            self.before = None;
        }
    }
}

/// The screen once it differs from `before` and has settled. `None` when it does not change: a
/// screenshot would then pass the old text off as what was typed.
async fn text_drawn(
    platform: &Arc<dyn DesktopPlatform>,
    ctx: &ExecutionContext,
    before: &LumaGrid,
    stop: &AtomicBool,
) -> Option<CapturedFrame> {
    let mask = mask_of(ctx.watch.ambient().as_ref());
    let differ = |a: &LumaGrid, b: &LumaGrid| changed_cells(a, mask.as_ref(), b, None) >= TYPED_TEXT_CELLS;
    let mut latest: Option<CapturedFrame> = None;
    for look in 0..LOOKS {
        if look > 0 {
            tokio::time::sleep(Duration::from_millis(LOOK_MS)).await;
        }
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        let frame = capture(platform, ctx).await?;
        if !differ(before, &frame.luma) {
            latest = None;
            continue;
        }
        if latest.as_ref().is_some_and(|l| !differ(&l.luma, &frame.luma)) {
            return Some(frame);
        }
        latest = Some(frame);
    }
    latest
}

async fn capture(platform: &Arc<dyn DesktopPlatform>, ctx: &ExecutionContext) -> Option<CapturedFrame> {
    // Not reported to `ctx.watch`: the reaction to this step's inputs is judged on later frames.
    platform.capture(&ctx.target, ctx.max_image_width, ctx.jpeg_quality).await.ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use zeroframe_core::{CaptureTarget, CoordSpace, CursorSpeed};
    use zeroframe_platform::mock::MockPlatform;

    /// A window that draws nothing by itself, and its screen before typing.
    async fn window() -> (Arc<MockPlatform>, Arc<dyn DesktopPlatform>, ExecutionContext, LumaGrid) {
        let mock = Arc::new(MockPlatform::new());
        mock.set_frozen(true);
        let platform: Arc<dyn DesktopPlatform> = mock.clone();
        let target = CaptureTarget::WindowTitle("DemoGame".into());
        let frame = platform.capture(&target, 640, 70).await.unwrap();
        let ctx = ExecutionContext {
            mode: ExecutionMode::Background,
            coord_space: CoordSpace::Norm1000,
            cursor_speed: CursorSpeed::Fast,
            typing_interval_us: 0,
            target,
            max_image_width: 640,
            jpeg_quality: 70,
            mapping: frame.mapping,
            watch: Default::default(),
        };
        (mock, platform, ctx, frame.luma)
    }

    #[tokio::test]
    async fn text_drawn_late_and_bit_by_bit_is_kept_once_complete() {
        let (mock, platform, ctx, before) = window().await;
        let drawing = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(45)).await;
            mock.bump_scene(100);
            tokio::time::sleep(Duration::from_millis(30)).await;
            mock.bump_scene(180);
        });
        let shot = text_drawn(&platform, &ctx, &before, &AtomicBool::new(false)).await.unwrap();
        drawing.await.unwrap();
        assert!(shot.luma.samples[0] > 150, "{}", shot.luma.samples[0]);
    }

    #[tokio::test]
    async fn text_that_never_shows_is_given_up_soon() {
        let (_mock, platform, ctx, before) = window().await;
        let started = Instant::now();
        assert!(text_drawn(&platform, &ctx, &before, &AtomicBool::new(false)).await.is_none());
        assert!(started.elapsed() >= Duration::from_millis(LOOK_MS * (LOOKS as u64 - 1)));
        let stopped = AtomicBool::new(true);
        assert!(text_drawn(&platform, &ctx, &before, &stopped).await.is_none());
    }
}
