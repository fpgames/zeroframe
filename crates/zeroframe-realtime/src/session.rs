//! Realtime multimodal black-box testing runner with true full-duplex continuous frame streaming.
//!
//! Shares ZeroFrame's persistent hot frame stream (`DesktopPlatform`), 256×160 Luma dirty-rect
//! gating, animation-aware `changed_share`, incremental `StreamingActionParser`, `WaitBudget` RTT
//! deduction, PID crash/freeze anomaly detection, and `TestTraceRecorder` (trace.jsonl +
//! report.json + report.html + junit.xml).
//!
//! In full-duplex mode (`run_ws` / `run_with_split` with `full_duplex: true`), an independent
//! background frame pump samples the hot GPU capture stream at `stream_fps`, pushes dirty frames
//! concurrently over the open WebSocket while the model is thinking or actions are executing,
//! feeds the freshest frame straight into the next turn without duplicate uploads, and triggers
//! mid-reply barge-in cancellation when a major scene transition invalidates queued actions.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::time::MissedTickBehavior;
use uuid::Uuid;
use zeroframe_core::{
    AnomalyKind, CaptureTarget, CapturedFrame, CoordSpace, CursorSpeed, ExecutionMode,
    ExpectationCheck, LumaGrid, TestReport, TestTraceRecorder, TokenUsage, TraceEvent, WaitBudget,
    changed_share,
};
use zeroframe_dsl::{Action, StreamingActionParser};
use zeroframe_engine::claim::{Claim, Next, Refused};
use zeroframe_engine::click_guard::{ClickCheck, ClickGuard};
use zeroframe_engine::prompt::{
    build_verify_system_prompt, build_verify_user_prompt, parse_cause, parse_verdicts,
};
use zeroframe_engine::review::{ReviewMode, checklist, input_log_line, review_log};
use zeroframe_engine::screen::Reacted;
use zeroframe_engine::taken::TakenInput;
use zeroframe_engine::{
    ActionOutcome, ExecutionContext, ForegroundBurst, KeyframeLog, ReviewInput, ScreenWatch,
    TypedText, bind_target, build_system_prompt, build_user_prompt, execute_action,
    executor::{background_input_ignored, wait_for_screen_stable},
    review as review_run,
};
use zeroframe_platform::DesktopPlatform;
use zeroframe_providers::VisionProvider;

use crate::protocol::{
    RealtimeProviderKind, RealtimeServerEvent, build_ws_endpoint, decode_server_message,
    encode_frame_and_turn, encode_frame_only, encode_response_cancel, encode_session_setup,
    encode_turn_trigger, find_realtime_spec,
};
use crate::transport::{RealtimeReceiver, RealtimeSender, RealtimeTransport, WebSocketTransport};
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
    /// What the reviewer is told the run was about. `None`: the task.
    pub review_task: Option<String>,
    /// How the reviewer looks at the run (`standard` / `describe` / `close_look`).
    pub review_mode: ReviewMode,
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
    /// Hold back a click whose target changed since the screenshot it was planned on (default: `true`).
    pub click_guard: bool,
    /// Enable full-duplex continuous frame streaming over split WebSockets (default: true).
    pub full_duplex: bool,
    /// Background frame pump polling rate in Hz (clamped to `0.5..=10.0`, default: `3.0`).
    pub stream_fps: f32,
    /// Minimum animation-filtered changed screen share (`0.0..=1.0`) required to push a
    /// background stream frame, avoiding wasted visual tokens on static screens (default: `0.015`).
    pub stream_change_threshold: f32,
    /// Optional keepalive interval (ms) to push a frame even when static (`0` = dirty frames only).
    pub stream_keepalive_ms: u64,
    /// Cancel and drop stale queued follow-up actions when a major scene change occurs mid-reply
    /// after an earlier action already took effect (default: `true`).
    pub barge_in_on_scene_change: bool,
    /// Animation-filtered changed share considered a major scene change for barge-in (default: `0.35`).
    pub barge_in_threshold: f32,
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
            review_task: None,
            review_mode: ReviewMode::Describe,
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
            click_guard: true,
            full_duplex: true,
            stream_fps: 3.0,
            stream_change_threshold: 0.015,
            stream_keepalive_ms: 0,
            barge_in_on_scene_change: true,
            barge_in_threshold: 0.35,
        }
    }
}

#[derive(Default)]
struct StreamState {
    last_pushed_luma: Option<LumaGrid>,
    pending_frame: Option<CapturedFrame>,
    unaccounted_bytes: u64,
    unaccounted_frames: u64,
    total_pushed_frames: u64,
    scene_change_epoch: u64,
}

