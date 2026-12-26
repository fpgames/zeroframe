//! Multi-case YAML black-box game QA test suite runner.
//!
//! Supports:
//! - `before_each` DSL hooks executed before every case attempt
//! - Mixed scripted (`dsl`) and autonomous vision (`ai`) test cases
//! - Declarative expectation assertions (`no_crash`, `no_freeze`, `require_change`, `checkpoints`, `max_duration_ms`, `min_actions`)
//! - Automatic retries on failure & `fail_fast` control
//! - Automatic crash (`ProcessExited`) and freeze (`GameFreeze`) failure detection
//! - Single-file HTML visual timeline report (`suite-report.html`) and CI JUnit XML (`junit.xml`)

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use zeroframe_core::{
    AnomalyKind, CaptureTarget, CoordSpace, CursorSpeed, ExecutionMode, SuiteCaseReport,
    SuiteReport, TestReport, TestTraceRecorder, TokenUsage, TraceEvent, WaitBudget,
    render_suite_html, render_suite_junit_xml,
};
use zeroframe_dsl::{Action, parse_script};
use zeroframe_platform::DesktopPlatform;
use zeroframe_providers::{ResolvedProvider, VisionProvider, ZeroFrameConfig, build_provider};

use crate::executor::{
    ActionOutcome, BACKGROUND_NO_EFFECT_HINT, ExecutionContext, ForegroundBurst,
    background_input_ignored, bind_target, capture_user_focus, ensure_target_focused,
    execute_action, execute_batch, learn_animation, restore_user_focus, watch_for_reaction,
};
use crate::review::ReviewMode;
use crate::runner::{AgentRunner, RunOptions};
use crate::screen::{Reacted, ScreenWatch};
use crate::taken::TakenInput;

fn is_live_mode(mode: ExecutionMode) -> bool {
    mode.is_live()
}

fn default_true() -> bool {
    true
}

fn default_max_width() -> u32 {
    1280
}

fn default_jpeg_quality() -> u8 {
    75
}

fn default_freeze_threshold() -> u32 {
    4
}

