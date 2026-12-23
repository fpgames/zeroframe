use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use zeroframe_core::{
    AnomalyKind, CaptureTarget, CursorSpeed, ExecutionMode, TestReport, TestTraceRecorder,
    TokenUsage, TraceEvent, WaitBudget,
};
use zeroframe_dsl::StreamingActionParser;
use zeroframe_platform::DesktopPlatform;
use zeroframe_providers::{VisionProvider, VisionRequest};
use futures_util::StreamExt;
use uuid::Uuid;

use crate::executor::{
    BACKGROUND_NO_EFFECT_HINT, ExecutionContext, bind_target, ensure_target_focused,
    execute_action, wait_for_screen_stable,
};
use crate::prompt::{build_system_prompt, build_user_prompt};

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub task: String,
    pub target: CaptureTarget,
    pub mode: ExecutionMode,
    pub cursor_speed: CursorSpeed,
    pub typing_interval_us: u64,
    pub max_image_width: u32,
    pub jpeg_quality: u8,
    pub max_steps: u32,
    pub settle_timeout_ms: u64,
    pub freeze_threshold_steps: u32,
    pub game_testing: bool,
    pub trace_dir: Option<PathBuf>,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            task: String::new(),
            target: CaptureTarget::PrimaryDisplay,
            mode: ExecutionMode::default(),
            cursor_speed: CursorSpeed::Fast,
            typing_interval_us: 250,
            max_image_width: 1280,
            jpeg_quality: 75,
            max_steps: 20,
            settle_timeout_ms: 900,
            freeze_threshold_steps: 4,
            game_testing: true,
            trace_dir: None,
        }
    }
}

pub struct AgentRunner {
    platform: Arc<dyn DesktopPlatform>,
    provider: Arc<dyn VisionProvider>,
}

impl AgentRunner {
    pub fn new(platform: Arc<dyn DesktopPlatform>, provider: Arc<dyn VisionProvider>) -> Self {
        Self { platform, provider }
    }