struct StreamHub {
    state: Mutex<StreamState>,
    paused: AtomicBool,
    in_flight_reply: AtomicBool,
    pump_stop: AtomicBool,
    barge_notify: Notify,
    /// Serializes outbound frame pushes against turn headers and verification review pauses.
    pause_gate: AsyncMutex<()>,
}

impl Default for StreamHub {
    fn default() -> Self {
        Self {
            state: Mutex::new(StreamState::default()),
            paused: AtomicBool::new(false),
            in_flight_reply: AtomicBool::new(false),
            pump_stop: AtomicBool::new(false),
            barge_notify: Notify::new(),
            pause_gate: AsyncMutex::new(()),
        }
    }
}

impl StreamHub {
    fn record_turn_frame(&self, luma: &LumaGrid) {
        if let Ok(mut st) = self.state.lock() {
            st.last_pushed_luma = Some(luma.clone());
            st.pending_frame = None;
        }
    }

    fn take_pending_frame(&self) -> Option<CapturedFrame> {
        self.state.lock().ok()?.pending_frame.take()
    }

    fn invalidate_pending_frame(&self) {
        if let Ok(mut st) = self.state.lock() {
            st.pending_frame = None;
        }
    }

    fn has_pending_frame(&self) -> bool {
        self.state
            .lock()
            .ok()
            .is_some_and(|st| st.pending_frame.is_some())
    }

    fn scene_change_epoch(&self) -> u64 {
        self.state
            .lock()
            .ok()
            .map(|st| st.scene_change_epoch)
            .unwrap_or(0)
    }

    fn drain_pushed_stats(&self) -> (u64, u64) {
        if let Ok(mut st) = self.state.lock() {
            let frames = st.unaccounted_frames;
            let bytes = st.unaccounted_bytes;
            st.unaccounted_frames = 0;
            st.unaccounted_bytes = 0;
            (frames, bytes)
        } else {
            (0, 0)
        }
    }
}

#[async_trait]
trait SessionIo: Send {
    async fn send_text(&mut self, text: String) -> Result<()>;
    async fn recv_text(&mut self) -> Result<Option<String>>;
    fn pump_sender(&self) -> Option<Arc<dyn RealtimeSender>>;
}

struct SplitSessionIo<'a> {
    sender: Arc<dyn RealtimeSender>,
    receiver: &'a mut (dyn RealtimeReceiver + 'a),
}

#[async_trait]
impl SessionIo for SplitSessionIo<'_> {
    async fn send_text(&mut self, text: String) -> Result<()> {
        self.sender.send_text(text).await
    }

    async fn recv_text(&mut self) -> Result<Option<String>> {
        self.receiver.recv_text().await
    }

    fn pump_sender(&self) -> Option<Arc<dyn RealtimeSender>> {
        Some(Arc::clone(&self.sender))
    }
}

struct UnsplitSessionIo<'a, T: RealtimeTransport + ?Sized> {
    transport: &'a mut T,
}

