use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use zeroframe_core::{
    AnomalyKind, CaptureTarget, CapturedFrame, CursorSpeed, ExecutionMode, ExpectationCheck,
    TestReport, TestTraceRecorder, TokenUsage, TraceEvent, WaitBudget, changed_share,
};
use zeroframe_dsl::{Action, StreamingActionParser};
use zeroframe_platform::DesktopPlatform;
use zeroframe_providers::{VisionProvider, VisionRequest, stream_with_retry};
use futures_util::StreamExt;
use uuid::Uuid;

use crate::executor::{
    ActionOutcome, BACKGROUND_NO_EFFECT_HINT, ExecutionContext, ForegroundBurst,
    background_input_ignored, bind_target, execute_action, wait_for_screen_stable,
};
use crate::prompt::{build_system_prompt, build_user_prompt};
use crate::claim::{Claim, Next, Refused};
use crate::click_guard::{ClickCheck, ClickGuard};
use crate::review::{CheckItem, KeyframeLog, ReviewMode, checklist, input_log_line, review_log};
use crate::taken::TakenInput;
use crate::typed::TypedText;
use crate::reviewer::{ReviewInput, ReviewOutput, review};
use crate::screen::{Reacted, ScreenWatch};

/// How often the screen is sampled while the model thinks, to learn its own animation and detect
/// major scene transitions for live session steering / barge-in.
const THINK_SAMPLE_MS: u64 = 150;
const MAX_THINK_SAMPLES: u32 = 12;
/// Fraction of non-ambient cells that must change to trigger live `turn/steer` or mid-reply barge-in.
const SCENE_JUMP_SHARE: f32 = 0.30;

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub task: String,
    /// What the screen must show for the run to pass, checked one by one on the run's screenshots
    /// once the agent says `done`. Empty: the task itself is the single expectation.
    pub expectations: Vec<String>,
    /// What must hold for the run to count at all (e.g. the account it is logged in with),
    /// checked like the expectations.
    pub preconditions: Vec<String>,
    /// Steps the reviewer checks were done as written and in this order. Empty: steps are not
    /// checked one by one.
    pub checked_steps: Vec<String>,
    /// What the reviewer is told the run was about. `None`: the task.
    pub review_task: Option<String>,
    /// How the reviewer looks at the run.
    pub review_mode: ReviewMode,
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
    /// Hold back a click whose target changed since the screenshot it was planned on (see
    /// [`crate::click_guard`]). Off: the comparison is only recorded.
    pub click_guard: bool,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            task: String::new(),
            expectations: Vec::new(),
            preconditions: Vec::new(),
            checked_steps: Vec::new(),
            review_task: None,
            review_mode: ReviewMode::Standard,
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
            click_guard: true,
            trace_dir: None,
        }
    }
}

/// Counters the reviewer is shown as engine-measured facts.
#[derive(Default)]
struct RunFacts {
    inputs: u32,
    failed_inputs: u32,
    wait_timeouts: u32,
    last_reacted: Option<Reacted>,
}

impl RunFacts {
    fn record(&mut self, action: &Action, outcome: &ActionOutcome) {
        if action.is_input() {
            self.inputs += 1;
            if !outcome.ok {
                self.failed_inputs += 1;
            }
        }
        if outcome.note.as_deref().is_some_and(|n| n.starts_with("TIMED OUT")) {
            self.wait_timeouts += 1;
        }
    }
}

pub struct AgentRunner {
    platform: Arc<dyn DesktopPlatform>,
    provider: Arc<dyn VisionProvider>,
    reviewer: Arc<dyn VisionProvider>,
}

impl AgentRunner {
    pub fn new(platform: Arc<dyn DesktopPlatform>, provider: Arc<dyn VisionProvider>) -> Self {
        Self { platform, reviewer: provider.clone(), provider }
    }

    /// Have another model than the tester decide whether a run passed.
    pub fn with_reviewer(mut self, reviewer: Arc<dyn VisionProvider>) -> Self {
        self.reviewer = reviewer;
        self
    }

