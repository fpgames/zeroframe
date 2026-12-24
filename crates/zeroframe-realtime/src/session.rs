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
    AnomalyKind, CaptureTarget, CoordSpace, CursorSpeed, ExecutionMode, ExpectationCheck,
    TestReport, TestTraceRecorder, TokenUsage, TraceEvent, WaitBudget,
};
use zeroframe_dsl::{Action, StreamingActionParser};
use zeroframe_engine::claim::{Claim, Next, Refused};
use zeroframe_engine::prompt::{build_verify_system_prompt, build_verify_user_prompt, parse_cause, parse_verdicts};
use zeroframe_engine::review::{ReviewMode, checklist, input_log_line, review_log};
use zeroframe_engine::screen::Reacted;
use zeroframe_engine::taken::TakenInput;
use zeroframe_engine::{
    ExecutionContext, KeyframeLog, ScreenWatch, TypedText, bind_target, build_system_prompt, build_user_prompt,
    ensure_target_focused, execute_action,
    executor::{background_input_ignored, wait_for_screen_stable},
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
    /// What the screen must show for the run to pass; empty means the task itself.
    pub expectations: Vec<String>,
    /// What must hold for the run to count at all, checked like the expectations.
    pub preconditions: Vec<String>,
    /// Steps the reviewer checks were done as written and in this order.
    pub checked_steps: Vec<String>,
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
            expectations: Vec::new(),
            preconditions: Vec::new(),
            checked_steps: Vec::new(),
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
                coords: Some(opts.coord_space),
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
        let watch = ScreenWatch::default();
        let mut prev_step_inputs = 0u32;
        let mut last_reacted: Option<Reacted> = None;
        let mut unverified_claims: Vec<String> = Vec::new();
        let mut verification: Vec<ExpectationCheck> = Vec::new();
        let mut refused = Refused::default();
        // Nothing showed the app at fault.
        let mut inconclusive = false;
        let mut taken = TakenInput::default();
        let mut keyframes = KeyframeLog::default();
        let mut typed_text = TypedText::default();
        let mut screen_reactions = 0u32;
        let checks = checklist(&opts.task, &opts.preconditions, &opts.checked_steps, &opts.expectations);
        let mut input_log: Vec<String> = Vec::new();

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
                None => {
                    let f = self
                        .platform
                        .capture(&opts.target, opts.max_image_width, opts.jpeg_quality)
                        .await
                        .map_err(|e| RealtimeError::Platform(e.to_string()))?;
                    watch.saw(&f.luma);
                    f
                }
            };
            ensure_target_focused(&self.platform, frame.window.as_ref(), opts.mode).await;
            let capture_ms = cap_t0.elapsed().as_millis() as u64;

            if bound_pid.is_none()
                && let Some(ref win) = frame.window
            {
                bound_pid = Some(win.pid);
            }

            // Did the previous turn's input do anything visible, beyond the screen's own animation?
            let shown = if prev_step_inputs > 0 { watch.shown(&frame.luma) } else { None };
            let reacted = shown.filter(|&s| s != Reacted::CannotTell).map(|s| s == Reacted::Yes);
            watch.begin(&frame.luma);
            keyframes.observed(step, &frame, watch.ambient().as_ref());
            if reacted == Some(true) {
                screen_reactions += 1;
            }
            match reacted {
                Some(false) => unchanged_streak += 1,
                Some(true) => unchanged_streak = 0,
                None => {}
            }
            if let Some(shown) = shown.filter(|&s| s != Reacted::CannotTell) {
                taken.looked(shown != Reacted::No);
            }
            if opts.mode == ExecutionMode::Background
                && taken.never_taken()
                && opts.freeze_threshold_steps > 0
                && unchanged_streak >= opts.freeze_threshold_steps
            {
                summary = background_input_ignored(unchanged_streak);
                inconclusive = true;
                anomalies.push(summary.clone());
                break;
            }
            if shown.is_some() {
                last_reacted = shown;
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
                    "Possible game freeze: input had no visible effect for {unchanged_streak} consecutive turns (screen's own animation ignored)"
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
                watch: watch.clone(),
            };

            let user_prompt =
                build_user_prompt(&opts.task, step, &frame, opts.coord_space, shown, &history);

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
            let mut step_inputs = 0u32;
            let mut step_output = String::new();
            let mut finished_run = false;
            // After `done`/`fail` the rest of the reply is read but not executed.
            let mut ignore_rest = false;
            let mut claimed: Option<Claim> = None;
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
                        inconclusive = true;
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
                        inconclusive = true;
                        finished_run = true;
                        break;
                    }
                    Err(_) => {
                        let msg = format!("Realtime recv timed out at step {step}");
                        anomalies.push(msg.clone());
                        break;
                    }
                };

                let (actions, turn_complete) = match decode_server_message(opts.provider, &incoming) {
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
                        inconclusive = true;
                        finished_run = true;
                        break;
                    }
                    RealtimeServerEvent::TextDelta(delta) => {
                        step_output.push_str(&delta);
                        if !first_delta_seen {
                            first_delta_seen = true;
                            credit = WaitBudget::from_since(req_started);
                        }
                        (parser.feed(&delta), false)
                    }
                    RealtimeServerEvent::TurnComplete => (parser.finish(), true),
                };

                for action in actions {
                    if ignore_rest || stop.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Action::Done { .. } | Action::Fail { .. } = &action {
                        if step_inputs > 0 {
                            history.push(format!(
                                "{} -> REJECTED: the same reply sent input. Look at the new screen first.",
                                action.to_dsl()
                            ));
                        } else {
                            claimed = match action {
                                Action::Done { summary } => Some(Claim::Done(summary)),
                                Action::Fail { reason } => Some(Claim::Fail(reason)),
                                _ => None,
                            };
                        }
                        ignore_rest = true;
                        break;
                    }
                    step_actions += 1;
                    total_actions += 1;
                    typed_text
                        .before_action(&self.platform, &ctx, &action, step, &stop, &mut keyframes, trace.as_mut())
                        .await;
                    let mut outcome = execute_action(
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
                    typed_text.after_action(&action, &outcome);
                    if action.is_input() {
                        taken.sent(&action);
                        step_inputs += 1;
                        if step_inputs == 1 {
                            // What the screen did by itself before this step's first input.
                            keyframes.learned(watch.ambient().as_ref());
                        }
                    }
                    history.push(outcome.history_line());
                    input_log.extend(input_log_line(step, &action, &outcome));
                    if outcome.blocked {
                        let msg = format!(
                            "Stopped for safety: {}",
                            outcome.error.as_deref().unwrap_or("input refused")
                        );
                        anomalies.push(msg.clone());
                        if let Some(ref mut rec) = trace {
                            let _ = rec.record(&TraceEvent::Anomaly {
                                step,
                                kind: AnomalyKind::InputBlocked,
                                detail: msg.clone(),
                            });
                        }
                        summary = msg;
                        inconclusive = true;
                        finished_run = true;
                        ignore_rest = true;
                        break;
                    }
                    match action {
                        Action::Checkpoint { label } if outcome.ok => {
                            if let Some(shot) = outcome.keyframe.take() {
                                keyframes.checkpoint(step, &label, &shot.0, watch.ambient().as_ref());
                            }
                            checkpoints.push(label);
                        }
                        Action::Assert { expectation } => unverified_claims.push(expectation),
                        _ => {}
                    }
                }
                if turn_complete || (finished_run && ignore_rest) {
                    break;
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
            prev_step_inputs = step_inputs;

            if step_inputs == 0 {
                keyframes.learned(watch.ambient().as_ref());
            }
            if let Some(claim) = claimed.filter(|_| !finished_run) {
                let fresh = self
                    .platform
                    .capture(&opts.target, opts.max_image_width, opts.jpeg_quality)
                    .await
                    .map_err(|e| RealtimeError::Platform(e.to_string()))?;
                let shots = keyframes.review_image(&fresh, watch.ambient().as_ref());
                if let Some(ref mut rec) = trace {
                    let shot = rec
                        .save_screenshot(&format!("step_{step}_verify"), &shots.jpeg)
                        .ok()
                        .map(|p| p.display().to_string());
                    let _ = rec.record(&TraceEvent::Checkpoint {
                        step,
                        label: "verify".into(),
                        screenshot_path: shot,
                    });
                }
                let mut facts = vec![format!("Actions run: {total_actions}")];
                if let Some(r) = last_reacted {
                    facts.push(format!("Screen reacted to the latest inputs: {}", r.words()));
                }
                let inputs = &review_log(&input_log);
                // The session's instructions are the agent's; this turn carries the reviewer's own.
                let prompt = format!(
                    "{}\n\n{}",
                    build_verify_system_prompt(),
                    build_verify_user_prompt(&opts.task, &checks, &shots, inputs, &facts, opts.coord_space, ReviewMode::Standard)
                );
                let reply = self
                    .realtime_reply(transport, opts.provider, &shots.jpeg, &prompt, opts.turn_timeout_ms)
                    .await;
                token_usage.record_turn(
                    "",
                    &prompt,
                    shots.width,
                    shots.height,
                    shots.jpeg.len(),
                    reply.as_deref().unwrap_or(""),
                );
                let cause = reply.as_ref().ok().and_then(|text| parse_cause(text));
                let checks = match reply {
                    Ok(text) => parse_verdicts(&text, &checks, &shots),
                    Err(e) => checks
                        .iter()
                        .map(|c| {
                            ExpectationCheck::unsure(&c.text, format!("the reviewer request failed: {e}"))
                                .with_kind(c.kind.name())
                        })
                        .collect(),
                };
                if let Some(ref mut rec) = trace {
                    for c in &checks {
                        let cited = if c.frames.is_empty() {
                            String::new()
                        } else {
                            format!(" [{}]", c.frames.join(", "))
                        };
                        let _ = rec.record(&TraceEvent::Assertion {
                            step,
                            expectation: c.subject(),
                            passed: c.passed(),
                            verified: true,
                            detail: format!("{}: {}{cited}", c.verdict, c.evidence),
                        });
                    }
                }
                verification = checks;
                match refused.weigh(&claim, &verification, cause.as_ref(), step == opts.max_turns) {
                    Next::Pass(said) => {
                        passed = true;
                        summary = said;
                        break;
                    }
                    Next::GoOn(told) => {
                        keyframes.sent_back();
                        history.push(told);
                        cached_frame = Some(fresh);
                        continue;
                    }
                    Next::Stop { summary: why, inconclusive: open } => {
                        summary = why;
                        inconclusive = open;
                        if !open {
                            anomalies.push(summary.clone());
                        }
                        break;
                    }
                }
            }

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
                "Reached max_turns ({}) without a verified done/fail",
                opts.max_turns
            );
            // A screen that no longer reacts is the app's, until shown otherwise.
            inconclusive = unchanged_streak < opts.freeze_threshold_steps;
        }

        let total_ms = started.elapsed().as_millis() as u64;
        let report = TestReport {
            run_id,
            task: opts.task,
            passed,
            inconclusive,
            total_steps: last_step,
            total_actions,
            total_ms,
            checkpoints,
            anomalies,
            summary: summary.clone(),
            trace_dir: trace.as_ref().map(|t| t.dir().display().to_string()),
            token_usage,
            verification,
            unverified_claims,
            screen_reactions,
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

    /// Send one frame + prompt as a turn and collect the reply text until the turn completes.
    async fn realtime_reply<T: RealtimeTransport + ?Sized>(
        &self,
        transport: &mut T,
        provider: RealtimeProviderKind,
        jpeg: &[u8],
        prompt: &str,
        timeout_ms: u64,
    ) -> std::result::Result<String, String> {
        for outbound in encode_frame_and_turn(provider, jpeg, prompt, true) {
            transport.send_text(outbound).await.map_err(|e| e.to_string())?;
        }
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut text = String::new();
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(format!("no reply within {timeout_ms} ms"));
            }
            let raw = match tokio::time::timeout(rem, transport.recv_text()).await {
                Ok(Ok(Some(raw))) => raw,
                Ok(Ok(None)) => return Err("connection closed".into()),
                Ok(Err(e)) => return Err(e.to_string()),
                Err(_) => return Err(format!("no reply within {timeout_ms} ms")),
            };
            match decode_server_message(provider, &raw) {
                RealtimeServerEvent::TextDelta(d) => text.push_str(&d),
                RealtimeServerEvent::TurnComplete => return Ok(text),
                RealtimeServerEvent::Error(e) => return Err(e),
                RealtimeServerEvent::SessionReady | RealtimeServerEvent::Ignored => {}
            }
        }
    }
}