    /// Execute an autonomous black-box test / desktop task with streaming action execution,
    /// RTT-compensated WaitBudget, adaptive screen settling, and game crash/freeze anomaly detection.
    pub async fn run(&self, mut opts: RunOptions, stop: Arc<AtomicBool>) -> anyhow::Result<TestReport> {
        opts.target = bind_target(&self.platform, &opts.target, opts.mode).await?;
        let run_id = format!("run-{}", &Uuid::new_v4().to_string()[..8]);
        let started = Instant::now();
        let mut trace = opts
            .trace_dir
            .as_ref()
            .and_then(|dir| TestTraceRecorder::create(dir, &run_id).ok());

        if let Some(ref mut rec) = trace {
            let _ = rec.record(&TraceEvent::SessionStart {
                run_id: run_id.clone(),
                timestamp: TestTraceRecorder::now_iso(),
                target: format!("{:?}", opts.target),
                task: opts.task.clone(),
            });
        }

        let system = build_system_prompt(self.provider.coord_space(), opts.game_testing);
        let mut history: Vec<String> = Vec::new();
        let mut checkpoints: Vec<String> = Vec::new();
        let mut anomalies: Vec<String> = Vec::new();
        let mut total_actions = 0u32;
        let mut token_usage = TokenUsage::default();
        let mut bound_pid: Option<u32> = None;
        let mut unchanged_streak = 0u32;
        let mut passed = false;
        let mut summary = String::new();
        let mut cached_frame = None;
        let mut last_step = 0u32;

        for step in 1..=opts.max_steps {
            last_step = step;
            if stop.load(Ordering::Relaxed) {
                summary = "Stopped by user/agent".into();
                break;
            }

            // Game crash detection: verify target PID is still alive.
            if let Some(pid) = bound_pid
                && !self.platform.is_pid_alive(pid)
            {
                let msg = format!("Target process pid={pid} exited unexpectedly (possible game crash)");
                anomalies.push(msg.clone());
                if let Some(ref mut rec) = trace {
                    let _ = rec.record(&TraceEvent::Anomaly {
                        step,
                        kind: AnomalyKind::ProcessExited,
                        detail: msg.clone(),
                    });
                }
                summary = msg;
                passed = false;
                break;
            }

            // Capture or reuse settled frame from previous turn.
            let cap_start = Instant::now();
            let frame = match cached_frame.take() {
                Some(f) => f,
                None => self
                    .platform
                    .capture(&opts.target, opts.max_image_width, opts.jpeg_quality)
                    .await?,
            };
            ensure_target_focused(&self.platform, frame.window.as_ref(), opts.mode).await;
            let capture_ms = cap_start.elapsed().as_millis() as u64;

            if bound_pid.is_none()
                && let Some(ref win) = frame.window
            {
                bound_pid = Some(win.pid);
            }

            if !frame.dirty_rect.is_some_and(|d| d.changed_cells > 32) && step > 1 {
                unchanged_streak += 1;
                if unchanged_streak >= opts.freeze_threshold_steps {
                    let mut msg = format!(
                        "Screen unchanged across {unchanged_streak} consecutive steps (possible game freeze or blocked input)"
                    );
                    if opts.mode == ExecutionMode::Background {
                        msg = format!("{msg}. {BACKGROUND_NO_EFFECT_HINT}");
                    }
                    anomalies.push(msg.clone());
                    if let Some(ref mut rec) = trace {
                        let _ = rec.record(&TraceEvent::Anomaly {
                            step,
                            kind: AnomalyKind::GameFreeze,
                            detail: msg,
                        });
                    }
                }
            } else {
                unchanged_streak = 0;
            }

            let shot_path = if let Some(ref rec) = trace {
                rec.save_screenshot(&format!("step{step:03}_observe"), &frame.jpeg)
                    .ok()
                    .map(|p| p.display().to_string())
            } else {
                None
            };
            if let Some(ref mut rec) = trace {
                let _ = rec.record(&TraceEvent::Observe {
                    step,
                    frame_seq: frame.seq,
                    capture_ms,
                    width: frame.width,
                    height: frame.height,
                    dirty_rect: frame.dirty_rect,
                    screenshot_path: shot_path,
                });
            }

            let ctx = ExecutionContext {
                mode: opts.mode,
                coord_space: self.provider.coord_space(),
                cursor_speed: opts.cursor_speed,
                typing_interval_us: opts.typing_interval_us,
                target: opts.target.clone(),
                max_image_width: opts.max_image_width,
                jpeg_quality: opts.jpeg_quality,
                mapping: frame.mapping,
            };

            let user_prompt = build_user_prompt(&opts.task, step, &frame, &history);
            let req = VisionRequest {
                system: system.clone(),
                user: user_prompt.clone(),
                jpeg: Some(frame.jpeg.clone()),
                max_tokens: 400,
                temperature: 0.1,
            };

            let req_started = Instant::now();
            let mut stream = match self.provider.stream(req).await {
                Ok(s) => s,
                Err(e) => {
                    let msg = format!("Provider error: {e}");
                    anomalies.push(msg.clone());
                    if let Some(ref mut rec) = trace {
                        let _ = rec.record(&TraceEvent::Anomaly {
                            step,
                            kind: AnomalyKind::ModelError,
                            detail: msg.clone(),
                        });
                    }
                    summary = msg;
                    break;
                }
            };

            // Stream tokens -> parse action lines -> execute immediately!
            let mut parser = StreamingActionParser::new();
            let mut credit = WaitBudget::zero();
            let mut got_first_token = false;
            let mut step_actions = 0u32;
            let mut step_output = String::new();
            let mut finished_run = false;

            while let Some(chunk) = stream.next().await {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let delta = match chunk {
                    Ok(d) => d,
                    Err(e) => {
                        anomalies.push(format!("stream error: {e}"));
                        break;
                    }
                };
                step_output.push_str(&delta);
                if !got_first_token {
                    got_first_token = true;
                    credit = WaitBudget::from_since(req_started);
                }
                for action in parser.feed(&delta) {
                    step_actions += 1;
                    total_actions += 1;
                    let outcome = execute_action(
                        &self.platform,
                        &ctx,
                        &action,
                        &mut credit,
                        &stop,
                        step,
                        trace.as_mut(),
                    )
                    .await;
                    token_usage.wait_saved_ms += outcome.wait_saved_ms;
                    history.push(outcome.dsl.clone());
                    match action {
                        zeroframe_dsl::Action::Checkpoint { label } => checkpoints.push(label),
                        zeroframe_dsl::Action::Done { summary: s } => {
                            passed = true;
                            summary = s;
                            finished_run = true;
                            break;
                        }
                        zeroframe_dsl::Action::Fail { reason } => {
                            passed = false;
                            summary = format!("FAIL: {reason}");
                            anomalies.push(summary.clone());
                            finished_run = true;
                            break;
                        }
                        _ => {}
                    }
                }
                if finished_run {
                    break;
                }
            }

            if !finished_run && !stop.load(Ordering::Relaxed) {
                for action in parser.finish() {
                    step_actions += 1;
                    total_actions += 1;
                    let outcome = execute_action(
                        &self.platform,
                        &ctx,
                        &action,
                        &mut credit,
                        &stop,
                        step,
                        trace.as_mut(),
                    )
                    .await;
                    token_usage.wait_saved_ms += outcome.wait_saved_ms;
                    history.push(outcome.dsl.clone());
                    match action {
                        zeroframe_dsl::Action::Checkpoint { label } => checkpoints.push(label),
                        zeroframe_dsl::Action::Done { summary: s } => {
                            passed = true;
                            summary = s;
                            finished_run = true;
                            break;
                        }
                        zeroframe_dsl::Action::Fail { reason } => {
                            passed = false;
                            summary = format!("FAIL: {reason}");
                            anomalies.push(summary.clone());
                            finished_run = true;
                            break;
                        }
                        _ => {}
                    }
                }
            }

            token_usage.record_turn(
                &system,
                &user_prompt,
                frame.width,
                frame.height,
                frame.jpeg.len(),
                &step_output,
            );

            if finished_run {
                break;
            }

            // Adaptive screen settling: wait only until motion stops, reusing the settled frame!
            if step_actions > 0
                && let Ok(settled) = wait_for_screen_stable(
                    &self.platform,
                    &ctx,
                    Duration::from_millis(opts.settle_timeout_ms),
                    &stop,
                )
                .await
            {
                cached_frame = Some(settled);
            }
        }

        if summary.is_empty() {
            summary = format!("Reached max_steps ({}) without terminal done/fail", opts.max_steps);
        }

        let total_ms = started.elapsed().as_millis() as u64;
        let trace_dir = trace.as_ref().map(|t| t.dir().display().to_string());
        let report = TestReport {
            run_id,
            task: opts.task,
            passed,
            total_steps: last_step,
            total_actions,
            total_ms,
            checkpoints,
            anomalies,
            summary: summary.clone(),
            trace_dir,
            token_usage,
        };

        if let Some(ref mut rec) = trace {
            let _ = rec.record(&TraceEvent::SessionEnd {
                timestamp: TestTraceRecorder::now_iso(),
                passed,
                total_steps: last_step,
                total_ms,
                summary,
            });
            let _ = rec.save_report(&report);
            let _ = rec.save_html_report(&report);
            let _ = rec.save_junit_xml(&report);
        }

        Ok(report)
    }
}