    /// Execute an autonomous black-box test / desktop task with streaming action execution,
    /// RTT-compensated WaitBudget, adaptive screen settling, and game crash/freeze anomaly detection.
    /// A run passes only when a separate review of a fresh screenshot confirms every expectation,
    /// and a failure the agent reports is reviewed the same way before it counts.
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
                coords: Some(self.provider.coord_space()),
            });
        }

        // The reviewer is needed at the end; starting it can take seconds.
        let reviewer = self.reviewer.clone();
        let ready = tokio::spawn(async move { reviewer.prepare().await });

        let checks = checklist(&opts.task, &opts.preconditions, &opts.checked_steps, &opts.expectations);
        let mut input_log: Vec<String> = Vec::new();

        let coord_space = self.provider.coord_space();
        let system = build_system_prompt(coord_space, opts.game_testing);
        let watch = ScreenWatch::default();
        let mut history: Vec<String> = Vec::new();
        let mut checkpoints: Vec<String> = Vec::new();
        let mut anomalies: Vec<String> = Vec::new();
        let mut unverified_claims: Vec<String> = Vec::new();
        let mut verification: Vec<ExpectationCheck> = Vec::new();
        let mut facts = RunFacts::default();
        let mut refused = Refused::default();
        let mut total_actions = 0u32;
        let mut token_usage = TokenUsage::default();
        let mut bound_pid: Option<u32> = None;
        let mut unchanged_streak = 0u32;
        let mut passed = false;
        // Nothing showed the app at fault.
        let mut inconclusive = false;
        let mut taken = TakenInput::default();
        let mut summary = String::new();
        let mut cached_frame: Option<CapturedFrame> = None;
        let mut last_step = 0u32;
        let mut prev_step_inputs = 0u32;
        let mut keyframes = KeyframeLog::default();
        let mut typed_text = TypedText::default();
        let mut screen_reactions = 0u32;
        let mut clicks = ClickGuard::new(opts.click_guard);
        let mut active_mode = opts.mode.initial_effective();

        for step in 1..=opts.max_steps {
            last_step = step;
            if stop.load(Ordering::Relaxed) {
                summary = "Stopped by user/agent".into();
                inconclusive = true;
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
            let mut frame = match cached_frame.take() {
                Some(f) => f,
                None => match self
                    .platform
                    .capture(&opts.target, opts.max_image_width, opts.jpeg_quality)
                    .await
                {
                    Ok(f) => {
                        watch.saw(&f.luma);
                        f
                    }
                    Err(e) => {
                        self.provider.end_session(&run_id).await;
                        return Err(e.into());
                    }
                },
            };
            let capture_ms = cap_start.elapsed().as_millis() as u64;

            if bound_pid.is_none()
                && let Some(ref win) = frame.window
            {
                bound_pid = Some(win.pid);
            }

            // Did the previous step's input do anything visible, beyond the screen's own animation?
            let shown = if prev_step_inputs > 0 { watch.shown(&frame.luma) } else { None };
            let reacted = shown.filter(|&s| s != Reacted::CannotTell).map(|s| s == Reacted::Yes);
            if shown.is_some() {
                facts.last_reacted = shown;
            }
            clicks.observed();
            // From here until the next input, frames teach what the screen does by itself.
            watch.begin(&frame.luma);
            keyframes.observed(step, &frame, watch.ambient().as_ref());
            if reacted == Some(true) {
                screen_reactions += 1;
            }

            if let Some(shown) = shown.filter(|&s| s != Reacted::CannotTell) {
                taken.looked(shown != Reacted::No);
            }

            match reacted {
                Some(false) => {
                    unchanged_streak += 1;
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
                    } else if opts.freeze_threshold_steps > 0
                        && unchanged_streak >= opts.freeze_threshold_steps
                        && active_mode == ExecutionMode::Background
                        && taken.never_taken()
                    {
                        summary = background_input_ignored(unchanged_streak);
                        inconclusive = true;
                        anomalies.push(summary.clone());
                        if let Some(ref mut rec) = trace {
                            let _ = rec.record(&TraceEvent::Anomaly {
                                step,
                                kind: AnomalyKind::InputBlocked,
                                detail: summary.clone(),
                            });
                        }
                        break;
                    } else if opts.freeze_threshold_steps > 0
                        && unchanged_streak >= opts.freeze_threshold_steps
                    {
                        let mut msg = format!(
                            "Input had no visible effect across {unchanged_streak} consecutive steps (screen's own animation ignored; possible game freeze or blocked input)"
                        );
                        if active_mode == ExecutionMode::Background {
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
                }
                Some(true) => unchanged_streak = 0,
                None => {}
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

            let mut ctx = ExecutionContext {
                mode: active_mode,
                coord_space,
                cursor_speed: opts.cursor_speed,
                typing_interval_us: opts.typing_interval_us,
                target: opts.target.clone(),
                max_image_width: opts.max_image_width,
                jpeg_quality: opts.jpeg_quality,
                mapping: frame.mapping,
                watch: watch.clone(),
            };

            let user_prompt = build_user_prompt(&opts.task, step, &frame, coord_space, shown, &history);
            let req = VisionRequest {
                system: system.clone(),
                user: user_prompt.clone(),
                images: vec![frame.jpeg.clone()],
                max_tokens: 400,
                temperature: 0.1,
                thorough: false,
                session_id: Some(run_id.clone()),
            };

            let req_started = Instant::now();
            let mut stream = match stream_with_retry(self.provider.as_ref(), req).await {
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
                    inconclusive = true;
                    break;
                }
            };

            // Stream tokens -> parse action lines -> execute immediately!
            let mut parser = StreamingActionParser::new();
            let mut credit = WaitBudget::zero();
            let mut got_first_token = false;
            let mut step_actions = 0u32;
            let mut step_inputs = 0u32;
            let mut step_output = String::new();
            let mut finished_run = false;
            let mut end_reply = false;
            let mut claimed: Option<Claim> = None;
            let mut sampler = tokio::time::interval(Duration::from_millis(THINK_SAMPLE_MS));
            sampler.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            sampler.tick().await;
            let mut samples = 0u32;
            let mut stream_done = false;
            let live_session = self.provider.supports_live_session();
            let mut steered_this_turn = false;
            let mut barged_in = false;
            let mut burst = ForegroundBurst::from_env();

            while !end_reply {
                let actions;
                if stream_done {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    actions = parser.finish();
                    end_reply = true;
                } else {
                    let want_sample = (samples < MAX_THINK_SAMPLES && watch.is_learning())
                        || (live_session && (step_inputs > 0 || !steered_this_turn));
                    let chunk = tokio::select! {
                        biased;
                        chunk = stream.next() => chunk,
                        _ = sampler.tick(), if want_sample => {
                            // While the model thinks or streams, learn ambient animation and
                            // react to major scene jumps via `turn/steer` or mid-reply barge-in.
                            if let Ok(f) = self
                                .platform
                                .capture(&opts.target, opts.max_image_width, opts.jpeg_quality)
                                .await
                            {
                                if step_inputs == 0 {
                                    if live_session && !steered_this_turn {
                                        let share = changed_share(&frame.luma, &f.luma, watch.ambient().as_ref());
                                        if share >= SCENE_JUMP_SHARE
                                            && self
                                                .provider
                                                .steer_session(
                                                    &run_id,
                                                    std::slice::from_ref(&f.jpeg),
                                                    "The screen changed significantly while you were thinking. Ignore stale elements from the earlier screenshot and act on this updated screenshot instead.",
                                                )
                                                .await
                                                .unwrap_or(false)
                                        {
                                            steered_this_turn = true;
                                            watch.discard_learning(false);
                                            watch.begin(&f.luma);
                                            ctx.mapping = f.mapping;
                                            frame = f;
                                            keyframes.observed(step, &frame, watch.ambient().as_ref());
                                            history.push(
                                                "[steer] screen changed while thinking; pushed updated screenshot into active turn"
                                                    .into(),
                                            );
                                            continue;
                                        }
                                    }
                                    if samples < MAX_THINK_SAMPLES && watch.is_learning() {
                                        samples += 1;
                                        watch.saw(&f.luma);
                                    }
                                } else if live_session {
                                    let share = changed_share(&frame.luma, &f.luma, watch.ambient().as_ref());
                                    if share >= SCENE_JUMP_SHARE {
                                        barged_in = true;
                                        cached_frame = Some(f);
                                        history.push(
                                            "[barge-in] scene changed mid-reply; interrupted stale follow-up actions"
                                                .into(),
                                        );
                                        break;
                                    }
                                }
                            }
                            continue;
                        }
                    };
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    match chunk {
                        None => {
                            stream_done = true;
                            continue;
                        }
                        Some(Err(e)) => {
                            anomalies.push(format!("stream error: {e}"));
                            break;
                        }
                        Some(Ok(delta)) => {
                            step_output.push_str(&delta);
                            if !got_first_token {
                                got_first_token = true;
                                credit = WaitBudget::from_since(req_started);
                            }
                            actions = parser.feed(&delta);
                        }
                    }
                }

                for action in actions {
                    if let Action::Done { .. } | Action::Fail { .. } = &action {
                        if step_inputs > 0 {
                            // Its effect has not been seen yet; it cannot prove anything.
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
                        end_reply = true;
                        break;
                    }
                    // Clicks are checked against the screen right now before they are sent.
                    let mut planned = None;
                    let mut moved_ctx = None;
                    if action.is_input() {
                        match clicks.check(&self.platform, &ctx, &frame, &action, step).await {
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
                                end_reply = true;
                                break;
                            }
                        }
                    }
                    step_actions += 1;
                    total_actions += 1;
                    typed_text
                        .before_action(&self.platform, &ctx, &action, step, &stop, &mut keyframes, trace.as_mut())
                        .await;
                    let mut outcome = if action.is_input() {
                        match burst.before_input(&self.platform, &ctx.target, active_mode).await {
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
                    if action.is_input() {
                        clicks.sent(planned, &outcome, trace.as_mut());
                        taken.sent(&action);
                    }
                    token_usage.wait_saved_ms += outcome.wait_saved_ms;
                    typed_text.after_action(&action, &outcome);
                    if action.is_input() {
                        step_inputs += 1;
                        if step_inputs == 1 {
                            // What the screen did by itself before this step's first input.
                            keyframes.learned(watch.ambient().as_ref());
                        }
                    }
                    facts.record(&action, &outcome);
                    history.push(outcome.history_line());
                    input_log.extend(input_log_line(step, &action, &outcome));
                    if outcome.blocked {
                        let detail = outcome.error.as_deref().unwrap_or("input refused");
                        let msg = if detail.starts_with(crate::INPUT_BLOCKED) {
                            format!("Stopped for safety: {detail}")
                        } else {
                            format!("Stopped: {detail}")
                        };
                        anomalies.push(msg.clone());
                        if let Some(ref mut rec) = trace {
                            let _ = rec.record(&TraceEvent::Anomaly {
                                step,
                                kind: AnomalyKind::InputBlocked,
                                detail: msg.clone(),
                            });
                        }
                        inconclusive = true;
                        summary = msg;
                        finished_run = true;
                        end_reply = true;
                        break;
                    }
                    match action {
                        // Only a checkpoint with its screenshot counts as reached.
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
            }
            drop(stream);

            token_usage.record_turn(
                &system,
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
                burst.finish(&self.platform).await;
                let (fresh, review) = self
                    .verify(&opts, &checks, &facts, &keyframes, &watch, &anomalies, &input_log, step, &mut trace, &mut token_usage)
                    .await;
                verification = review.checks;
                let next = refused.weigh(&claim, &verification, review.cause.as_ref(), step == opts.max_steps);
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
                        cached_frame = fresh;
                        continue;
                    }
                    Next::Stop { summary: why, inconclusive: open } => {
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

            // Adaptive screen settling: wait only until motion stops, reusing the settled frame!
            if step_actions > 0
                && !barged_in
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
            // Hand focus back to the user while the model thinks on the next turn.
            burst.finish(&self.platform).await;
        }

        self.provider.end_session(&run_id).await;

        if summary.is_empty() {
            summary = format!(
                "Reached max_steps ({}) without a verified done/fail",
                opts.max_steps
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
        let trace_dir = trace.as_ref().map(|t| t.dir().display().to_string());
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
            trace_dir,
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
        // A run may end sooner than that: leave nothing half started behind.
        let _ = ready.await;

        Ok(report)
    }

    /// Ask the model, as a strict reviewer with no stake in the claim, whether the run's
    /// screenshots show each check. Anything not clearly shown is not a pass. The reviewer is not
    /// told what the tester claimed or how it named its checkpoints.
    #[allow(clippy::too_many_arguments)]
    async fn verify(
        &self,
        opts: &RunOptions,
        checks: &[CheckItem],
        facts: &RunFacts,
        keyframes: &KeyframeLog,
        watch: &ScreenWatch,
        anomalies: &[String],
        input_log: &[String],
        step: u32,
        trace: &mut Option<TestTraceRecorder>,
        token_usage: &mut TokenUsage,
    ) -> (Option<CapturedFrame>, ReviewOutput) {
        let unsure = |why: String| ReviewOutput {
            checks: checks
                .iter()
                .map(|c| ExpectationCheck::unsure(&c.text, why.clone()).with_kind(c.kind.name()))
                .collect(),
            cause: None,
            transcript: String::new(),
            error: None,
        };
        let frame = match self
            .platform
            .capture(&opts.target, opts.max_image_width, opts.jpeg_quality)
            .await
        {
            Ok(f) => f,
            Err(e) => return (None, unsure(format!("could not capture the screen to check: {e}"))),
        };
        // The run's screens in time order, the current one last.
        let shots = keyframes.review_image_up_to(&frame, watch.ambient().as_ref(), opts.review_mode.max_shots());
        let mut shot_path = None;
        if let Some(rec) = trace.as_ref() {
            // Every page the reviewer is shown.
            for (i, page) in shots.pages(opts.review_mode).iter().enumerate() {
                let page_no = if i == 0 { String::new() } else { format!("_{}", i + 1) };
                let saved = rec.save_screenshot(&format!("step{step:03}_verify{page_no}"), &page.0).ok();
                shot_path = shot_path.or(saved.map(|p| p.display().to_string()));
            }
        }
        if let Some(rec) = trace.as_mut() {
            let _ = rec.record(&TraceEvent::Checkpoint {
                step,
                label: "verify".into(),
                screenshot_path: shot_path,
            });
        }

        let mut measured = vec![format!(
            "Inputs sent: {} ({} failed)",
            facts.inputs, facts.failed_inputs
        )];
        if let Some(r) = facts.last_reacted {
            measured.push(format!("Screen reacted to the latest inputs: {}", r.words()));
        }
        if facts.wait_timeouts > 0 {
            measured.push(format!("wait_change/wait_stable timeouts: {}", facts.wait_timeouts));
        }
        for a in anomalies.iter().rev().take(3) {
            measured.push(format!("Anomaly: {a}"));
        }
        let inputs = &review_log(input_log);

        let task = opts.review_task.as_deref().unwrap_or(&opts.task);
        let outcome = review(
            self.reviewer.as_ref(),
            &ReviewInput {
                task,
                checks,
                shots: &shots,
                inputs,
                facts: &measured,
                // The inputs are the tester's, so are their positions.
                coords: self.provider.coord_space(),
                mode: opts.review_mode,
            },
            token_usage,
        )
        .await;
        if let Some(rec) = trace.as_ref() {
            let _ = rec.save_text(&format!("step{step:03}_verify"), &outcome.transcript);
        }
        if let Some(rec) = trace.as_mut() {
            for c in &outcome.checks {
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
        (Some(frame), outcome)
    }
}