#[async_trait]
impl<T: RealtimeTransport + ?Sized> SessionIo for UnsplitSessionIo<'_, T> {
    async fn send_text(&mut self, text: String) -> Result<()> {
        self.transport.send_text(text).await
    }

    async fn recv_text(&mut self) -> Result<Option<String>> {
        self.transport.recv_text().await
    }

    fn pump_sender(&self) -> Option<Arc<dyn RealtimeSender>> {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_frame_pump(
    platform: Arc<dyn DesktopPlatform>,
    sender: Arc<dyn RealtimeSender>,
    hub: Arc<StreamHub>,
    watch: ScreenWatch,
    provider: RealtimeProviderKind,
    target: CaptureTarget,
    max_image_width: u32,
    jpeg_quality: u8,
    stream_fps: f32,
    change_threshold: f32,
    keepalive_ms: u64,
    barge_in_threshold: f32,
    stop: Arc<AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    let fps = stream_fps.clamp(0.5, 10.0);
    let period = Duration::from_millis((1000.0 / fps).round().max(50.0) as u64);
    let keepalive = (keepalive_ms > 0).then(|| Duration::from_millis(keepalive_ms));

    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(period);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        // Consume the immediate tick 0 so step 1 sends the initial frame + task prompt first.
        ticker.tick().await;
        let mut last_push = Instant::now();

        loop {
            ticker.tick().await;
            if stop.load(Ordering::Relaxed) || hub.pump_stop.load(Ordering::Acquire) {
                break;
            }
            if hub.paused.load(Ordering::Acquire) {
                continue;
            }

            let _gate = hub.pause_gate.lock().await;
            if stop.load(Ordering::Relaxed)
                || hub.pump_stop.load(Ordering::Acquire)
                || hub.paused.load(Ordering::Acquire)
            {
                continue;
            }

            let Ok(frame) = platform
                .capture(&target, max_image_width, jpeg_quality)
                .await
            else {
                continue;
            };

            let prev_luma = hub
                .state
                .lock()
                .ok()
                .and_then(|st| st.last_pushed_luma.clone());
            let share = match prev_luma {
                Some(ref prev) => changed_share(prev, &frame.luma, watch.ambient().as_ref()),
                None => 1.0,
            };
            let due_keepalive = keepalive.is_some_and(|ka| last_push.elapsed() >= ka);
            if share < change_threshold && !due_keepalive {
                continue;
            }
            if share >= barge_in_threshold {
                // A real page/scene transition occurred while watching; do not let it pollute
                // ScreenWatch's ambient animation model.
                watch.discard_learning(false);
            }

            let jpeg_bytes = frame.jpeg.len() as u64;
            let mut push_ok = true;
            for outbound in encode_frame_only(provider, &frame.jpeg) {
                if sender.send_text(outbound).await.is_err() {
                    push_ok = false;
                    break;
                }
            }
            if !push_ok {
                break;
            }
            last_push = Instant::now();

            let mut should_barge = false;
            if let Ok(mut st) = hub.state.lock() {
                st.last_pushed_luma = Some(frame.luma.clone());
                st.pending_frame = Some(frame);
                st.unaccounted_frames += 1;
                st.unaccounted_bytes += jpeg_bytes;
                st.total_pushed_frames += 1;
                if hub.in_flight_reply.load(Ordering::Acquire) && share >= barge_in_threshold {
                    st.scene_change_epoch += 1;
                    should_barge = true;
                }
            }
            if should_barge {
                hub.barge_notify.notify_waiters();
            }
        }
    })
}

pub struct RealtimeAgentRunner {
    platform: Arc<dyn DesktopPlatform>,
    reviewer: Option<Arc<dyn VisionProvider>>,
}

impl RealtimeAgentRunner {
    pub fn new(platform: Arc<dyn DesktopPlatform>) -> Self {
        Self {
            platform,
            reviewer: None,
        }
    }

    /// Use an independent vision provider (with full `ReviewMode`: `standard` / `describe` /
    /// `close_look`) to inspect the run's keyframes and judge expectations instead of asking the
    /// realtime video-stream session to grade itself.
    pub fn with_reviewer(mut self, reviewer: Arc<dyn VisionProvider>) -> Self {
        self.reviewer = Some(reviewer);
        self
    }

    /// Connect to a live realtime multimodal WebSocket endpoint and run the closed-loop session.
    /// Automatically uses split full-duplex WebSocket streaming when `opts.full_duplex` is true.
    pub async fn run_ws(
        &self,
        opts: RealtimeRunOptions,
        stop: Arc<AtomicBool>,
    ) -> Result<TestReport> {
        let spec_id = opts.provider.spec_id();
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
        let transport = WebSocketTransport::connect(&url, &headers).await?;
        let (sender, mut receiver) = transport.split();
        let res = self
            .run_with_split(Arc::clone(&sender), receiver.as_mut(), opts, &model, stop)
            .await;
        let _ = sender.close().await;
        res
    }

    /// Execute a full-duplex realtime closed-loop session over independent sender/receiver halves.
    pub async fn run_with_split(
        &self,
        sender: Arc<dyn RealtimeSender>,
        receiver: &mut dyn RealtimeReceiver,
        opts: RealtimeRunOptions,
        model: &str,
        stop: Arc<AtomicBool>,
    ) -> Result<TestReport> {
        let mut io = SplitSessionIo { sender, receiver };
        self.run_engine(&mut io, opts, model, stop).await
    }

    /// Execute a realtime closed-loop session over any unsplit `RealtimeTransport` (turn-based).
    pub async fn run_with_transport<T: RealtimeTransport + ?Sized>(
        &self,
        transport: &mut T,
        opts: RealtimeRunOptions,
        model: &str,
        stop: Arc<AtomicBool>,
    ) -> Result<TestReport> {
        let mut io = UnsplitSessionIo { transport };
        self.run_engine(&mut io, opts, model, stop).await
    }

