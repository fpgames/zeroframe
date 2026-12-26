//! Unified config-driven dispatch for ZeroFrame's full-duplex video-stream execution layer.
//!
//! Shared by `zeroframe run`, `zeroframe suite`, and MCP `desktop_run_task` / `desktop_suite` so
//! every entry point obeys the exact same `[duplex]` + `review_model` + `review_mode` rules:
//! - Automatically runs over full-duplex WebSocket streaming when `[duplex]` is configured or when
//!   the active provider has a native public realtime endpoint (without a custom HTTP-only proxy
//!   `base_url`).
//! - Automatically reuses `[providers.<id>].api_key` and standard environment variables so API keys
//!   never have to be entered twice.
//! - Pairs fast video-stream execution with an independent vision reviewer (`review_model`, or the
//!   configured standard `model` by default) running `ReviewMode::Describe` / `CloseLook`.
//! - Gracefully falls back to classic streaming `AgentRunner` in `auto` mode if WebSocket setup is
//!   unavailable before any inputs are sent.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use anyhow::{Result, bail};
use async_trait::async_trait;
use zeroframe_core::{CoordSpace, TestReport};
use zeroframe_engine::{AgentRunner, AiCaseExecutor, RunOptions};
use zeroframe_platform::DesktopPlatform;
use zeroframe_providers::{
    DuplexMode, ResolvedProvider, VisionProvider, ZeroFrameConfig, build_provider,
};

use crate::protocol::{RealtimeProviderKind, RealtimeProviderSpec, find_realtime_spec};
use crate::session::{RealtimeAgentRunner, RealtimeRunOptions};
use crate::RealtimeError;

/// Concrete connection plan for a full-duplex video-stream run.
#[derive(Debug, Clone)]
pub struct ResolvedDuplex {
    pub spec_id: String,
    pub provider: RealtimeProviderKind,
    pub model: String,
    pub ws_url: String,
    pub api_key: Option<String>,
    /// Pictures per second while the window changes, within what the provider takes.
    pub stream_fps: f32,
    /// Longest time (ms) between two pictures of a window that stands still (`0`: only changes).
    pub stream_keepalive_ms: u64,
    pub barge_in: bool,
    /// When true (`enabled = "auto"`), a pre-turn WebSocket connect/setup error falls back to the
    /// classic streaming `AgentRunner` instead of aborting the run.
    pub allow_fallback: bool,
}

/// Result of a unified run dispatched through either full-duplex video streaming or classic SSE/CLI.
pub struct DispatchedRun {
    pub report: TestReport,
    pub used_duplex: bool,
    pub execution_label: String,
    pub reviewer_label: Option<String>,
}

/// True for provider names that unmistakably ask for a realtime WebSocket channel even when passed
/// via `--model` (as opposed to short names like `gemini:gemini-3.8-flash` or `openai:gpt-6.1-terra`).
fn is_explicit_realtime_provider(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "openai-realtime"
            | "openai-rt"
            | "gpt-realtime"
            | "gemini-live"
            | "gemini-realtime"
            | "google-live"
            | "doubao-realtime"
            | "seed-realtime"
            | "ark-realtime"
            | "volc-realtime"
            | "qwen-realtime"
            | "qwen-omni-realtime"
            | "dashscope-realtime"
            | "bailian-realtime"
            | "custom-realtime"
            | "custom-ws"
            | "ws"
    )
}

fn realtime_spec_for_standard_provider(id: &str) -> Option<&'static RealtimeProviderSpec> {
    match id {
        "gemini" => find_realtime_spec("gemini-live"),
        "qwen" => find_realtime_spec("qwen-realtime"),
        "doubao" => find_realtime_spec("doubao-realtime"),
        "openai" => find_realtime_spec("openai-realtime"),
        _ => None,
    }
}

/// Resolve the API key for a realtime spec: explicit `[duplex].api_key` -> `[providers.<id>].api_key`
/// -> standard provider env var -> realtime spec env var.
pub fn resolve_duplex_api_key(
    cfg: &ZeroFrameConfig,
    spec: &'static RealtimeProviderSpec,
) -> Option<String> {
    cfg.duplex
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| cfg.provider_api_key(spec.kind.config_provider_id()))
        .or_else(|| {
            if spec.env_key.is_empty() {
                None
            } else {
                std::env::var(spec.env_key)
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            }
        })
}

