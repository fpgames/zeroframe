//! Realtime multimodal black-box testing runner.
//!
//! Shares ZeroFrame's persistent hot frame stream (`DesktopPlatform`), 256×160 Luma dirty-rect
//! gating, incremental `StreamingActionParser`, `WaitBudget` RTT deduction, PID crash/freeze
//! anomaly detection, and `TestTraceRecorder` (trace.jsonl + report.json + report.html + junit.xml).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use uuid::Uuid;
use zeroframe_core::{
    AnomalyKind, CaptureTarget, CoordSpace, CursorSpeed, ExecutionMode, TestReport,
    TestTraceRecorder, TokenUsage, TraceEvent, WaitBudget,
};
use zeroframe_dsl::{Action, StreamingActionParser};
use zeroframe_engine::{
    ExecutionContext, bind_target, build_system_prompt, build_user_prompt, ensure_target_focused,
    execute_action, executor::wait_for_screen_stable,
};
use zeroframe_platform::DesktopPlatform;

use crate::protocol::{
    RealtimeProviderKind, RealtimeServerEvent, build_ws_endpoint, decode_server_message,
    encode_frame_and_turn, encode_session_setup, find_realtime_spec,
};
use crate::transport::{RealtimeTransport, WebSocketTransport};
use crate::{RealtimeError, Result};

#[derive(Debug, Clone)]
pub struct RealtimeRunOptions {
    pub provider: RealtimeProviderKind,
    pub ws_url: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub task: String,
    pub target: CaptureTarget,
    pub mode: ExecutionMode,
    pub coord_space: CoordSpace,
    pub cursor_speed: CursorSpeed,
    pub typing_interval_us: u64,
    pub max_image_width: u32,
    pub jpeg_quality: u8,
    pub max_turns: u32,
    pub settle_timeout_ms: u64,
    pub turn_timeout_ms: u64,
    pub freeze_threshold_steps: u32,
    pub game_testing: bool,
    pub trace_dir: Option<PathBuf>,
}

impl Default for RealtimeRunOptions {
    fn default() -> Self {
        Self {
            provider: RealtimeProviderKind::OpenAiRealtime,
            ws_url: None,
            model: None,
            api_key: None,
            task: String::new(),
            target: CaptureTarget::PrimaryDisplay,
            mode: ExecutionMode::default(),
            coord_space: CoordSpace::Norm1000,
            cursor_speed: CursorSpeed::Fast,
            typing_interval_us: 250,
            max_image_width: 1280,
            jpeg_quality: 75,
            max_turns: 20,
            settle_timeout_ms: 800,
            turn_timeout_ms: 30_000,
            freeze_threshold_steps: 4,
            game_testing: true,
            trace_dir: None,
        }
    }
}

pub struct RealtimeAgentRunner {
    platform: Arc<dyn DesktopPlatform>,
}

impl RealtimeAgentRunner {
    pub fn new(platform: Arc<dyn DesktopPlatform>) -> Self {
        Self { platform }
    }