    async fn run_engine<IO: SessionIo + ?Sized>(
        &self,
        io: &mut IO,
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

        // Send initial session configuration over the persistent socket and await setup ack so
        // frame pumps never race ahead of server-side session initialization.
        let system_prompt = build_system_prompt(opts.coord_space, opts.game_testing);
        let setup_msg = encode_session_setup(opts.provider, model, &system_prompt);
        io.send_text(setup_msg)
            .await
            .map_err(|e| RealtimeError::Connect(format!("session setup send failed: {e}")))?;
        let setup_deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let rem = setup_deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            match tokio::time::timeout(rem, io.recv_text()).await {
                Ok(Ok(Some(raw))) => match decode_server_message(opts.provider, &raw) {
                    RealtimeServerEvent::SessionReady => break,
                    RealtimeServerEvent::Error(err) => {
                        return Err(RealtimeError::Connect(format!(
                            "realtime server rejected session setup: {err}"
                        )));
                    }
                    _ => {}
                },
                Ok(Ok(None)) => {
                    return Err(RealtimeError::Connect(
                        "realtime server closed connection during session setup".into(),
                    ));
                }
                Ok(Err(e)) => {
                    return Err(RealtimeError::Connect(format!(
                        "realtime setup failed: {e}"
                    )));
                }
                Err(_) => break,
            }
        }

        // Warm up the independent reviewer in the background while the realtime session runs.
        let ready = self.reviewer.as_ref().map(|r| {
            let r = Arc::clone(r);
            tokio::spawn(async move { r.prepare().await })
        });

        let mut history: Vec<String> = Vec::new();
        let mut checkpoints: Vec<String> = Vec::new();
        let mut anomalies: Vec<String> = Vec::new();
        let mut total_actions = 0u32;
        let mut total_inputs = 0u32;
        let mut failed_inputs = 0u32;
        let mut wait_timeouts = 0u32;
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
        let mut clicks = ClickGuard::new(opts.click_guard);
        let mut screen_reactions = 0u32;
        let checks = checklist(
            &opts.task,
            &opts.preconditions,
            &opts.checked_steps,
            &opts.expectations,
        );
        let mut input_log: Vec<String> = Vec::new();

        let hub = Arc::new(StreamHub::default());
        let pump_handle = if opts.full_duplex {
            io.pump_sender().map(|pump_sender| {
                spawn_frame_pump(
                    Arc::clone(&self.platform),
                    pump_sender,
                    Arc::clone(&hub),
                    watch.clone(),
                    opts.provider,
                    opts.target.clone(),
                    opts.max_image_width,
                    opts.jpeg_quality,
                    opts.stream_fps,
                    opts.stream_change_threshold,
                    opts.stream_keepalive_ms,
                    opts.barge_in_threshold,
                    Arc::clone(&stop),
                )
            })
        } else {
            None
        };

        let mut active_mode = opts.mode.initial_effective();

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

            // Acquire freshest frame: prefer a frame already captured & pushed by the background
            // full-duplex pump (0 ms capture wait, zero duplicate JPEG upload), then settled cache,
            // then direct hot-stream grab.
            let cap_t0 = Instant::now();
            let (frame, already_pushed) = if let Some(streamed) = hub.take_pending_frame() {
                cached_frame = None;
                watch.saw(&streamed.luma);
                (streamed, true)
            } else if let Some(settled) = cached_frame.take() {
                (settled, false)
            } else {
                let f = self
                    .platform
                    .capture(&opts.target, opts.max_image_width, opts.jpeg_quality)
                    .await
                    .map_err(|e| RealtimeError::Platform(e.to_string()))?;
                watch.saw(&f.luma);
                (f, false)
            };
            let capture_ms = cap_t0.elapsed().as_millis() as u64;

            if bound_pid.is_none()
                && let Some(ref win) = frame.window
            {
                bound_pid = Some(win.pid);
            }

            // Did the previous turn's input do anything visible, beyond the screen's own animation?
            let shown = if prev_step_inputs > 0 {
                watch.shown(&frame.luma)
            } else {
                None
            };
            let reacted = shown
                .filter(|&s| s != Reacted::CannotTell)
                .map(|s| s == Reacted::Yes);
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
            let fallback_threshold = if opts.freeze_threshold_steps > 0 {
                opts.freeze_threshold_steps.saturating_sub(1).clamp(1, 2)
            } else {
                2
            };
            if opts.mode.allows_foreground_fallback()
                && active_mode == ExecutionMode::Background
                && taken.never_taken()
                && unchanged_streak >= fallback_threshold
            {
                active_mode = ExecutionMode::Foreground;
                unchanged_streak = 0;
                let note = format!(
                    "Background input had no visible effect after {fallback_threshold} step(s); automatically degraded to brief foreground burst mode (focus & cursor restored after each turn)"
                );
                tracing::info!("{note}");
                history.push(format!("[mode] {note}"));
                if let Some(ref mut rec) = trace {
                    let _ = rec.record(&TraceEvent::Action {
                        step,
                        dsl: "mode foreground_fallback".into(),
                        exec_ms: 0,
                        wait_saved_ms: 0,
                        ok: true,
                        error: None,
                        note: Some(note),
                    });
                }
            } else if active_mode == ExecutionMode::Background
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
                mode: active_mode,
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