fn is_qwen_token_plan_key(spec: &RealtimeProviderSpec, api_key: Option<&str>) -> bool {
    spec.kind == RealtimeProviderKind::QwenOmniRealtime
        && api_key.is_some_and(|k| k.trim().starts_with("sk-sp-"))
}

fn build_resolved_duplex(
    cfg: &ZeroFrameConfig,
    spec: &'static RealtimeProviderSpec,
    model_override: Option<&str>,
    api_key: Option<String>,
    allow_fallback: bool,
) -> ResolvedDuplex {
    let model = model_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            cfg.duplex
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(spec.default_model)
        .to_string();
    let ws_url = cfg
        .duplex
        .ws_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(spec.default_ws_url)
        .to_string();
    ResolvedDuplex {
        spec_id: spec.id.to_string(),
        provider: spec.kind,
        model,
        ws_url,
        api_key,
        stream_fps: spec.kind.stream_fps(cfg.duplex.stream_fps),
        stream_keepalive_ms: cfg.duplex.stream_keepalive_ms,
        barge_in: cfg.duplex.barge_in,
        allow_fallback,
    }
}

/// Decide whether this run should use full-duplex video streaming and resolve its endpoint & key.
///
/// Precedence:
/// 1. `duplex_override` (`--duplex` -> `On`, `--no-duplex` -> `Off`) beats `cfg.duplex.enabled`.
/// 2. Explicit non-realtime `--model` overrides (e.g. `--model claude-cli:sonnet`) are respected
///    unless `duplex_override == Some(true)`.
/// 3. Explicit `[duplex].provider` or `[duplex].ws_url` takes priority.
/// 4. Otherwise, when the active provider has a native public realtime endpoint (and no custom
///    HTTP-only `base_url` such as a reverse proxy), auto-upgrade to full-duplex with graceful
///    connect-time fallback.
pub fn resolve_duplex(
    cfg: &ZeroFrameConfig,
    model_override: Option<&str>,
    duplex_override: Option<bool>,
) -> Result<Option<ResolvedDuplex>> {
    let effective_mode = match duplex_override {
        Some(true) => DuplexMode::On,
        Some(false) => DuplexMode::Off,
        None => cfg.duplex.enabled,
    };
    if effective_mode == DuplexMode::Off {
        return Ok(None);
    }
    let allow_fallback = effective_mode == DuplexMode::Auto;

    // Explicit `--model` override handling.
    let explicit_model = model_override.map(str::trim).filter(|s| !s.is_empty());
    if let Some(m) = explicit_model
        && !m.eq_ignore_ascii_case("auto")
    {
        let (prov_part, model_part) = match m.split_once(':') {
            Some((p, mp)) => (p.trim(), mp.trim()),
            None => (m, ""),
        };
        if is_explicit_realtime_provider(prov_part) {
            let spec = find_realtime_spec(prov_part).expect("matched explicit realtime provider");
            let api_key = resolve_duplex_api_key(cfg, spec);
            if api_key.is_none() && spec.kind != RealtimeProviderKind::CustomRealtime {
                bail!(
                    "missing API key for `{}` (set `{}` or `[providers.{}]` / `[duplex]` api_key in config.toml)",
                    spec.id,
                    spec.env_key,
                    spec.kind.config_provider_id()
                );
            }
            return Ok(Some(build_resolved_duplex(
                cfg,
                spec,
                (!model_part.is_empty()).then_some(model_part),
                api_key,
                false,
            )));
        }
        // User explicitly picked a non-realtime provider (e.g. `claude-cli:sonnet` or
        // `gemini:gemini-3.8-flash`) without forcing `--duplex`: honor it directly.
        if duplex_override != Some(true) {
            return Ok(None);
        }
    }

    // Path A: `[duplex]` explicitly names a provider or custom ws_url.
    let explicit_provider = cfg
        .duplex
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let has_ws_url = cfg
        .duplex
        .ws_url
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    if explicit_provider.is_some() || has_ws_url {
        let name = explicit_provider.unwrap_or("custom-realtime");
        let spec = find_realtime_spec(name).ok_or_else(|| {
            anyhow::anyhow!(
                "unknown `[duplex].provider` `{name}` (expected gemini-live | qwen-realtime | doubao-realtime | openai-realtime | custom-realtime)"
            )
        })?;
        let api_key = resolve_duplex_api_key(cfg, spec);
        if api_key.is_none() && spec.kind != RealtimeProviderKind::CustomRealtime {
            if effective_mode == DuplexMode::On {
                bail!(
                    "duplex mode is enabled for `{}` but no API key was found (set `{}` or `[providers.{}]` / `[duplex]` api_key)",
                    spec.id,
                    spec.env_key,
                    spec.kind.config_provider_id()
                );
            }
            return Ok(None);
        }
        return Ok(Some(build_resolved_duplex(
            cfg,
            spec,
            None,
            api_key,
            allow_fallback,
        )));
    }

    // Path B: auto-upgrade from the active standard provider when it has a native realtime channel
    // and is not routed through a custom HTTP-only base_url.
    if let Ok(resolved) = cfg.resolve_provider(explicit_model)
        && let Some(spec) = realtime_spec_for_standard_provider(&resolved.id)
        && !cfg.provider_has_custom_base_url(&resolved.id)
    {
        let api_key = resolve_duplex_api_key(cfg, spec).or(resolved.api_key);
        if api_key.is_some() && !is_qwen_token_plan_key(spec, api_key.as_deref()) {
            return Ok(Some(build_resolved_duplex(
                cfg,
                spec,
                None,
                api_key,
                allow_fallback,
            )));
        }
    }

    // Path C: forced duplex (`enabled = true` or `--duplex`) scans known native realtime providers.
    if effective_mode == DuplexMode::On {
        for std_id in ["gemini", "qwen", "doubao", "openai"] {
            if cfg.provider_has_custom_base_url(std_id) {
                continue;
            }
            if let Some(spec) = realtime_spec_for_standard_provider(std_id) {
                let api_key = resolve_duplex_api_key(cfg, spec);
                if api_key.is_some() && !is_qwen_token_plan_key(spec, api_key.as_deref()) {
                    return Ok(Some(build_resolved_duplex(cfg, spec, None, api_key, false)));
                }
            }
        }
        bail!(
            "duplex video-stream mode was requested, but no realtime provider credentials were found. \
             Set GEMINI_API_KEY / DASHSCOPE_API_KEY / ARK_API_KEY / OPENAI_API_KEY or configure `[duplex]` in config.toml."
        );
    }

    Ok(None)
}