    /// Connect to a live realtime multimodal WebSocket endpoint and run the closed-loop session.
    pub async fn run_ws(
        &self,
        opts: RealtimeRunOptions,
        stop: Arc<AtomicBool>,
    ) -> Result<TestReport> {
        let spec_id = match opts.provider {
            RealtimeProviderKind::OpenAiRealtime => "openai-realtime",
            RealtimeProviderKind::GeminiLive => "gemini-live",
            RealtimeProviderKind::DoubaoRealtime => "doubao-realtime",
            RealtimeProviderKind::QwenOmniRealtime => "qwen-realtime",
            RealtimeProviderKind::CustomRealtime => "custom-realtime",
        };
        let spec = find_realtime_spec(spec_id).expect("builtin realtime spec");
        let model = opts
            .model
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| spec.default_model.to_string());
        let base_url = opts
            .ws_url
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| spec.default_ws_url.to_string());
        let api_key = opts
            .api_key
            .clone()
            .or_else(|| std::env::var(spec.env_key).ok())
            .filter(|s| !s.is_empty());

        if api_key.is_none() && opts.provider != RealtimeProviderKind::CustomRealtime {
            return Err(RealtimeError::MissingCredentials {
                provider: spec.id.to_string(),
                env_key: spec.env_key.to_string(),
            });
        }

        let (url, headers) = build_ws_endpoint(opts.provider, &base_url, &model, api_key.as_deref());
        let mut transport = WebSocketTransport::connect(&url, &headers).await?;
        let res = self.run_with_transport(&mut transport, opts, &model, stop).await;
        let _ = transport.close().await;
        res
    }

    /// Execute a realtime closed-loop session over any `RealtimeTransport` (WebSocket or mock).
    pub async fn run_with_transport<T: RealtimeTransport + ?Sized>(
        &self,
        transport: &mut T,
        mut opts: RealtimeRunOptions,
        model: &str,
        stop: Arc<AtomicBool>,
    ) -> Result<TestReport> {
        opts.target = bind_target(&self.platform, &opts.target, opts.mode)
            .await
            .map_err(|e| RealtimeError::Platform(e.to_string()))?;
        let run_id = format!("rt-{}", &Uuid::new_v4().to_string()[..8]);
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

        // Send initial session configuration over the persistent socket.
        let system_prompt = build_system_prompt(opts.coord_space, opts.game_testing);
        let setup_msg = encode_session_setup(opts.provider, model, &system_prompt);
        transport.send_text(setup_msg).await?;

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

        for step in 1..=opts.max_turns {
            last_step = step;
            if stop.load(Ordering::Relaxed) {
                summary = "Stopped by user/agent".into();
                break;
            }

            // Crash detection: verify bound game PID is still alive.
            if let Some(pid) = bound_pid
                && !self.platform.is_pid_alive(pid)
            {
                let msg = format!(
                    "Target process pid={pid} exited unexpectedly (possible game crash)"
                );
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

            // Capture from persistent hot stream (or reuse settled frame).
            let cap_t0 = Instant::now();
            let frame = match cached_frame.take() {
                Some(f) => f,
                None => self
                    .platform
                    .capture(&opts.target, opts.max_image_width, opts.jpeg_quality)
                    .await
                    .map_err(|e| RealtimeError::Platform(e.to_string()))?,
            };
            ensure_target_focused(&self.platform, frame.window.as_ref(), opts.mode).await;
            let capture_ms = cap_t0.elapsed().as_millis() as u64;

            if bound_pid.is_none()
                && let Some(ref win) = frame.window
            {
                bound_pid = Some(win.pid);
            }

            if step > 1 {
                if !frame.dirty_rect.is_some_and(|d| d.changed_cells > 32) {
                    unchanged_streak += 1;
                } else {
                    unchanged_streak = 0;
                }
            }

            if let Some(ref mut rec) = trace {
                let shot = rec
                    .save_screenshot(&format!("step_{step}"), &frame.jpeg)
                    .ok()
                    .map(|p| p.display().to_string());
                let _ = rec.record(&TraceEvent::Observe {
                    step,
                    frame_seq: frame.seq,
                    capture_ms,
                    width: frame.width,
                    height: frame.height,
                    dirty_rect: frame.dirty_rect,
                    screenshot_path: shot,
                });
            }

            if opts.freeze_threshold_steps > 0 && unchanged_streak >= opts.freeze_threshold_steps {
                let msg = format!(
                    "Possible game freeze: screen unchanged for {unchanged_streak} consecutive turns"
                );
                anomalies.push(msg.clone());
                if let Some(ref mut rec) = trace {
                    let _ = rec.record(&TraceEvent::Anomaly {
                        step,
                        kind: AnomalyKind::GameFreeze,
                        detail: msg,
                    });
                }
            }

            let ctx = ExecutionContext {
                mode: opts.mode,
                coord_space: opts.coord_space,
                cursor_speed: opts.cursor_speed,
                typing_interval_us: opts.typing_interval_us,
                target: opts.target.clone(),
                max_image_width: opts.max_image_width,
                jpeg_quality: opts.jpeg_quality,
                mapping: frame.mapping,
            };

            let user_prompt = build_user_prompt(&opts.task, step, &frame, &history);

            // Push fresh JPEG frame + turn trigger over the open persistent WebSocket.
            let req_started = Instant::now();
            for outbound in encode_frame_and_turn(opts.provider, &frame.jpeg, &user_prompt, true) {
                transport.send_text(outbound).await?;
            }

            // Stream action lines incrementally the moment deltas arrive over the WebSocket.
            let mut parser = StreamingActionParser::new();
            let mut credit = WaitBudget::zero();
            let mut first_delta_seen = false;
            let mut step_actions = 0u32;
            let mut step_output = String::new();
            let mut finished_run = false;
            let turn_deadline = Instant::now() + Duration::from_millis(opts.turn_timeout_ms);

            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let rem = turn_deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    let msg = format!("Realtime turn {step} timed out after {} ms", opts.turn_timeout_ms);
                    anomalies.push(msg.clone());
                    if let Some(ref mut rec) = trace {
                        let _ = rec.record(&TraceEvent::Anomaly {
                            step,
                            kind: AnomalyKind::ActionTimeout,
                            detail: msg,
                        });
                    }
                    break;
                }

                let incoming = match tokio::time::timeout(rem, transport.recv_text()).await {
                    Ok(Ok(Some(raw))) => raw,
                    Ok(Ok(None)) => {
                        summary = "Realtime WebSocket closed by server".into();
                        finished_run = true;
                        break;
                    }
                    Ok(Err(e)) => {
                        let msg = format!("Realtime transport error: {e}");
                        anomalies.push(msg.clone());
                        if let Some(ref mut rec) = trace {
                            let _ = rec.record(&TraceEvent::Anomaly {
                                step,
                                kind: AnomalyKind::ModelError,
                                detail: msg.clone(),
                            });
                        }
                        summary = msg;
                        finished_run = true;
                        break;
                    }
                    Err(_) => {
                        let msg = format!("Realtime recv timed out at step {step}");
                        anomalies.push(msg.clone());
                        break;
                    }
                };

                match decode_server_message(opts.provider, &incoming) {
                    RealtimeServerEvent::SessionReady | RealtimeServerEvent::Ignored => continue,
                    RealtimeServerEvent::Error(err) => {
                        let msg = format!("Realtime server error: {err}");
                        anomalies.push(msg.clone());
                        if let Some(ref mut rec) = trace {
                            let _ = rec.record(&TraceEvent::Anomaly {
                                step,
                                kind: AnomalyKind::ModelError,
                                detail: msg.clone(),
                            });
                        }
                        summary = msg;
                        finished_run = true;
                        break;
                    }
                    RealtimeServerEvent::TextDelta(delta) => {
                        step_output.push_str(&delta);
                        if !first_delta_seen {
                            first_delta_seen = true;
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
                                Action::Checkpoint { label } => checkpoints.push(label),
                                Action::Done { summary: s } => {
                                    passed = true;
                                    summary = s;
                                    finished_run = true;
                                    break;
                                }
                                Action::Fail { reason } => {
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
                    RealtimeServerEvent::TurnComplete => {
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
                            history.push(outcome.dsl.clone());
                            match action {
                                Action::Checkpoint { label } => checkpoints.push(label),
                                Action::Done { summary: s } => {
                                    passed = true;
                                    summary = s;
                                    finished_run = true;
                                    break;
                                }
                                Action::Fail { reason } => {
                                    passed = false;
                                    summary = format!("FAIL: {reason}");
                                    anomalies.push(summary.clone());
                                    finished_run = true;
                                    break;
                                }
                                _ => {}
                            }
                        }
                        break;
                    }
                }
            }

            // Realtime persistent sessions send system_prompt once on setup (step 1 only).
            let sys_for_turn = if step == 1 { system_prompt.as_str() } else { "" };
            token_usage.record_turn(
                sys_for_turn,
                &user_prompt,
                frame.width,
                frame.height,
                frame.jpeg.len(),
                &step_output,
            );

            if finished_run {
                break;
            }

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
            summary = format!(
                "Reached max_turns ({}) without terminal done/fail",
                opts.max_turns
            );
        }

        let total_ms = started.elapsed().as_millis() as u64;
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
            trace_dir: trace.as_ref().map(|t| t.dir().display().to_string()),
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