            // Serialize turn outbound messages against the background pump, then immediately
            // release so the pump can keep streaming dirty frames while the model replies.
            let req_started = Instant::now();
            {
                let _send_gate = hub.pause_gate.lock().await;
                let outbound_msgs = if already_pushed {
                    encode_turn_trigger(opts.provider, &user_prompt)
                } else {
                    hub.record_turn_frame(&frame.luma);
                    encode_frame_and_turn(opts.provider, &frame.jpeg, &user_prompt, true)
                };
                for outbound in outbound_msgs {
                    io.send_text(outbound).await?;
                }
            }

            // Stream action lines incrementally the moment deltas arrive over the WebSocket,
            // with full-duplex barge-in if a major scene change invalidates stale follow-up actions.
            let mut parser = StreamingActionParser::new();
            let mut credit = WaitBudget::zero();
            let mut first_delta_seen = false;
            let mut step_actions = 0u32;
            let mut step_inputs = 0u32;
            let mut step_output = String::new();
            let mut finished_run = false;
            // After `done`/`fail` or barge-in, the rest of the reply is drained but not executed.
            let mut ignore_rest = false;
            let mut barge_in_sent = false;
            let mut barge_drain_deadline: Option<Instant> = None;
            let mut claimed: Option<Claim> = None;
            let turn_deadline = Instant::now() + Duration::from_millis(opts.turn_timeout_ms);

            let turn_epoch = hub.scene_change_epoch();
            hub.in_flight_reply.store(true, Ordering::Release);
            let mut burst = ForegroundBurst::from_env();
            clicks.observed();

            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let effective_deadline = match barge_drain_deadline {
                    Some(bd) => turn_deadline.min(bd),
                    None => turn_deadline,
                };
                let rem = effective_deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    if barge_in_sent {
                        // Drain cap reached after cancel; proceed directly to the fresh frame.
                        break;
                    }
                    let msg = format!(
                        "Realtime turn {step} timed out after {} ms",
                        opts.turn_timeout_ms
                    );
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

                let can_barge = opts.full_duplex
                    && opts.barge_in_on_scene_change
                    && step_inputs > 0
                    && !ignore_rest
                    && !barge_in_sent;