/// Resolve the independent vision reviewer for a duplex run:
/// 1. Explicit `review_model_override` -> `ZEROFRAME_REVIEW_MODEL` -> `cfg.review_model`
/// 2. Otherwise the user's configured standard vision `model` (so fast realtime video execution is
///    automatically verified by a clean, isolated static vision model instead of self-judging).
pub fn resolve_duplex_reviewer(
    cfg: &ZeroFrameConfig,
    model_override: Option<&str>,
    review_model_override: Option<&str>,
) -> Result<Option<ResolvedProvider>> {
    if let Some(explicit_reviewer) = cfg.resolve_reviewer(review_model_override)? {
        return Ok(Some(explicit_reviewer));
    }
    let fallback_spec = model_override
        .map(str::trim)
        .filter(|s| !s.is_empty() && !is_explicit_realtime_provider(s.split(':').next().unwrap_or("")));
    Ok(cfg.resolve_provider(fallback_spec).ok())
}

/// Build `RealtimeRunOptions` from a `RunOptions` + `ResolvedDuplex`.
pub fn to_realtime_options(run_opts: &RunOptions, duplex: &ResolvedDuplex) -> RealtimeRunOptions {
    RealtimeRunOptions {
        provider: duplex.provider,
        ws_url: Some(duplex.ws_url.clone()),
        model: Some(duplex.model.clone()),
        api_key: duplex.api_key.clone(),
        task: run_opts.task.clone(),
        expectations: run_opts.expectations.clone(),
        preconditions: run_opts.preconditions.clone(),
        checked_steps: run_opts.checked_steps.clone(),
        review_task: run_opts.review_task.clone(),
        review_mode: run_opts.review_mode,
        target: run_opts.target.clone(),
        mode: run_opts.mode,
        coord_space: CoordSpace::Norm1000,
        cursor_speed: run_opts.cursor_speed,
        typing_interval_us: run_opts.typing_interval_us,
        max_image_width: run_opts.max_image_width,
        jpeg_quality: run_opts.jpeg_quality,
        max_turns: run_opts.max_steps,
        settle_timeout_ms: run_opts.settle_timeout_ms,
        freeze_threshold_steps: run_opts.freeze_threshold_steps,
        game_testing: run_opts.game_testing,
        trace_dir: run_opts.trace_dir.clone(),
        click_guard: run_opts.click_guard,
        full_duplex: true,
        stream_fps: duplex.stream_fps,
        stream_keepalive_ms: duplex.stream_keepalive_ms,
        barge_in_on_scene_change: duplex.barge_in,
        ..Default::default()
    }
}