fn default_typing_interval_us() -> u64 {
    250
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum BeforeEachScript {
    Block(String),
    Lines(Vec<String>),
}

impl BeforeEachScript {
    pub fn to_script(&self) -> String {
        match self {
            BeforeEachScript::Block(s) => s.clone(),
            BeforeEachScript::Lines(lines) => lines.join("\n"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SuiteCaseKind {
    Dsl,
    Ai,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CaseExpectations {
    /// Fail automatically if the bound game process PID exits unexpectedly (default: true).
    #[serde(default = "default_true")]
    pub no_crash: bool,
    /// Fail automatically if consecutive unchanged frames hit `freeze_threshold_steps` (default: true).
    #[serde(default = "default_true")]
    pub no_freeze: bool,
    /// Require at least one detected visual change (`dirty_rect.is_some()`) during the case.
    #[serde(default)]
    pub require_change: bool,
    /// Every checkpoint label listed here must be reached during the case.
    #[serde(default)]
    pub checkpoints: Vec<String>,
    /// Optional performance SLA ceiling in milliseconds.
    #[serde(default)]
    pub max_duration_ms: Option<u64>,
    /// Minimum number of executed actions required.
    #[serde(default)]
    pub min_actions: Option<u32>,
}

impl Default for CaseExpectations {
    fn default() -> Self {
        Self {
            no_crash: true,
            no_freeze: true,
            require_change: false,
            checkpoints: Vec::new(),
            max_duration_ms: None,
            min_actions: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SuiteCaseSpec {
    pub name: String,
    #[serde(default)]
    pub kind: Option<SuiteCaseKind>,
    #[serde(default)]
    pub window: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub coord: Option<CoordSpace>,
    #[serde(default)]
    pub retries: Option<u32>,
    #[serde(default)]
    pub max_steps: Option<u32>,
    #[serde(default)]
    pub script: Option<String>,
    #[serde(default)]
    pub script_file: Option<PathBuf>,
    #[serde(default)]
    pub task: Option<String>,
    /// Natural-language black-box steps (alternative to raw `script` or one-line `task`).
    #[serde(default)]
    pub steps: Vec<String>,
    /// Natural-language visual expectations to verify before marking the case passed.
    #[serde(default)]
    pub expected: Vec<String>,
    /// What must hold for the case to count at all (e.g. "logged in as test02"). The reviewer
    /// checks each one like an expectation.
    #[serde(default)]
    pub preconditions: Vec<String>,
    /// Have the reviewer check that every step was done as written, in order. Default: the
    /// suite's `check_steps`.
    #[serde(default)]
    pub check_steps: Option<bool>,
    /// How the reviewer looks at the run. Default: the suite's `review`.
    #[serde(default)]
    pub review: Option<ReviewMode>,
    /// Hold back clicks whose target changed since the screenshot. Default: the suite's.
    #[serde(default)]
    pub click_guard: Option<bool>,
    #[serde(default)]
    pub expect: CaseExpectations,
}

impl SuiteCaseSpec {
    pub fn resolved_kind(&self) -> SuiteCaseKind {
        if let Some(k) = self.kind {
            return k;
        }
        if (self.task.is_some() || !self.steps.is_empty())
            && self.script.is_none()
            && self.script_file.is_none()
        {
            SuiteCaseKind::Ai
        } else {
            SuiteCaseKind::Dsl
        }
    }

    /// Build the AI black-box prompt from either `task` or natural-language `steps` + `expected`.
    pub fn compile_ai_task(&self) -> Result<String> {
        let mut full = if let Some(ref task) = self.task
            && !task.trim().is_empty()
        {
            let mut full = task.clone();
            if !self.expected.is_empty() {
                full.push_str("\n\nExpected outcomes to verify visually:\n");
                for e in &self.expected {
                    full.push_str(&format!("- {}\n", e.trim()));
                }
            }
            full
        } else if !self.steps.is_empty() || !self.expected.is_empty() {
            crate::text_cases::format_blackbox_case_prompt(&self.name, &self.steps, &self.expected)
        } else {
            bail!(
                "AI case `{}` requires `task` or natural-language `steps`",
                self.name
            )
        };
        let preconditions: Vec<&str> = self.preconditions.iter().map(|p| p.trim()).filter(|p| !p.is_empty()).collect();
        if !preconditions.is_empty() {
            full.push_str("\n\nPreconditions that must hold (a reviewer checks them):\n");
            for p in preconditions {
                full.push_str(&format!("- {p}\n"));
            }
        }
        Ok(full)
    }

    /// What the reviewer is told the case is about: its task, or its name and the steps the tester
    /// was given when those are not checked one by one.
    pub fn review_context(&self, check_steps: bool) -> String {
        if let Some(ref task) = self.task
            && !task.trim().is_empty()
        {
            return task.trim().to_string();
        }
        let mut out = format!("Black-box test case: {}", self.name);
        if !check_steps && !self.steps.is_empty() {
            out.push_str("\nSteps the tester was given:");
            for (i, step) in self.steps.iter().enumerate() {
                out.push_str(&format!("\n{}. {}", i + 1, step.trim()));
            }
        }
        out
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TestSuiteSpec {
    pub name: String,
    #[serde(default)]
    pub window: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    /// Model that decides whether AI cases passed. Default: the one that ran them.
    #[serde(default)]
    pub review_model: Option<String>,
    #[serde(default)]
    pub mode: Option<ExecutionMode>,
    #[serde(default)]
    pub coord: Option<CoordSpace>,
    #[serde(default)]
    pub cursor_speed: Option<CursorSpeed>,
    #[serde(default = "default_typing_interval_us")]
    pub typing_interval_us: u64,
    #[serde(default = "default_max_width")]
    pub max_image_width: u32,
    #[serde(default = "default_jpeg_quality")]
    pub jpeg_quality: u8,
    #[serde(default)]
    pub retries: u32,
    #[serde(default = "default_freeze_threshold")]
    pub freeze_threshold_steps: u32,
    #[serde(default)]
    pub fail_fast: bool,
    #[serde(default)]
    pub before_each: Option<BeforeEachScript>,
    /// Default for every case's `check_steps`.
    #[serde(default)]
    pub check_steps: bool,
    /// Default for every case's `review` (`standard`, `describe` or `close_look`).
    #[serde(default)]
    pub review: Option<ReviewMode>,
    /// Default for every case's `click_guard` (on).
    #[serde(default)]
    pub click_guard: Option<bool>,
    pub cases: Vec<SuiteCaseSpec>,
}

impl TestSuiteSpec {
    pub fn from_yaml_str(raw: &str) -> Result<Self> {
        let spec: Self =
            serde_yaml_ng::from_str(raw).context("failed to parse ZeroFrame YAML test suite")?;
        if spec.cases.is_empty() {
            bail!("test suite `{}` defines zero cases", spec.name);
        }
        Ok(spec)
    }

    pub fn from_file(path: impl AsRef<Path>) -> Result<Self> {
        Self::from_file_auto(path)
    }

    /// Parse a plain-text or Markdown black-box QA test document into a `TestSuiteSpec`.
    pub fn from_text_cases(raw: &str, name: &str) -> Result<Self> {
        crate::text_cases::parse_text_suite(raw, name)
    }

    /// Auto-detect and load `.yaml`/`.yml` suites OR `.md`/`.txt` plain-text black-box QA cases.
    pub fn from_file_auto(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read suite file {}", path.display()))?;
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        let fallback_name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Text QA Suite");

        if matches!(ext.as_str(), "md" | "markdown" | "txt") {
            return Self::from_text_cases(&raw, fallback_name);
        }
        if matches!(ext.as_str(), "yaml" | "yml") {
            return Self::from_yaml_str(&raw);
        }
        // Unknown extension: try YAML first, fall back to plain-text / Markdown parser.
        Self::from_yaml_str(&raw).or_else(|_| Self::from_text_cases(&raw, fallback_name))
    }
}

/// Optional custom executor for AI suite cases (for example full-duplex `RealtimeAgentRunner`
/// with automatic fallback to `AgentRunner`). Keeps `zeroframe-engine` decoupled from
/// `zeroframe-realtime` while letting `zeroframe suite` and MCP `desktop_suite` share the
/// exact same duplex auto-dispatch pipeline.
#[async_trait]
pub trait AiCaseExecutor: Send + Sync {
    async fn run_ai_case(
        &self,
        platform: Arc<dyn DesktopPlatform>,
        run_opts: RunOptions,
        model_spec: Option<&str>,
        review_model_spec: Option<&str>,
        config: &ZeroFrameConfig,
        stop: Arc<AtomicBool>,
    ) -> Result<Option<TestReport>>;
}

pub struct SuiteRunOptions {
    pub window_override: Option<String>,
    pub model_override: Option<String>,
    pub mode_override: Option<ExecutionMode>,
    pub fail_fast_override: bool,
    pub output_dir: Option<PathBuf>,
    pub html_path: Option<PathBuf>,
    pub junit_path: Option<PathBuf>,
    pub config: ZeroFrameConfig,
    /// Optional pre-built vision provider (primarily for deterministic testing of AI suite cases).
    pub provider_override: Option<Arc<dyn VisionProvider>>,
    /// Same for the reviewer.
    pub reviewer_override: Option<Arc<dyn VisionProvider>>,
    /// Model that reviews every AI case, over what the suite says.
    pub review_model_override: Option<String>,
    /// Review mode for every AI case, over what the suite says.
    pub review_override: Option<ReviewMode>,
    /// Click guard for every AI case, over what the suite says.
    pub click_guard_override: Option<bool>,
    /// Optional AI case executor (e.g. duplex video-stream dispatcher). When it returns `Ok(None)`,
    /// `SuiteRunner` runs the case with its built-in `AgentRunner`.
    pub ai_executor: Option<Arc<dyn AiCaseExecutor>>,
}

impl Default for SuiteRunOptions {
    fn default() -> Self {
        Self {
            window_override: None,
            model_override: None,
            mode_override: None,
            fail_fast_override: false,
            output_dir: None,
            html_path: None,
            junit_path: None,
            config: ZeroFrameConfig::default(),
            provider_override: None,
            reviewer_override: None,
            review_model_override: None,
            review_override: None,
            click_guard_override: None,
            ai_executor: None,
        }
    }
}

pub struct SuiteRunner {
    platform: Arc<dyn DesktopPlatform>,
    /// Models already in use, by `provider:model`: one connection, or one running CLI, serves all
    /// cases of a suite.
    providers: Mutex<HashMap<String, Arc<dyn VisionProvider>>>,
}

impl SuiteRunner {
    pub fn new(platform: Arc<dyn DesktopPlatform>) -> Self {
        Self { platform, providers: Mutex::default() }
    }

    fn provider(&self, resolved: ResolvedProvider) -> Result<Arc<dyn VisionProvider>> {
        let key = format!("{}:{}", resolved.id, resolved.model);
        let mut providers = self.providers.lock().unwrap();
        if let Some(provider) = providers.get(&key) {
            return Ok(provider.clone());
        }
        let provider = build_provider(resolved)?;
        providers.insert(key, provider.clone());
        Ok(provider)
    }

    pub async fn run(
        &self,
        spec: &TestSuiteSpec,
        suite_base_dir: &Path,
        opts: SuiteRunOptions,
        stop: Arc<AtomicBool>,
    ) -> Result<SuiteReport> {
        let suite_id = format!("suite-{}", &Uuid::new_v4().to_string()[..8]);
        let started = Instant::now();
        let timestamp = TestTraceRecorder::now_iso();

        let output_dir = opts.output_dir.as_ref().map(|d| d.join(&suite_id));
        if let Some(ref dir) = output_dir {
            fs::create_dir_all(dir)
                .with_context(|| format!("failed to create suite dir {}", dir.display()))?;
        }

        let before_actions: Vec<Action> = match &spec.before_each {
            Some(hook) => parse_script(&hook.to_script())
                .map_err(|(line, err)| anyhow::anyhow!("before_each DSL error line {line}: {err}"))?,
            None => Vec::new(),
        };

        let effective_mode = opts
            .mode_override
            .or(spec.mode)
            .unwrap_or(opts.config.mode);
        let fail_fast = opts.fail_fast_override || spec.fail_fast;

        let mut case_reports = Vec::with_capacity(spec.cases.len());
        // Every case that names the same window keeps using the exact window found first.
        let mut bound: HashMap<String, CaptureTarget> = HashMap::new();

        for (case_idx, case) in spec.cases.iter().enumerate() {
            if stop.load(Ordering::Relaxed) {
                break;
            }

            let max_retries = case.retries.unwrap_or(spec.retries);
            let kind = case.resolved_kind();
            let selector = case
                .window
                .as_ref()
                .or(opts.window_override.as_ref())
                .or(spec.window.as_ref())
                .map(|w| w.trim().to_string())
                .unwrap_or_default();

            let case_started = Instant::now();
            let mut attempts = 0u32;
            let mut final_report: Option<TestReport> = None;

            for attempt in 1..=(max_retries + 1) {
                attempts = attempt;
                if stop.load(Ordering::Relaxed) {
                    break;
                }

                // Look the window up again only if the game was closed or crashed in between.
                let target = match bound.get(&selector) {
                    Some(t @ CaptureTarget::Pinned { pid, .. }) if self.platform.is_pid_alive(*pid) => {
                        t.clone()
                    }
                    _ => {
                        let wanted = if selector.is_empty() {
                            CaptureTarget::PrimaryDisplay
                        } else {
                            CaptureTarget::from_selector(&selector)
                        };
                        let t = bind_target(&self.platform, &wanted, effective_mode).await?;
                        bound.insert(selector.clone(), t.clone());
                        t
                    }
                };

                let slug = format!(
                    "{:02}-{}-a{}",
                    case_idx + 1,
                    sanitize_slug(&case.name),
                    attempt
                );

                let attempt_report = match kind {
                    SuiteCaseKind::Dsl => {
                        self.run_dsl_case(
                            spec,
                            case,
                            suite_base_dir,
                            &before_actions,
                            &target,
                            effective_mode,
                            output_dir.as_deref(),
                            &slug,
                            &stop,
                        )
                        .await?
                    }
                    SuiteCaseKind::Ai => {
                        self.run_ai_case(
                            spec,
                            case,
                            &before_actions,
                            &target,
                            effective_mode,
                            output_dir.as_deref(),
                            &slug,
                            &opts,
                            &stop,
                        )
                        .await?
                    }
                };

                let passed = attempt_report.passed;
                // A retry that shows nothing does not take back a failure that was seen.
                let seen = final_report.as_ref().is_some_and(|r: &TestReport| !r.inconclusive);
                if !(seen && attempt_report.inconclusive) {
                    final_report = Some(attempt_report);
                }
                if passed {
                    break;
                }
            }

            let report = final_report.unwrap_or_else(|| TestReport {
                run_id: format!("aborted-{}", case_idx + 1),
                task: case.name.clone(),
                passed: false,
                inconclusive: true,
                total_steps: 0,
                total_actions: 0,
                total_ms: 0,
                checkpoints: Vec::new(),
                anomalies: vec!["Case aborted before execution".into()],
                summary: "Aborted".into(),
                trace_dir: None,
                token_usage: TokenUsage::default(),
                verification: Vec::new(),
                unverified_claims: Vec::new(),
                screen_reactions: 0,
            });
            let passed = report.passed;
            case_reports.push(SuiteCaseReport {
                name: case.name.clone(),
                kind: match kind {
                    SuiteCaseKind::Dsl => "dsl".into(),
                    SuiteCaseKind::Ai => "ai".into(),
                },
                passed,
                attempts,
                total_ms: case_started.elapsed().as_millis() as u64,
                report,
            });

            if !passed && fail_fast {
                break;
            }
        }

        let passed_cases = case_reports.iter().filter(|c| c.passed).count();
        let total_cases = case_reports.len();
        let failed_cases = total_cases.saturating_sub(passed_cases);
        let suite_passed = failed_cases == 0 && total_cases == spec.cases.len();
        let mut total_tokens = TokenUsage::default();
        for c in &case_reports {
            total_tokens.merge(&c.report.token_usage);
        }

        let mut suite_report = SuiteReport {
            suite_id,
            name: spec.name.clone(),
            timestamp,
            passed: suite_passed,
            total_cases,
            passed_cases,
            failed_cases,
            total_ms: started.elapsed().as_millis() as u64,
            cases: case_reports,
            output_dir: output_dir.as_ref().map(|d| d.display().to_string()),
            html_report: None,
            junit_xml: None,
            token_usage: total_tokens,
        };

        // Write HTML visual timeline report & JUnit XML report.
        let html_target = opts
            .html_path
            .clone()
            .or_else(|| output_dir.as_ref().map(|d| d.join("suite-report.html")));
        if let Some(html_path) = html_target {
            if let Some(parent) = html_path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let html = render_suite_html(&suite_report);
            fs::write(&html_path, html)
                .with_context(|| format!("failed to write HTML report {}", html_path.display()))?;
            suite_report.html_report = Some(html_path.display().to_string());
        }

        let junit_target = opts
            .junit_path
            .clone()
            .or_else(|| output_dir.as_ref().map(|d| d.join("junit.xml")));
        if let Some(junit_path) = junit_target {
            if let Some(parent) = junit_path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let xml = render_suite_junit_xml(&suite_report);
            fs::write(&junit_path, xml)
                .with_context(|| format!("failed to write JUnit XML {}", junit_path.display()))?;
            suite_report.junit_xml = Some(junit_path.display().to_string());
        }

        if let Some(ref dir) = output_dir {
            let json_path = dir.join("suite-report.json");
            let json = serde_json::to_string_pretty(&suite_report)?;
            let _ = fs::write(json_path, json);
        }

        Ok(suite_report)
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_dsl_case(
        &self,
        spec: &TestSuiteSpec,
        case: &SuiteCaseSpec,
        suite_base_dir: &Path,
        before_actions: &[Action],
        target: &CaptureTarget,
        mode: ExecutionMode,
        output_dir: Option<&Path>,
        slug: &str,
        stop: &AtomicBool,
    ) -> Result<TestReport> {
        let started = Instant::now();
        let script_text = if let Some(ref s) = case.script {
            s.clone()
        } else if let Some(ref rel) = case.script_file {
            let full = if rel.is_absolute() {
                rel.clone()
            } else {
                suite_base_dir.join(rel)
            };
            fs::read_to_string(&full)
                .with_context(|| format!("failed to read script_file {}", full.display()))?
        } else {
            bail!("DSL case `{}` requires `script` or `script_file`", case.name);
        };

        let case_actions = parse_script(&script_text).map_err(|(line, err)| {
            anyhow::anyhow!("DSL error in case `{}` line {line}: {err}", case.name)
        })?;

        let mut trace = output_dir
            .map(|d| TestTraceRecorder::create(d, slug))
            .transpose()?;

        if let Some(ref mut rec) = trace {
            let _ = rec.record(&TraceEvent::SessionStart {
                run_id: slug.to_string(),
                timestamp: TestTraceRecorder::now_iso(),
                target: format!("{target:?}"),
                task: case.name.clone(),
                coords: None,
            });
        }

        let mut checkpoints = Vec::new();
        let mut anomalies = Vec::new();
        let mut total_actions = 0u32;
        let mut saw_change = false;
        let mut screen_reactions = 0u32;
        let mut unchanged_streak = 0u32;
        let mut crashed = false;
        let mut frozen = false;
        // Background input the app never showed any reaction to.
        let mut ignored: Option<String> = None;
        let mut taken = TakenInput::default();
        let mut explicit_fail: Option<String> = None;
        let mut explicit_done: Option<String> = None;
        let mut stopped = false;

        // Baseline observation & target PID binding.
        let cap_t0 = Instant::now();
        let baseline = self
            .platform
            .capture(target, spec.max_image_width, spec.jpeg_quality)
            .await?;
        let bound_pid = baseline.window.as_ref().map(|w| w.pid);
        let mut last_luma = baseline.luma.clone();

        if let Some(ref mut rec) = trace {
            let shot = rec
                .save_screenshot("step_0_baseline", &baseline.jpeg)
                .ok()
                .map(|p| p.display().to_string());
            let _ = rec.record(&TraceEvent::Observe {
                step: 0,
                frame_seq: baseline.seq,
                capture_ms: cap_t0.elapsed().as_millis() as u64,
                width: baseline.width,
                height: baseline.height,
                dirty_rect: baseline.dirty_rect,
                screenshot_path: shot,
            });
        }

        let mut active_mode = mode.initial_effective();
        let mut burst = ForegroundBurst::from_env();
        let mut ctx = ExecutionContext {
            mode: active_mode,
            coord_space: case
                .coord
                .or(spec.coord)
                .unwrap_or(CoordSpace::Norm1000),
            cursor_speed: spec.cursor_speed.unwrap_or(CursorSpeed::Fast),
            typing_interval_us: spec.typing_interval_us,
            target: target.clone(),
            max_image_width: spec.max_image_width,
            jpeg_quality: spec.jpeg_quality,
            mapping: baseline.mapping,
            watch: ScreenWatch::default(),
        };
        // Learn what the untouched screen animates by itself, so neither waits nor the freeze
        // check mistake that animation for the game reacting.
        if case_actions.iter().any(Action::is_input) && is_live_mode(mode) {
            learn_animation(&self.platform, &ctx, 4).await;
        }

        let mut credit = WaitBudget::zero();
        let mut step = 0u32;
        let mut unverified_claims: Vec<String> = Vec::new();

        // Run before_each hook first (does not count toward case `min_actions`).
        for action in before_actions {
            if stop.load(Ordering::Relaxed) {
                stopped = true;
                break;
            }
            if let Some(pid) = bound_pid
                && !self.platform.is_pid_alive(pid)
            {
                crashed = true;
                let msg = format!("Target process pid={pid} exited during before_each hook");
                anomalies.push(msg.clone());
                if let Some(ref mut rec) = trace {
                    let _ = rec.record(&TraceEvent::Anomaly {
                        step,
                        kind: AnomalyKind::ProcessExited,
                        detail: msg,
                    });
                }
                break;
            }
            let outcome = if action.is_input() {
                match burst.before_input(&self.platform, &ctx.target, active_mode).await {
                    Ok(()) => {
                        let out = execute_action(
                            &self.platform,
                            &ctx,
                            action,
                            &mut credit,
                            stop,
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
                    &ctx,
                    action,
                    &mut credit,
                    stop,
                    step,
                    trace.as_mut(),
                )
                .await
            };
            if let Action::Checkpoint { label } = action
                && outcome.ok
            {
                checkpoints.push(label.clone());
            }
            if !outcome.ok {
                explicit_fail = outcome.error.or(Some("before_each action failed".into()));
                break;
            }
        }

        // Run case actions with live crash & freeze monitoring.
        if !crashed && explicit_fail.is_none() {
            for action in &case_actions {
                if stop.load(Ordering::Relaxed) {
                    stopped = true;
                    break;
                }
                step += 1;

                if let Some(pid) = bound_pid
                    && !self.platform.is_pid_alive(pid)
                {
                    crashed = true;
                    let msg = format!(
                        "Target process pid={pid} exited unexpectedly before step {step} (possible game crash)"
                    );
                    anomalies.push(msg.clone());
                    if let Some(ref mut rec) = trace {
                        let _ = rec.record(&TraceEvent::Anomaly {
                            step,
                            kind: AnomalyKind::ProcessExited,
                            detail: msg,
                        });
                    }
                    break;
                }

                total_actions += 1;
                let outcome = if action.is_input() {
                    match burst.before_input(&self.platform, &ctx.target, active_mode).await {
                        Ok(()) => {
                            let out = execute_action(
                                &self.platform,
                                &ctx,
                                action,
                                &mut credit,
                                stop,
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
                        &ctx,
                        action,
                        &mut credit,
                        stop,
                        step,
                        trace.as_mut(),
                    )
                    .await
                };

                match action {
                    Action::Checkpoint { label } if outcome.ok => checkpoints.push(label.clone()),
                    Action::Assert { expectation } => unverified_claims.push(expectation.clone()),
                    Action::Done { summary } => {
                        explicit_done = Some(summary.clone());
                        break;
                    }
                    Action::Fail { reason } => {
                        explicit_fail = Some(reason.clone());
                        anomalies.push(format!("FAIL: {reason}"));
                        break;
                    }
                    _ => {}
                }

                if !outcome.ok {
                    let err = outcome
                        .error
                        .unwrap_or_else(|| format!("action `{}` failed", outcome.dsl));
                    if outcome.blocked
                        && let Some(ref mut rec) = trace
                    {
                        let _ = rec.record(&TraceEvent::Anomaly {
                            step,
                            kind: AnomalyKind::InputBlocked,
                            detail: err.clone(),
                        });
                    }
                    explicit_fail = Some(err.clone());
                    anomalies.push(err);
                    break;
                }

                // Observe post-action visual delta for freeze & change tracking on input actions.
                if is_interactive_action(action) {
                    let obs_t0 = Instant::now();
                    if let Ok(mut frame) = self
                        .platform
                        .capture(target, spec.max_image_width, spec.jpeg_quality)
                        .await
                    {
                        // Compared with the screen right before this input, ignoring the screen's own
                        // animation and the cursor footprint (~10-28 cells over a frozen canvas).
                        ctx.watch.saw(&frame.luma);
                        let mut reacted = ctx.watch.reacted(&frame.luma);
                        // Before the action is sent again in the foreground, be sure that the window
                        // did not take it: it may only need a moment to answer.
                        let (mut silent, mut a_little) = (false, false);
                        if reacted == Some(false)
                            && mode.allows_foreground_fallback()
                            && active_mode == ExecutionMode::Background
                            && taken.silence_would_tell([action])
                            && let Some((shown, later)) =
                                watch_for_reaction(&self.platform, &ctx, stop).await
                        {
                            frame = later;
                            silent = shown == Reacted::No;
                            a_little = shown == Reacted::Barely;
                            reacted = Some(shown == Reacted::Yes);
                        }
                        let delta = last_luma.diff(&frame.luma, frame.width, frame.height, 6, 3);
                        last_luma = frame.luma.clone();
                        let meaningful_change = match reacted {
                            Some(reacted) => reacted,
                            None => delta.is_some_and(|d| d.changed_cells > 32),
                        };
                        // The next input is judged against this frame.
                        ctx.watch.observed(&frame.luma);
                        if meaningful_change {
                            saw_change = true;
                            taken.sent(action);
                            taken.looked(true);
                            screen_reactions += 1;
                            unchanged_streak = 0;
                        } else {
                            unchanged_streak += 1;
                            taken.sent(action);
                            taken.looked(a_little);

                            // Auto mode: background input had no visible effect on a deterministic
                            // DSL step — immediately degrade and retry this action in foreground burst.
                            if silent && taken.never_taken() {
                                active_mode = ExecutionMode::Foreground;
                                ctx.mode = ExecutionMode::Foreground;
                                unchanged_streak = 0;
                                let note = "Background input had no visible effect; automatically degraded to brief foreground burst mode";
                                tracing::info!("{note}");
                                if let Some(ref mut rec) = trace {
                                    let _ = rec.record(&TraceEvent::Action {
                                        step,
                                        dsl: "mode foreground_fallback".into(),
                                        exec_ms: 0,
                                        wait_saved_ms: 0,
                                        ok: true,
                                        error: None,
                                        note: Some(note.into()),
                                    });
                                }
                                let retry = match burst
                                    .before_input(&self.platform, &ctx.target, active_mode)
                                    .await
                                {
                                    Ok(()) => {
                                        let out = execute_action(
                                            &self.platform,
                                            &ctx,
                                            action,
                                            &mut credit,
                                            stop,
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
                                };
                                if !retry.ok {
                                    let err = retry
                                        .error
                                        .unwrap_or_else(|| format!("action `{}` failed", retry.dsl));
                                    if retry.blocked
                                        && let Some(ref mut rec) = trace
                                    {
                                        let _ = rec.record(&TraceEvent::Anomaly {
                                            step,
                                            kind: AnomalyKind::InputBlocked,
                                            detail: err.clone(),
                                        });
                                    }
                                    explicit_fail = Some(err.clone());
                                    anomalies.push(err);
                                    break;
                                }
                                if let Ok(retry_frame) = self
                                    .platform
                                    .capture(target, spec.max_image_width, spec.jpeg_quality)
                                    .await
                                {
                                    let retry_delta = last_luma.diff(
                                        &retry_frame.luma,
                                        retry_frame.width,
                                        retry_frame.height,
                                        6,
                                        3,
                                    );
                                    last_luma = retry_frame.luma.clone();
                                    ctx.watch.saw(&retry_frame.luma);
                                    let retry_changed = match ctx.watch.reacted(&retry_frame.luma) {
                                        Some(reacted) => reacted,
                                        None => retry_delta.is_some_and(|d| d.changed_cells > 32),
                                    };
                                    ctx.watch.observed(&retry_frame.luma);
                                    if retry_changed {
                                        saw_change = true;
                                        taken.sent(action);
                                        taken.looked(true);
                                        screen_reactions += 1;
                                        unchanged_streak = 0;
                                    } else {
                                        unchanged_streak = 1;
                                    }
                                }
                            }
                        }
                        if let Some(ref mut rec) = trace {
                            let shot = if delta.is_some() || unchanged_streak == 1 {
                                rec.save_screenshot(&format!("step_{step}"), &frame.jpeg)
                                    .ok()
                                    .map(|p| p.display().to_string())
                            } else {
                                None
                            };
                            let _ = rec.record(&TraceEvent::Observe {
                                step,
                                frame_seq: frame.seq,
                                capture_ms: obs_t0.elapsed().as_millis() as u64,
                                width: frame.width,
                                height: frame.height,
                                dirty_rect: delta,
                                screenshot_path: shot,
                            });
                        }

                        if spec.freeze_threshold_steps > 0
                            && unchanged_streak >= spec.freeze_threshold_steps
                        {
                            if active_mode == ExecutionMode::Background && taken.never_taken() {
                                let msg = background_input_ignored(unchanged_streak);
                                anomalies.push(msg.clone());
                                if let Some(ref mut rec) = trace {
                                    let _ = rec.record(&TraceEvent::Anomaly {
                                        step,
                                        kind: AnomalyKind::InputBlocked,
                                        detail: msg.clone(),
                                    });
                                }
                                ignored = Some(msg);
                                break;
                            }
                            frozen = true;
                            let mut msg = format!(
                                "Possible game freeze: {unchanged_streak} consecutive interactive steps produced zero visual change"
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
                            if case.expect.no_freeze {
                                break;
                            }
                        }
                    }
                }
            }

            // Final PID liveness check after case completion.
            if !crashed
                && let Some(pid) = bound_pid
                && !self.platform.is_pid_alive(pid)
            {
                crashed = true;
                let msg = format!(
                    "Target process pid={pid} exited after final action (possible game crash)"
                );
                anomalies.push(msg.clone());
                if let Some(ref mut rec) = trace {
                    let _ = rec.record(&TraceEvent::Anomaly {
                        step: step + 1,
                        kind: AnomalyKind::ProcessExited,
                        detail: msg,
                    });
                }
            }
        }

        burst.finish(&self.platform).await;

        let total_ms = started.elapsed().as_millis() as u64;
        // The last action may have been cut short as well.
        stopped |= stop.load(Ordering::Relaxed) && explicit_done.is_none();
        let mut passed = explicit_fail.is_none() && ignored.is_none();
        if crashed && case.expect.no_crash {
            passed = false;
        }
        if frozen && case.expect.no_freeze {
            passed = false;
        }

        evaluate_expectations(
            &case.expect,
            &mut passed,
            &mut anomalies,
            saw_change,
            total_actions,
            total_ms,
            &checkpoints,
            step,
            trace.as_mut(),
        );

        // A case that was stopped halfway shows neither that the app works nor that it does not.
        stopped &= !crashed && explicit_fail.is_none();
        if stopped {
            passed = false;
        }
        let inconclusive = stopped || (ignored.is_some() && !crashed);
        let summary = if stopped {
            format!("Stopped by user/agent after {step} of {} steps", case_actions.len())
        } else if let Some(why) = ignored.filter(|_| inconclusive) {
            why
        } else if let Some(fail) = explicit_fail {
            format!("FAIL: {fail}")
        } else if !passed {
            anomalies
                .first()
                .cloned()
                .unwrap_or_else(|| "Case expectations failed".into())
        } else if let Some(done) = explicit_done {
            done
        } else {
            format!("Passed ({total_actions} actions in {total_ms} ms)")
        };

        let report = TestReport {
            run_id: slug.to_string(),
            task: case.name.clone(),
            passed,
            inconclusive,
            total_steps: step,
            total_actions,
            total_ms,
            checkpoints,
            anomalies,
            summary: summary.clone(),
            trace_dir: trace.as_ref().map(|t| t.dir().display().to_string()),
            token_usage: TokenUsage::default(),
            verification: Vec::new(),
            unverified_claims,
            screen_reactions,
        };

        if let Some(ref mut rec) = trace {
            let _ = rec.record(&TraceEvent::SessionEnd {
                timestamp: TestTraceRecorder::now_iso(),
                passed,
                total_steps: step,
                total_ms,
                summary,
            });
            let _ = rec.save_report(&report);
            let _ = rec.save_html_report(&report);
            let _ = rec.save_junit_xml(&report);
        }

        Ok(report)
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_ai_case(
        &self,
        spec: &TestSuiteSpec,
        case: &SuiteCaseSpec,
        before_actions: &[Action],
        target: &CaptureTarget,
        mode: ExecutionMode,
        output_dir: Option<&Path>,
        slug: &str,
        opts: &SuiteRunOptions,
        stop: &Arc<AtomicBool>,
    ) -> Result<TestReport> {
        let task = case.compile_ai_task()?;
        let started = Instant::now();

        // Run before_each hook if present before autonomous agent starts.
        if !before_actions.is_empty() {
            let frame = self
                .platform
                .capture(target, spec.max_image_width, spec.jpeg_quality)
                .await?;
            let ctx = ExecutionContext {
                mode,
                coord_space: case.coord.or(spec.coord).unwrap_or(CoordSpace::Norm1000),
                cursor_speed: spec.cursor_speed.unwrap_or(CursorSpeed::Fast),
                typing_interval_us: spec.typing_interval_us,
                target: target.clone(),
                max_image_width: spec.max_image_width,
                jpeg_quality: spec.jpeg_quality,
                mapping: frame.mapping,
                watch: ScreenWatch::default(),
            };
            let prev_focus = capture_user_focus(&self.platform, frame.window.as_ref(), mode);
            ensure_target_focused(&self.platform, frame.window.as_ref(), mode).await;
            let mut credit = WaitBudget::zero();
            let batch = execute_batch(&self.platform, &ctx, before_actions, &mut credit, stop, 0, None).await;
            restore_user_focus(&self.platform, prev_focus, frame.window.as_ref().map(|w| w.pid)).await;
            if let Some(outcome) = batch.outcomes.iter().find(|o| !o.ok) {
                // The case would start from the wrong state; do not run it at all.
                let why = format!(
                    "before_each `{}` failed: {}",
                    outcome.dsl,
                    outcome.error.as_deref().unwrap_or("unknown error")
                );
                return Ok(TestReport {
                    run_id: slug.to_string(),
                    task: case.name.clone(),
                    passed: false,
                    inconclusive: false,
                    total_steps: 0,
                    total_actions: 0,
                    total_ms: started.elapsed().as_millis() as u64,
                    checkpoints: Vec::new(),
                    anomalies: vec![why.clone()],
                    summary: format!("FAIL: {why}; the case was not started"),
                    trace_dir: None,
                    token_usage: TokenUsage::default(),
                    verification: Vec::new(),
                    unverified_claims: Vec::new(),
                    screen_reactions: 0,
                });
            }
        }

        let model_spec = case
            .model
            .as_deref()
            .or(opts.model_override.as_deref())
            .or(spec.model.as_deref());
        let review_model = opts.review_model_override.as_deref().or(spec.review_model.as_deref());
        let cfg_review_mode = opts
            .config
            .resolve_review_mode_str(None)
            .and_then(|s| ReviewMode::parse(&s));
        let check_steps = case.check_steps.unwrap_or(spec.check_steps);
        let default_mode = ReviewMode::default_for(review_model.is_some() || opts.reviewer_override.is_some());
        let run_opts = RunOptions {
            task,
            expectations: case.expected.clone(),
            preconditions: case.preconditions.clone(),
            checked_steps: if check_steps { case.steps.clone() } else { Vec::new() },
            review_task: Some(case.review_context(check_steps)),
            review_mode: opts
                .review_override
                .or(case.review)
                .or(spec.review)
                .or(cfg_review_mode)
                .unwrap_or(default_mode),
            target: target.clone(),
            mode,
            cursor_speed: spec.cursor_speed.unwrap_or(CursorSpeed::Fast),
            typing_interval_us: spec.typing_interval_us,
            max_image_width: spec.max_image_width,
            jpeg_quality: spec.jpeg_quality,
            max_steps: case.max_steps.unwrap_or(20),
            freeze_threshold_steps: spec.freeze_threshold_steps,
            game_testing: true,
            trace_dir: output_dir.map(Path::to_path_buf),
            click_guard: opts
                .click_guard_override
                .or(case.click_guard)
                .or(spec.click_guard)
                .unwrap_or(true),
            ..Default::default()
        };

        let delegated = if opts.provider_override.is_none()
            && opts.reviewer_override.is_none()
            && let Some(ref executor) = opts.ai_executor
        {
            executor
                .run_ai_case(
                    Arc::clone(&self.platform),
                    run_opts.clone(),
                    model_spec,
                    review_model,
                    &opts.config,
                    Arc::clone(stop),
                )
                .await?
        } else {
            None
        };

        let mut report = if let Some(rep) = delegated {
            rep
        } else {
            let provider: Arc<dyn VisionProvider> = if let Some(ref p) = opts.provider_override {
                Arc::clone(p)
            } else {
                let resolved = opts.config.resolve_provider(model_spec)?;
                self.provider(resolved)?
            };

            let reviewer = match &opts.reviewer_override {
                Some(p) => Some(Arc::clone(p)),
                // A scripted tester reviews its own runs.
                None if opts.provider_override.is_some() => None,
                None => opts
                    .config
                    .resolve_reviewer(review_model)?
                    .map(|r| self.provider(r))
                    .transpose()?,
            };
            let reviewer = reviewer.unwrap_or_else(|| provider.clone());
            let runner = AgentRunner::new(Arc::clone(&self.platform), provider).with_reviewer(reviewer);
            runner.run(run_opts, Arc::clone(stop)).await?
        };

        // Check suite-level declarative expectations on top of AgentRunner outcome.
        // Inputs that visibly changed the screen, not merely inputs sent.
        let saw_change = report.screen_reactions > 0;
        let has_crash = report
            .anomalies
            .iter()
            .any(|a| a.contains("exited unexpectedly"));
        let has_freeze = report
            .anomalies
            .iter()
            .any(|a| a.contains("freeze") || a.contains("Freeze"));
        if (has_crash && case.expect.no_crash) || (has_freeze && case.expect.no_freeze) {
            report.passed = false;
            report.inconclusive = false;
        }
        evaluate_expectations(
            &case.expect,
            &mut report.passed,
            &mut report.anomalies,
            saw_change,
            report.total_actions,
            report.total_ms,
            &report.checkpoints,
            report.total_steps,
            None,
        );

        Ok(report)
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_expectations(
    expect: &CaseExpectations,
    passed: &mut bool,
    anomalies: &mut Vec<String>,
    saw_change: bool,
    total_actions: u32,
    total_ms: u64,
    checkpoints: &[String],
    step: u32,
    mut trace: Option<&mut TestTraceRecorder>,
) {
    if expect.require_change && !saw_change {
        *passed = false;
        let detail = "Expected the screen to change in response to input, but no input visibly changed it (the screen's own animation ignored)";
        anomalies.push(detail.to_string());
        if let Some(ref mut rec) = trace {
            let _ = rec.record(&TraceEvent::Assertion {
                step,
                expectation: "require_change".into(),
                passed: false,
                verified: true,
                detail: detail.into(),
            });
        }
    }

    for required_cp in &expect.checkpoints {
        let found = checkpoints.iter().any(|c| c == required_cp);
        if !found {
            *passed = false;
            let detail = format!("Required checkpoint `{required_cp}` was not reached");
            anomalies.push(detail.clone());
            if let Some(ref mut rec) = trace {
                let _ = rec.record(&TraceEvent::Assertion {
                    step,
                    expectation: format!("checkpoint:{required_cp}"),
                    passed: false,
                    verified: true,
                    detail,
                });
            }
        } else if let Some(ref mut rec) = trace {
            let _ = rec.record(&TraceEvent::Assertion {
                step,
                expectation: format!("checkpoint:{required_cp}"),
                passed: true,
                verified: true,
                detail: "Checkpoint reached".into(),
            });
        }
    }

    if let Some(max_ms) = expect.max_duration_ms {
        let ok = total_ms <= max_ms;
        if !ok {
            *passed = false;
            let detail = format!("Duration {total_ms} ms exceeded SLA limit {max_ms} ms");
            anomalies.push(detail.clone());
            if let Some(ref mut rec) = trace {
                let _ = rec.record(&TraceEvent::Assertion {
                    step,
                    expectation: format!("max_duration_ms<={max_ms}"),
                    passed: false,
                    verified: true,
                    detail,
                });
            }
        }
    }

    if let Some(min_act) = expect.min_actions
        && total_actions < min_act
    {
        *passed = false;
        let detail = format!("Executed {total_actions} actions, expected at least {min_act}");
        anomalies.push(detail.clone());
        if let Some(ref mut rec) = trace {
            let _ = rec.record(&TraceEvent::Assertion {
                step,
                expectation: format!("min_actions>={min_act}"),
                passed: false,
                verified: true,
                detail,
            });
        }
    }
}

fn is_interactive_action(action: &Action) -> bool {
    matches!(
        action,
        Action::Click { .. }
            | Action::MoveRel { .. }
            | Action::Drag { .. }
            | Action::Scroll { .. }
            | Action::Type { .. }
            | Action::Press { .. }
            | Action::Hold { .. }
    )
}

fn sanitize_slug(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    while s.contains("--") {
        s = s.replace("--", "-");
    }
    let trimmed = s.trim_matches('-');
    if trimmed.is_empty() {
        "case".to_string()
    } else {
        trimmed.chars().take(36).collect()
    }
}