                let incoming = if can_barge && hub.scene_change_epoch() != turn_epoch {
                    // Scene already jumped while executing the previous action; trigger barge-in now.
                    ignore_rest = true;
                    barge_in_sent = true;
                    barge_drain_deadline = Some(Instant::now() + Duration::from_millis(250));
                    if let Some(cancel_msg) = encode_response_cancel(opts.provider) {
                        let _ = io.send_text(cancel_msg).await;
                    }
                    history.push(
                        "[barge-in] scene changed mid-reply; dropped stale follow-up actions"
                            .into(),
                    );
                    continue;
                } else {
                    tokio::select! {
                        biased;
                        () = hub.barge_notify.notified(), if can_barge => {
                            if hub.scene_change_epoch() != turn_epoch {
                                ignore_rest = true;
                                barge_in_sent = true;
                                barge_drain_deadline = Some(Instant::now() + Duration::from_millis(250));
                                if let Some(cancel_msg) = encode_response_cancel(opts.provider) {
                                    let _ = io.send_text(cancel_msg).await;
                                }
                                history.push(
                                    "[barge-in] scene changed mid-reply; dropped stale follow-up actions"
                                        .into(),
                                );
                            }
                            continue;
                        }
                        recv = tokio::time::timeout(rem, io.recv_text()) => match recv {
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
                                if barge_in_sent {
                                    break;
                                }
                                let msg = format!("Realtime recv timed out at step {step}");
                                anomalies.push(msg.clone());
                                break;
                            }
                        }
                    }
                };

                let (actions, turn_complete) = match decode_server_message(opts.provider, &incoming) {
                    RealtimeServerEvent::SessionReady | RealtimeServerEvent::Ignored => continue,
                    RealtimeServerEvent::Interrupted => (Vec::new(), true),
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
                    // Clicks are checked against the live screen before they are sent, just like
                    // `AgentRunner`, so stale clicks are held back instead of hitting the wrong target.
                    let mut planned = None;
                    let mut moved_ctx = None;
                    if action.is_input() {
                        match clicks
                            .check(&self.platform, &ctx, &frame, &action, step)
                            .await
                        {
                            ClickCheck::NotAClick => {}
                            ClickCheck::Send(p) => {
                                if let Some(m) = p.mapping {
                                    let mut c = ctx.clone();
                                    c.mapping = m;
                                    moved_ctx = Some(c);
                                }
                                planned = Some(p);
                            }
                            ClickCheck::Hold(p) => {
                                history.push(format!(
                                    "{} -> NOT SENT: {}. Look at the new screenshot before deciding again.",
                                    action.to_dsl(),
                                    p.reason()
                                ));
                                clicks.held(p, trace.as_mut());
                                ignore_rest = true;
                                if opts.full_duplex && !barge_in_sent {
                                    barge_in_sent = true;
                                    barge_drain_deadline =
                                        Some(Instant::now() + Duration::from_millis(250));
                                    if let Some(cancel_msg) = encode_response_cancel(opts.provider) {
                                        let _ = io.send_text(cancel_msg).await;
                                    }
                                }
                                break;
                            }
                        }
                    }
                    step_actions += 1;
                    total_actions += 1;
                    typed_text
                        .before_action(
                            &self.platform,
                            &ctx,
                            &action,
                            step,
                            &stop,
                            &mut keyframes,
                            trace.as_mut(),
                        )
                        .await;
                    let mut outcome = if action.is_input() {
                        match burst
                            .before_input(&self.platform, &ctx.target, active_mode)
                            .await
                        {
                            Ok(()) => {
                                let out = execute_action(
                                    &self.platform,
                                    moved_ctx.as_ref().unwrap_or(&ctx),
                                    &action,
                                    &mut credit,
                                    &stop,
                                    step,
                                    trace.as_mut(),
                                )
                                .await;
                                burst.after_input(&self.platform);
                                out
                            }
                            Err(reason) => ActionOutcome {
                                dsl: action.to_dsl(),
                                ok: false,
                                exec_ms: 0,
                                wait_saved_ms: 0,
                                note: None,
                                error: Some(reason),
                                blocked: true,
                                keyframe: None,
                            },
                        }
                    } else {
                        burst.arm_cursor_watch(&self.platform, active_mode);
                        execute_action(
                            &self.platform,
                            moved_ctx.as_ref().unwrap_or(&ctx),
                            &action,
                            &mut credit,
                            &stop,
                            step,
                            trace.as_mut(),
                        )
                        .await
                    };
                    token_usage.wait_saved_ms += outcome.wait_saved_ms;
                    typed_text.after_action(&action, &outcome);
                    if action.is_input() {
                        clicks.sent(planned, &outcome, trace.as_mut());
                        total_inputs += 1;
                        if !outcome.ok {
                            failed_inputs += 1;
                        }
                        // Any background frame captured before this input is stale for the next turn.
                        hub.invalidate_pending_frame();
                        taken.sent(&action);
                        step_inputs += 1;
                        if step_inputs == 1 {
                            // What the screen did by itself before this step's first input.
                            keyframes.learned(watch.ambient().as_ref());
                        }
                    } else if matches!(
                        action,
                        Action::WaitChange { .. } | Action::WaitStable { .. }
                    ) && outcome
                        .note
                        .as_deref()
                        .is_some_and(|n| n.contains("timeout"))
                    {
                        wait_timeouts += 1;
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
                                keyframes.checkpoint(
                                    step,
                                    &label,
                                    &shot.0,
                                    watch.ambient().as_ref(),
                                );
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

            hub.in_flight_reply.store(false, Ordering::Release);

            // Realtime persistent sessions send system_prompt once on setup (step 1 only).
            let sys_for_turn = if step == 1 {
                system_prompt.as_str()
            } else {
                ""
            };
            let turn_img_bytes = if already_pushed { 0 } else { frame.jpeg.len() };
            token_usage.record_turn(
                sys_for_turn,
                &user_prompt,
                frame.width,
                frame.height,
                turn_img_bytes,
                &step_output,
            );
            // Account for background stream frames pushed concurrently during this step.
            let (bg_frames, bg_bytes) = hub.drain_pushed_stats();
            if bg_frames > 0 {
                token_usage.image_bytes_sent += bg_bytes;
                let per_frame_tokens =
                    TokenUsage::estimate_image_tokens(frame.width, frame.height);
                let extra_img_tokens = per_frame_tokens.saturating_mul(bg_frames.saturating_sub(
                    u64::from(already_pushed),
                ));
                token_usage.input_image_tokens += extra_img_tokens;
                token_usage.total_tokens += extra_img_tokens;
            }
            prev_step_inputs = step_inputs;

            if step_inputs == 0 {
                keyframes.learned(watch.ambient().as_ref());
            }

            if let Some(claim) = claimed.filter(|_| !finished_run) {
                burst.finish(&self.platform).await;
                // Pause the continuous frame pump across verification so no stray frame interleaves
                // with the reviewer's turn on the shared WebSocket.
                hub.paused.store(true, Ordering::Release);
                let _review_guard = hub.pause_gate.lock().await;

                let fresh = self
                    .platform
                    .capture(&opts.target, opts.max_image_width, opts.jpeg_quality)
                    .await
                    .map_err(|e| RealtimeError::Platform(e.to_string()))?;
                let effective_review_mode = if self.reviewer.is_some() {
                    opts.review_mode
                } else {
                    ReviewMode::Standard
                };
                let shots = keyframes.review_image_up_to(
                    &fresh,
                    watch.ambient().as_ref(),
                    effective_review_mode.max_shots(),
                );
                let mut shot_path = None;
                if let Some(rec) = trace.as_ref() {
                    for (i, page) in shots.pages(effective_review_mode).iter().enumerate() {
                        let page_no = if i == 0 {
                            String::new()
                        } else {
                            format!("_{}", i + 1)
                        };
                        let saved = rec
                            .save_screenshot(&format!("step{step:03}_verify{page_no}"), &page.0)
                            .ok();
                        shot_path = shot_path.or(saved.map(|p| p.display().to_string()));
                    }
                }
                if let Some(ref mut rec) = trace {
                    let _ = rec.record(&TraceEvent::Checkpoint {
                        step,
                        label: "verify".into(),
                        screenshot_path: shot_path,
                    });
                }
                let mut facts = vec![format!(
                    "Inputs sent: {total_inputs} ({failed_inputs} failed)"
                )];
                if let Some(r) = last_reacted {
                    facts.push(format!("Screen reacted to the latest inputs: {}", r.words()));
                }
                if wait_timeouts > 0 {
                    facts.push(format!("wait_change/wait_stable timeouts: {wait_timeouts}"));
                }
                for a in anomalies.iter().rev().take(3) {
                    facts.push(format!("Anomaly: {a}"));
                }
                let inputs = &review_log(&input_log);
                let review_task = opts.review_task.as_deref().unwrap_or(&opts.task);

                let (verified_checks, cause, transcript) = if let Some(ref reviewer) = self.reviewer
                {
                    let outcome = review_run(
                        reviewer.as_ref(),
                        &ReviewInput {
                            task: review_task,
                            checks: &checks,
                            shots: &shots,
                            inputs,
                            facts: &facts,
                            coords: opts.coord_space,
                            mode: effective_review_mode,
                        },
                        &mut token_usage,
                    )
                    .await;
                    (outcome.checks, outcome.cause, outcome.transcript)
                } else {
                    // No independent reviewer configured: fall back to the active realtime socket.
                    // The session's instructions are the agent's; this turn carries the reviewer's own.
                    let prompt = format!(
                        "{}\n\n{}",
                        build_verify_system_prompt(),
                        build_verify_user_prompt(
                            review_task,
                            &checks,
                            &shots,
                            inputs,
                            &facts,
                            opts.coord_space,
                            ReviewMode::Standard,
                        )
                    );
                    let reply = self
                        .realtime_reply(
                            io,
                            opts.provider,
                            &shots.jpeg,
                            &prompt,
                            opts.turn_timeout_ms,
                        )
                        .await;
                    let reply_text = match &reply {
                        Ok(t) => t.clone(),
                        Err(e) => format!("ERROR: {e}"),
                    };
                    token_usage.record_turn(
                        "",
                        &prompt,
                        shots.width,
                        shots.height,
                        shots.jpeg.len(),
                        reply.as_deref().unwrap_or(""),
                    );
                    let cause = reply.as_ref().ok().and_then(|text| parse_cause(text));
                    let parsed = match reply {
                        Ok(text) => parse_verdicts(&text, &checks, &shots),
                        Err(e) => checks
                            .iter()
                            .map(|c| {
                                ExpectationCheck::unsure(
                                    &c.text,
                                    format!("the reviewer request failed: {e}"),
                                )
                                .with_kind(c.kind.name())
                            })
                            .collect(),
                    };
                    let transcript = format!("=== PROMPT ===\n{prompt}\n\n=== REPLY ===\n{reply_text}\n");
                    (parsed, cause, transcript)
                };

                if let Some(rec) = trace.as_ref() {
                    let _ = rec.save_text(&format!("step{step:03}_verify"), &transcript);
                }
                if let Some(ref mut rec) = trace {
                    for c in &verified_checks {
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
                verification = verified_checks;
                let next = refused.weigh(&claim, &verification, cause.as_ref(), step == opts.max_turns);
                if let Some(ref mut rec) = trace {
                    let _ = rec.record(&TraceEvent::Action {
                        step,
                        dsl: claim.to_dsl(),
                        exec_ms: 0,
                        wait_saved_ms: 0,
                        ok: true,
                        error: None,
                        note: Some(next.told().to_string()),
                    });
                }
                match next {
                    Next::Pass(said) => {
                        passed = true;
                        summary = said;
                        break;
                    }
                    Next::GoOn(told) => {
                        keyframes.sent_back();
                        history.push(told);
                        cached_frame = Some(fresh);
                        drop(_review_guard);
                        hub.paused.store(false, Ordering::Release);
                        continue;
                    }
                    Next::Stop {
                        summary: why,
                        inconclusive: open,
                    } => {
                        summary = why;
                        inconclusive = open;
                        if !open {
                            anomalies.push(summary.clone());
                            if let Some(ref mut rec) = trace {
                                let _ = rec.record(&TraceEvent::Anomaly {
                                    step,
                                    kind: AnomalyKind::AssertionFailed,
                                    detail: summary.clone(),
                                });
                            }
                        }
                        break;
                    }
                }
            }

            if finished_run {
                burst.finish(&self.platform).await;
                break;
            }

            // In full-duplex mode, skip redundant settle sleep if the background pump already
            // observed and pushed a fresh post-action frame or triggered barge-in.
            if step_actions > 0
                && !barge_in_sent
                && !hub.has_pending_frame()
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
            // Hand focus back to the user while the realtime model observes and thinks next.
            burst.finish(&self.platform).await;
        }

        // Stop and join background frame pump cleanly before returning.
        hub.pump_stop.store(true, Ordering::Release);
        hub.paused.store(true, Ordering::Release);
        if let Some(handle) = pump_handle {
            let _ = handle.await;
        }

        if summary.is_empty() {
            summary = format!(
                "Reached max_turns ({}) without a verified done/fail",
                opts.max_turns
            );
            // A screen that no longer reacts is the app's, until shown otherwise.
            inconclusive = unchanged_streak < opts.freeze_threshold_steps;
        }
        if inconclusive
            && let Some(pid) = bound_pid
            && !self.platform.is_pid_alive(pid)
        {
            inconclusive = false;
            summary = format!("Target process pid={pid} exited unexpectedly (possible game crash)");
            anomalies.push(summary.clone());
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
        if let Some(handle) = ready {
            let _ = handle.await;
        }

        Ok(report)
    }

    /// Send one frame + prompt as a turn and collect the reply text until the turn completes.
    async fn realtime_reply<IO: SessionIo + ?Sized>(
        &self,
        io: &mut IO,
        provider: RealtimeProviderKind,
        jpeg: &[u8],
        prompt: &str,
        timeout_ms: u64,
    ) -> std::result::Result<String, String> {
        for outbound in encode_frame_and_turn(provider, jpeg, prompt, true) {
            io.send_text(outbound).await.map_err(|e| e.to_string())?;
        }
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut text = String::new();
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(format!("no reply within {timeout_ms} ms"));
            }
            let raw = match tokio::time::timeout(rem, io.recv_text()).await {
                Ok(Ok(Some(raw))) => raw,
                Ok(Ok(None)) => return Err("connection closed".into()),
                Ok(Err(e)) => return Err(e.to_string()),
                Err(_) => return Err(format!("no reply within {timeout_ms} ms")),
            };
            match decode_server_message(provider, &raw) {
                RealtimeServerEvent::TextDelta(d) => text.push_str(&d),
                RealtimeServerEvent::TurnComplete | RealtimeServerEvent::Interrupted => {
                    return Ok(text);
                }
                RealtimeServerEvent::Error(e) => return Err(e),
                RealtimeServerEvent::SessionReady | RealtimeServerEvent::Ignored => {}
            }
        }
    }
}