/// Execute an autonomous run using `[duplex]` full-duplex video streaming when enabled/ready,
/// automatically pairing an independent reviewer and falling back cleanly to `AgentRunner` in
/// `auto` mode if WebSocket connect/setup is unavailable.
#[allow(clippy::too_many_arguments)]
pub async fn run_with_config(
    platform: Arc<dyn DesktopPlatform>,
    cfg: &ZeroFrameConfig,
    run_opts: RunOptions,
    model_override: Option<&str>,
    review_model_override: Option<&str>,
    duplex_override: Option<bool>,
    stop: Arc<AtomicBool>,
) -> Result<DispatchedRun> {
    if let Some(duplex) = resolve_duplex(cfg, model_override, duplex_override)? {
        let reviewer_resolved =
            resolve_duplex_reviewer(cfg, model_override, review_model_override)?;
        let reviewer_label = reviewer_resolved
            .as_ref()
            .map(|r| format!("{}:{}", r.id, r.model));
        let mut rt_runner = RealtimeAgentRunner::new(Arc::clone(&platform));
        if let Some(rev) = reviewer_resolved {
            rt_runner = rt_runner.with_reviewer(build_provider(rev)?);
        }
        let rt_opts = to_realtime_options(&run_opts, &duplex);
        match rt_runner.run_ws(rt_opts, Arc::clone(&stop)).await {
            Ok(report) => {
                return Ok(DispatchedRun {
                    report,
                    used_duplex: true,
                    execution_label: format!("{}:{}", duplex.spec_id, duplex.model),
                    reviewer_label,
                });
            }
            Err(err) if duplex.allow_fallback && err.is_connect_or_credentials() => {
                tracing::warn!(
                    provider = %duplex.spec_id,
                    error = %err,
                    "Duplex WebSocket unavailable before step 1; falling back to streaming AgentRunner"
                );
            }
            Err(err) => return Err(err.into()),
        }
    }

    let resolved = cfg.resolve_provider(model_override)?;
    let execution_label = format!("{}:{}", resolved.id, resolved.model);
    let provider = build_provider(resolved)?;
    let reviewer_resolved = cfg.resolve_reviewer(review_model_override)?;
    let reviewer_label = reviewer_resolved
        .as_ref()
        .map(|r| format!("{}:{}", r.id, r.model));
    let mut runner = AgentRunner::new(platform, provider);
    if let Some(rev) = reviewer_resolved {
        runner = runner.with_reviewer(build_provider(rev)?);
    }
    let report = runner.run(run_opts, stop).await?;
    Ok(DispatchedRun {
        report,
        used_duplex: false,
        execution_label,
        reviewer_label,
    })
}

/// `AiCaseExecutor` backed by ZeroFrame's full-duplex video-stream runner with automatic fallback
/// to `SuiteRunner`'s built-in `AgentRunner` (preserving suite-level provider caching).
pub struct DuplexAiExecutor {
    duplex_override: Option<bool>,
    reviewers: Mutex<HashMap<String, Arc<dyn VisionProvider>>>,
}

impl DuplexAiExecutor {
    pub fn new(duplex_override: Option<bool>) -> Self {
        Self {
            duplex_override,
            reviewers: Mutex::default(),
        }
    }

    fn cached_reviewer(&self, resolved: ResolvedProvider) -> Result<Arc<dyn VisionProvider>> {
        let key = format!("{}:{}", resolved.id, resolved.model);
        let mut guard = self.reviewers.lock().unwrap();
        if let Some(p) = guard.get(&key) {
            return Ok(Arc::clone(p));
        }
        let p = build_provider(resolved)?;
        guard.insert(key, Arc::clone(&p));
        Ok(p)
    }
}

#[async_trait]
impl AiCaseExecutor for DuplexAiExecutor {
    async fn run_ai_case(
        &self,
        platform: Arc<dyn DesktopPlatform>,
        run_opts: RunOptions,
        model_spec: Option<&str>,
        review_model_spec: Option<&str>,
        config: &ZeroFrameConfig,
        stop: Arc<AtomicBool>,
    ) -> Result<Option<TestReport>> {
        let Some(duplex) = resolve_duplex(config, model_spec, self.duplex_override)? else {
            return Ok(None);
        };
        let mut rt_runner = RealtimeAgentRunner::new(platform);
        if let Some(rev) = resolve_duplex_reviewer(config, model_spec, review_model_spec)? {
            rt_runner = rt_runner.with_reviewer(self.cached_reviewer(rev)?);
        }
        let rt_opts = to_realtime_options(&run_opts, &duplex);
        match rt_runner.run_ws(rt_opts, stop).await {
            Ok(report) => Ok(Some(report)),
            Err(err) if duplex.allow_fallback && err.is_connect_or_credentials() => {
                tracing::warn!(
                    provider = %duplex.spec_id,
                    error = %err,
                    "Duplex WebSocket unavailable for suite case; falling back to AgentRunner"
                );
                Ok(None)
            }
            Err(err) => Err(err.into()),
        }
    }
}

impl RealtimeError {
    /// True when the error occurred before any action was sent (missing key, invalid URL,
    /// WebSocket handshake failure, or rejected initial setup), making it safe for `auto` mode to
    /// fall back to `AgentRunner` without duplicating any input.
    pub fn is_connect_or_credentials(&self) -> bool {
        matches!(self, Self::MissingCredentials { .. } | Self::Connect(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroframe_providers::{DuplexConfig, ProviderOverride};

    #[test]
    fn off_mode_always_skips_duplex() {
        let mut cfg = ZeroFrameConfig::default();
        cfg.duplex.enabled = DuplexMode::Off;
        cfg.providers.insert(
            "gemini".into(),
            ProviderOverride {
                api_key: Some("test-key".into()),
                ..Default::default()
            },
        );
        assert!(resolve_duplex(&cfg, None, None).unwrap().is_none());
        // `--no-duplex` overrides even `enabled = true`.
        cfg.duplex.enabled = DuplexMode::On;
        assert!(resolve_duplex(&cfg, None, Some(false)).unwrap().is_none());
    }

    #[test]
    fn explicit_duplex_reuses_provider_api_key() {
        let mut cfg = ZeroFrameConfig {
            model: "ollama:qwen3-vl:8b".into(),
            duplex: DuplexConfig {
                enabled: DuplexMode::Auto,
                provider: Some("gemini".into()),
                stream_fps: 4.5,
                barge_in: true,
                ..Default::default()
            },
            ..Default::default()
        };
        cfg.providers.insert(
            "gemini".into(),
            ProviderOverride {
                api_key: Some("gem-shared-key".into()),
                ..Default::default()
            },
        );
        let plan = resolve_duplex(&cfg, None, None).unwrap().expect("duplex plan");
        assert_eq!(plan.spec_id, "gemini-live");
        assert_eq!(plan.provider, RealtimeProviderKind::GeminiLive);
        assert_eq!(plan.api_key.as_deref(), Some("gem-shared-key"));
        // Gemini Live takes one picture per second, whatever is asked for.
        assert!((plan.stream_fps - 1.0).abs() < f32::EPSILON);
        assert_eq!(plan.stream_keepalive_ms, 1000);
        assert!(plan.allow_fallback);

        // Reviewer automatically falls back to the standard model (`ollama:qwen3-vl:8b`).
        if std::env::var_os("ZEROFRAME_REVIEW_MODEL").is_none() {
            let rev = resolve_duplex_reviewer(&cfg, None, None).unwrap().expect("reviewer");
            assert_eq!(rev.id, "ollama");
            assert_eq!(rev.model, "qwen3-vl:8b");
        }
    }

    #[test]
    fn custom_http_base_url_skips_auto_duplex_unless_ws_url_is_set() {
        let mut cfg = ZeroFrameConfig {
            model: "openai:gpt-6.1-terra".into(),
            ..Default::default()
        };
        cfg.providers.insert(
            "openai".into(),
            ProviderOverride {
                api_key: Some("sk-sub2api".into()),
                base_url: Some("https://sub2api.example/v1".into()),
                ..Default::default()
            },
        );
        // Without `[duplex].ws_url`, do NOT hit official OpenAI WebSocket.
        assert!(resolve_duplex(&cfg, None, None).unwrap().is_none());

        // Once the user configures a custom `[duplex].ws_url`, honor it!
        cfg.duplex.provider = Some("openai-realtime".into());
        cfg.duplex.ws_url = Some("wss://sub2api.example/v1/realtime".into());
        let plan = resolve_duplex(&cfg, None, None).unwrap().expect("custom ws duplex");
        assert_eq!(plan.ws_url, "wss://sub2api.example/v1/realtime");
        assert_eq!(plan.api_key.as_deref(), Some("sk-sub2api"));
    }

    #[test]
    fn explicit_non_realtime_model_override_is_not_hijacked_in_auto_mode() {
        let mut cfg = ZeroFrameConfig::default();
        cfg.duplex.provider = Some("gemini".into());
        cfg.providers.insert(
            "gemini".into(),
            ProviderOverride {
                api_key: Some("gem-key".into()),
                ..Default::default()
            },
        );
        // `--model ollama:qwen3-vl:8b` without `--duplex` respects the user's explicit choice.
        assert!(resolve_duplex(&cfg, Some("ollama:qwen3-vl:8b"), None).unwrap().is_none());
        // With `--duplex`, duplex wins.
        let plan = resolve_duplex(&cfg, Some("ollama:qwen3-vl:8b"), Some(true))
            .unwrap()
            .expect("forced duplex");
        assert_eq!(plan.spec_id, "gemini-live");
        assert!(!plan.allow_fallback);
    }

    #[test]
    fn auto_upgrades_native_gemini_key_and_picks_static_reviewer() {
        let mut cfg = ZeroFrameConfig {
            model: "gemini:gemini-3.8-flash".into(),
            ..Default::default()
        };
        cfg.providers.insert(
            "gemini".into(),
            ProviderOverride {
                api_key: Some("gem-key".into()),
                ..Default::default()
            },
        );
        let plan = resolve_duplex(&cfg, None, None).unwrap().expect("auto-upgraded");
        assert_eq!(plan.spec_id, "gemini-live");
        assert_eq!(plan.model, "models/gemini-robotics-er-2-streaming-preview");
        assert!(plan.allow_fallback);

        if std::env::var_os("ZEROFRAME_REVIEW_MODEL").is_none() {
            let rev = resolve_duplex_reviewer(&cfg, None, None).unwrap().expect("static reviewer");
            assert_eq!(rev.id, "gemini");
            assert_eq!(rev.model, "gemini-3.8-flash");
        }
    }

    #[test]
    fn custom_realtime_ws_url_works_without_api_key() {
        let cfg = ZeroFrameConfig {
            duplex: DuplexConfig {
                enabled: DuplexMode::Auto,
                ws_url: Some("ws://127.0.0.1:9999/v1/realtime".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let plan = resolve_duplex(&cfg, None, None).unwrap().expect("custom ws");
        assert_eq!(plan.provider, RealtimeProviderKind::CustomRealtime);
        assert_eq!(plan.ws_url, "ws://127.0.0.1:9999/v1/realtime");
    }
}
