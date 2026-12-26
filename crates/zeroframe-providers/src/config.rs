use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use zeroframe_core::{CoordSpace, CursorSpeed, ExecutionMode};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::catalog::{AuthMode, SPECS, WireKind, find_spec};
use crate::cli_bridge::find_cli_binary;
use crate::{ProviderError, Result};

/// Controls when ZeroFrame dispatches autonomous runs (`run`, `suite`, MCP `desktop_run_task`)
/// through the full-duplex realtime video stream instead of classic streaming SSE / CLI turns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DuplexMode {
    /// Automatically use full-duplex video streaming when `[duplex]` is configured or when the
    /// active provider has a native realtime WebSocket endpoint without a custom HTTP-only
    /// `base_url`. Falls back gracefully to classic streaming turns if unavailable.
    #[default]
    Auto,
    /// Always use full-duplex video streaming (fail loudly if duplex credentials are missing).
    On,
    /// Never use full-duplex video streaming (always use classic streaming SSE / CLI bridge).
    Off,
}

impl Serialize for DuplexMode {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Auto => serializer.serialize_str("auto"),
            Self::On => serializer.serialize_bool(true),
            Self::Off => serializer.serialize_bool(false),
        }
    }
}

impl<'de> Deserialize<'de> for DuplexMode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct DuplexModeVisitor;
        impl<'de> de::Visitor<'de> for DuplexModeVisitor {
            type Value = DuplexMode;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a boolean or one of \"auto\", \"on\", \"off\", \"true\", \"false\"")
            }
            fn visit_bool<E: de::Error>(self, v: bool) -> std::result::Result<Self::Value, E> {
                Ok(if v { DuplexMode::On } else { DuplexMode::Off })
            }
            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                match v.trim().to_ascii_lowercase().as_str() {
                    "auto" | "" => Ok(DuplexMode::Auto),
                    "on" | "true" | "yes" | "1" => Ok(DuplexMode::On),
                    "off" | "false" | "no" | "0" => Ok(DuplexMode::Off),
                    other => Err(E::unknown_variant(other, &["auto", "true", "false"])),
                }
            }
        }
        deserializer.deserialize_any(DuplexModeVisitor)
    }
}

fn default_duplex_fps() -> f32 {
    3.0
}

fn default_duplex_keepalive_ms() -> u64 {
    1000
}

fn default_true() -> bool {
    true
}

/// Configuration for ZeroFrame's full-duplex video-stream execution layer (`[duplex]`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DuplexConfig {
    /// `"auto"` (default), `true`, or `false`.
    pub enabled: DuplexMode,
    /// Realtime provider id/alias (`gemini-live` / `gemini`, `qwen-realtime` / `qwen`,
    /// `doubao-realtime` / `doubao`, `openai-realtime` / `openai`, `custom-realtime` / `custom`).
    pub provider: Option<String>,
    /// Optional realtime model override (defaults to the provider's latest realtime model).
    pub model: Option<String>,
    /// Optional explicit API key; when omitted, automatically reuses `[providers.<id>].api_key`
    /// and then the standard environment variable.
    pub api_key: Option<String>,
    /// Optional custom WebSocket URL (e.g. self-hosted gateway or local proxy).
    pub ws_url: Option<String>,
    /// Most pictures per second sent while the window changes (`0.5..=10.0`, default: `3.0`; never
    /// more than the provider takes, e.g. 1 for Gemini Live).
    #[serde(default = "default_duplex_fps")]
    pub stream_fps: f32,
    /// The window is broadcast to the model even while it stands still: longest time in ms between
    /// two pictures (default: `1000`; `0` = only send changes, which costs less).
    #[serde(default = "default_duplex_keepalive_ms")]
    pub stream_keepalive_ms: u64,
    /// Cancel stale queued follow-up actions when a major scene transition occurs mid-reply.
    #[serde(default = "default_true")]
    pub barge_in: bool,
}

impl Default for DuplexConfig {
    fn default() -> Self {
        Self {
            enabled: DuplexMode::Auto,
            provider: None,
            model: None,
            api_key: None,
            ws_url: None,
            stream_fps: default_duplex_fps(),
            stream_keepalive_ms: default_duplex_keepalive_ms(),
            barge_in: true,
        }
    }
}

impl DuplexConfig {
    /// True when the user explicitly configured a duplex provider, model, key, ws_url, or `enabled = true`.
    pub fn is_explicitly_configured(&self) -> bool {
        self.enabled == DuplexMode::On
            || self.provider.as_deref().is_some_and(|s| !s.trim().is_empty())
            || self.ws_url.as_deref().is_some_and(|s| !s.trim().is_empty())
            || self.model.as_deref().is_some_and(|s| !s.trim().is_empty())
            || self.api_key.as_deref().is_some_and(|s| !s.trim().is_empty())
    }
}

/// Simple user configuration stored in `~/.config/zeroframe/config.toml` or `./zeroframe.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ZeroFrameConfig {
    /// Active model spec in `provider:model` form, or `"auto"` for zero-config auto-detection.
    /// Examples: `"auto"`, `"claude-cli:sonnet"`, `"codex-cli:default"`, `"qwen:qwen3.8-flash"`,
    /// `"doubao:doubao-seed-2-2-turbo-261215"`, `"gemini:gemini-3.8-flash"`, `"openai:gpt-6.1-terra"`.
    pub model: String,
    /// Model that reviews AI runs, same form as `model`. Not set: the model that ran them
    /// (or for duplex video-stream runs, the standard vision `model`).
    pub review_model: Option<String>,
    /// Default review depth: `"describe"` (default), `"close_look"`, or `"standard"`.
    pub review_mode: Option<String>,
    pub mode: ExecutionMode,
    pub cursor_speed: CursorSpeed,
    pub max_image_width: u32,
    pub jpeg_quality: u8,
    pub typing_interval_us: u64,
    pub trace_dir: Option<String>,
    /// Full-duplex realtime video-stream execution settings.
    #[serde(default)]
    pub duplex: DuplexConfig,
    /// Per-provider overrides (api_key, base_url, cli_path, model).
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderOverride>,
}

impl Default for ZeroFrameConfig {
    fn default() -> Self {
        Self {
            model: "auto".into(),
            review_model: None,
            review_mode: None,
            mode: ExecutionMode::default(),
            cursor_speed: CursorSpeed::Fast,
            max_image_width: 1280,
            jpeg_quality: 75,
            typing_interval_us: 250,
            trace_dir: None,
            duplex: DuplexConfig::default(),
            providers: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderOverride {
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub cli_path: Option<String>,
    pub coord_space: Option<CoordSpace>,
    pub disable_thinking: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct ResolvedProvider {
    pub id: String,
    pub display_name: String,
    pub wire: WireKind,
    pub auth_mode: AuthMode,
    pub base_url: String,
    pub api_key: Option<String>,
    pub cli_path: Option<PathBuf>,
    pub model: String,
    pub coord_space: CoordSpace,
    pub disable_thinking: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DetectedProvider {
    pub id: String,
    pub display_name: String,
    pub auth_mode: AuthMode,
    pub ready: bool,
    pub detail: String,
    pub suggested_spec: String,
}

impl ZeroFrameConfig {
    pub fn default_config_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("zeroframe")
            .join("config.toml")
    }

    /// Load config with precedence: explicit path -> `./zeroframe.toml` -> `~/.config/zeroframe/config.toml` -> defaults.
    pub fn load(explicit: Option<&Path>) -> Self {
        let candidates: Vec<PathBuf> = match explicit {
            Some(p) => vec![p.to_path_buf()],
            None => vec![PathBuf::from("zeroframe.toml"), Self::default_config_path()],
        };
        for path in candidates {
            if let Ok(raw) = fs::read_to_string(&path)
                && let Ok(cfg) = toml::from_str::<ZeroFrameConfig>(&raw)
            {
                return cfg;
            }
        }
        Self::default()
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let body = toml::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        fs::write(path, body)
    }

    /// The model that reviews AI runs, if it is another one than the tester: `explicit`, then
    /// `ZEROFRAME_REVIEW_MODEL`, then `review_model` of the config file.
    pub fn resolve_reviewer(&self, explicit: Option<&str>) -> Result<Option<ResolvedProvider>> {
        let set = |s: &str| (!s.trim().is_empty()).then(|| s.trim().to_string());
        let spec = explicit
            .and_then(set)
            .or_else(|| std::env::var("ZEROFRAME_REVIEW_MODEL").ok().as_deref().and_then(set))
            .or_else(|| self.review_model.as_deref().and_then(set));
        spec.map(|spec| self.resolve_provider(Some(&spec))).transpose()
    }

    /// Resolve configured review mode string (`explicit` -> `ZEROFRAME_REVIEW_MODE` -> `config.review_mode`).
    pub fn resolve_review_mode_str(&self, explicit: Option<&str>) -> Option<String> {
        let set = |s: &str| (!s.trim().is_empty()).then(|| s.trim().to_string());
        explicit
            .and_then(set)
            .or_else(|| std::env::var("ZEROFRAME_REVIEW_MODE").ok().as_deref().and_then(set))
            .or_else(|| self.review_mode.as_deref().and_then(set))
    }

    /// Look up an API key for a canonical provider id (`gemini`, `qwen`, `doubao`, `openai`, ...),
    /// checking `[providers.<id>].api_key` first and then its standard environment variable.
    pub fn provider_api_key(&self, provider_id: &str) -> Option<String> {
        if let Some(key) = self
            .providers
            .get(provider_id)
            .and_then(|o| o.api_key.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(key.to_string());
        }
        let spec = find_spec(provider_id)?;
        if spec.env_key.is_empty() {
            return None;
        }
        std::env::var(spec.env_key)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    /// True when the user configured a custom HTTP `base_url` for this provider (e.g. Sub2API or
    /// another reverse proxy), so auto-duplex should not blindly connect to the vendor's default
    /// WebSocket URL unless `[duplex].ws_url` is explicitly provided.
    pub fn provider_has_custom_base_url(&self, provider_id: &str) -> bool {
        self.providers
            .get(provider_id)
            .and_then(|o| o.base_url.as_deref())
            .is_some_and(|s| !s.trim().is_empty())
    }

    /// Resolve a `provider:model` spec (or `"auto"`) into concrete connection details.
    pub fn resolve_provider(&self, spec_override: Option<&str>) -> Result<ResolvedProvider> {
        let raw_spec = spec_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                std::env::var("ZEROFRAME_MODEL")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .map(|_| "")
            })
            .unwrap_or(self.model.trim());

        let env_model = std::env::var("ZEROFRAME_MODEL").ok();
        let chosen = if spec_override.is_some() {
            raw_spec
        } else if let Some(ref m) = env_model
            && !m.trim().is_empty()
        {
            m.trim()
        } else {
            self.model.trim()
        };

        if chosen.is_empty() || chosen.eq_ignore_ascii_case("auto") {
            return self.auto_resolve();
        }

        let (prov_name, model_part) = match chosen.split_once(':') {
            Some((p, m)) => (p.trim(), m.trim()),
            None => (chosen, ""),
        };

        let spec = find_spec(prov_name).ok_or_else(|| {
            ProviderError::NotConfigured(format!(
                "unknown provider `{prov_name}`. Run `zeroframe providers` to list all supported providers."
            ))
        })?;

        self.resolve_spec(spec.id, model_part)
    }

    fn auto_resolve(&self) -> Result<ResolvedProvider> {
        // 1. Check any provider with configured key in config.toml or env vars
        for spec in SPECS {
            if spec.auth_mode == AuthMode::ApiKey {
                let ov = self.providers.get(spec.id);
                let has_key = ov
                    .and_then(|o| o.api_key.as_deref())
                    .is_some_and(|k| !k.trim().is_empty())
                    || (!spec.env_key.is_empty()
                        && std::env::var(spec.env_key)
                            .ok()
                            .is_some_and(|k| !k.trim().is_empty()));
                if has_key {
                    return self.resolve_spec(spec.id, "");
                }
            }
        }
        // 2. Zero-key signed-in subscription CLIs (claude, codex, gemini)
        for id in ["claude-cli", "codex-cli", "gemini-cli"] {
            if let Ok(resolved) = self.resolve_spec(id, "") {
                return Ok(resolved);
            }
        }
        // 3. Local Ollama fallback
        self.resolve_spec("ollama", "")
    }

    fn resolve_spec(&self, id: &str, model_override: &str) -> Result<ResolvedProvider> {
        let spec = find_spec(id).ok_or_else(|| ProviderError::NotConfigured(id.into()))?;
        let ov = self.providers.get(spec.id);

        let model = if !model_override.is_empty() {
            model_override.to_string()
        } else if let Some(m) = ov.and_then(|o| o.model.as_deref()).filter(|s| !s.is_empty()) {
            m.to_string()
        } else {
            spec.default_model.to_string()
        };

        let base_url = ov
            .and_then(|o| o.base_url.as_deref())
            .filter(|s| !s.is_empty())
            .unwrap_or(spec.base_url)
            .trim_end_matches('/')
            .to_string();

        let coord_space = ov.and_then(|o| o.coord_space).unwrap_or(spec.coord_space);
        let disable_thinking = ov
            .and_then(|o| o.disable_thinking)
            .unwrap_or(spec.disable_thinking);

        match spec.auth_mode {
            AuthMode::SubscriptionCli => {
                let custom = ov.and_then(|o| o.cli_path.as_deref()).unwrap_or("");
                let bin_name = match spec.wire {
                    WireKind::ClaudeCli => "claude",
                    WireKind::CodexCli => "codex",
                    WireKind::GeminiCli => "gemini",
                    _ => "",
                };
                let path = find_cli_binary(bin_name, custom).ok_or_else(|| {
                    ProviderError::MissingCredentials {
                        provider: spec.id.into(),
                        hint: format!(
                            "`{bin_name}` CLI not found. Install & sign in once to reuse your subscription without an API key."
                        ),
                    }
                })?;
                Ok(ResolvedProvider {
                    id: spec.id.into(),
                    display_name: spec.display_name.into(),
                    wire: spec.wire,
                    auth_mode: spec.auth_mode,
                    base_url,
                    api_key: None,
                    cli_path: Some(path),
                    model,
                    coord_space,
                    disable_thinking,
                })
            }
            AuthMode::Local => Ok(ResolvedProvider {
                id: spec.id.into(),
                display_name: spec.display_name.into(),
                wire: spec.wire,
                auth_mode: spec.auth_mode,
                base_url,
                api_key: ov.and_then(|o| o.api_key.clone()),
                cli_path: None,
                model,
                coord_space,
                disable_thinking,
            }),
            AuthMode::ApiKey => {
                let api_key = ov
                    .and_then(|o| o.api_key.clone())
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        if spec.env_key.is_empty() {
                            None
                        } else {
                            std::env::var(spec.env_key)
                                .ok()
                                .filter(|s| !s.trim().is_empty())
                        }
                    });
                if api_key.is_none() && spec.id != "custom" {
                    return Err(ProviderError::MissingCredentials {
                        provider: spec.id.into(),
                        hint: format!(
                            "set env `{}` or `[providers.{}] api_key = \"...\"` in {}",
                            spec.env_key,
                            spec.id,
                            Self::default_config_path().display()
                        ),
                    });
                }
                let has_custom_base = ov
                    .and_then(|o| o.base_url.as_deref())
                    .is_some_and(|s| !s.trim().is_empty());
                let has_custom_model = !model_override.is_empty()
                    || ov
                        .and_then(|o| o.model.as_deref())
                        .is_some_and(|s| !s.trim().is_empty());

                // Alibaba Bailian Token Plan (`sk-sp-...`) uses its own dedicated compatible-mode endpoint.
                let (base_url, model) = if spec.id == "qwen"
                    && api_key
                        .as_deref()
                        .is_some_and(|k| k.trim().starts_with("sk-sp-"))
                {
                    let resolved_base = if has_custom_base {
                        base_url
                    } else {
                        "https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1".into()
                    };
                    let resolved_model = if has_custom_model {
                        model
                    } else {
                        "qwen3.8-flash".into()
                    };
                    (resolved_base, resolved_model)
                } else {
                    (base_url, model)
                };

                Ok(ResolvedProvider {
                    id: spec.id.into(),
                    display_name: spec.display_name.into(),
                    wire: spec.wire,
                    auth_mode: spec.auth_mode,
                    base_url,
                    api_key,
                    cli_path: None,
                    model,
                    coord_space,
                    disable_thinking,
                })
            }
        }
    }
}

/// Inspect the current machine and report every ready provider (subscription CLIs, env keys, config keys, local).
pub fn detect_available_providers(cfg: &ZeroFrameConfig) -> Vec<DetectedProvider> {
    SPECS
        .iter()
        .map(|spec| {
            let ov = cfg.providers.get(spec.id);
            let suggested_spec = if spec.default_model.is_empty() {
                spec.id.to_string()
            } else {
                format!("{}:{}", spec.id, spec.default_model)
            };
            match spec.auth_mode {
                AuthMode::SubscriptionCli => {
                    let bin = match spec.wire {
                        WireKind::ClaudeCli => "claude",
                        WireKind::CodexCli => "codex",
                        WireKind::GeminiCli => "gemini",
                        _ => "",
                    };
                    let custom = ov.and_then(|o| o.cli_path.as_deref()).unwrap_or("");
                    match find_cli_binary(bin, custom) {
                        Some(path) => DetectedProvider {
                            id: spec.id.into(),
                            display_name: spec.display_name.into(),
                            auth_mode: spec.auth_mode,
                            ready: true,
                            detail: format!("Found `{}` (no API key needed)", path.display()),
                            suggested_spec,
                        },
                        None => DetectedProvider {
                            id: spec.id.into(),
                            display_name: spec.display_name.into(),
                            auth_mode: spec.auth_mode,
                            ready: false,
                            detail: format!("`{bin}` CLI not installed"),
                            suggested_spec,
                        },
                    }
                }
                AuthMode::Local => {
                    let url = ov
                        .and_then(|o| o.base_url.as_deref())
                        .unwrap_or(spec.base_url);
                    DetectedProvider {
                        id: spec.id.into(),
                        display_name: spec.display_name.into(),
                        auth_mode: spec.auth_mode,
                        ready: false,
                        detail: format!("Local endpoint {url} (zero key when server is running)"),
                        suggested_spec,
                    }
                }
                AuthMode::ApiKey => {
                    let from_cfg = ov
                        .and_then(|o| o.api_key.as_deref())
                        .is_some_and(|k| !k.trim().is_empty());
                    let from_env = !spec.env_key.is_empty()
                        && std::env::var(spec.env_key)
                            .ok()
                            .is_some_and(|k| !k.trim().is_empty());
                    let ready = from_cfg || from_env;
                    let detail = if from_cfg {
                        "Configured in config.toml".into()
                    } else if from_env {
                        format!("Detected via env `{}`", spec.env_key)
                    } else if spec.env_key.is_empty() {
                        "Configure base_url in config.toml".into()
                    } else {
                        format!("Set `{}` or config.toml", spec.env_key)
                    };
                    DetectedProvider {
                        id: spec.id.into(),
                        display_name: spec.display_name.into(),
                        auth_mode: spec.auth_mode,
                        ready,
                        detail,
                        suggested_spec,
                    }
                }
            }
        })
        .collect()
}

/// Generate a friendly starter `config.toml` with concise examples.
pub fn starter_config_toml(recommended_model: &str) -> String {
    format!(
        r#"# ZeroFrame configuration (~/.config/zeroframe/config.toml)
# Zero-key mode: when plugged into Claude Code / Codex / Windsurf / Cursor as an MCP server,
# you do NOT need to configure any model or API key here!

# Active model for standalone `zeroframe run` / `zeroframe suite` / MCP `desktop_run_task`:
#   "auto"                        -> auto-detect env keys, signed-in subscription CLI, or local Ollama
#   "claude-cli:sonnet"           -> reuse Claude Pro/Max subscription via `claude` CLI (no API key)
#   "codex-cli:default"           -> reuse ChatGPT Plus/Pro subscription via `codex` CLI (no API key)
#   "gemini-cli:default"          -> reuse Google Gemini CLI subscription (no API key)
#   "ollama:qwen3-vl:8b"          -> local Ollama vision model (no API key)
#   "qwen:qwen3.8-flash"          -> Alibaba Bailian (DASHSCOPE_API_KEY)
#   "doubao:doubao-seed-2-2-turbo-261215" -> Volcengine Ark (ARK_API_KEY)
#   "zhipu:glm-5v-turbo"          -> Zhipu BigModel (ZHIPU_API_KEY)
#   "openai:gpt-6.1-terra"        -> OpenAI (OPENAI_API_KEY)
#   "anthropic:claude-sonnet-5-6" -> Anthropic (ANTHROPIC_API_KEY)
#   "gemini:gemini-3.8-flash"     -> Google Gemini (GEMINI_API_KEY)
#   "openrouter:google/gemini-3.8-flash" -> OpenRouter (OPENROUTER_API_KEY)
model = "{recommended_model}"

# Independent reviewer that checks keyframes and decides pass/fail/not_confirmed.
# When omitted, duplex video-stream runs automatically use `model` above for static review.
# review_model = "codex-cli:default"
review_mode = "describe"  # describe (default) | close_look | standard

# Execution defaults tuned for ultra-low latency & black-box game testing:
# auto       = (default) always start in background (never touches mouse/keyboard/focus); degrade to brief foreground bursts only if the window ignores background input
# background = strict background only; never touches your mouse, keyboard focus or active app
# foreground = foreground HID bursts from step 1 (still restores focus between turns and yields on mouse movement)
mode = "auto"             # auto | background | foreground | dry_run | guide
cursor_speed = "fast"     # fast | balanced | deliberate
max_image_width = 1280
jpeg_quality = 75
typing_interval_us = 250  # 0.25 ms per char

# Full-duplex continuous video-stream execution (auto-used by `run`, `suite`, and MCP `desktop_run_task`):
# Automatically reuses `[providers.<id>].api_key` or the provider's env var (`GEMINI_API_KEY`, etc.),
# and gracefully falls back to `model` above if unavailable.
[duplex]
enabled = "auto"          # "auto" (default) | true | false
# provider = "gemini-live"  # gemini-live | qwen-realtime | doubao-realtime | openai-realtime | custom-realtime
# model = "models/gemini-robotics-er-2-streaming-preview"
# ws_url = "wss://..."      # optional custom WebSocket gateway URL
stream_fps = 3.0          # most pictures per second while the window changes (Gemini and Qwen take 1)
stream_keepalive_ms = 1000  # a picture at least this often while it stands still; 0 = only changes (cheaper)
barge_in = true           # cancel stale queued follow-up actions on mid-reply scene jumps

# Optional: uncomment only the providers you want to configure in this file
# (or simply export GEMINI_API_KEY / ARK_API_KEY / DASHSCOPE_API_KEY / OPENAI_API_KEY / etc.)

# [providers.gemini]
# api_key = "..."
# model = "gemini-3.8-flash"

# [providers.qwen]
# api_key = "sk-..."
# model = "qwen3.8-flash"

# [providers.doubao]
# api_key = "..."
# model = "doubao-seed-2-2-turbo-261215"

# [providers.custom]
# base_url = "http://127.0.0.1:8000/v1"
# api_key = "optional"
# model = "my-vlm"
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reviewer_is_the_tester_unless_named() {
        let mut cfg = ZeroFrameConfig { model: "ollama:tester".into(), ..Default::default() };
        // A variable set on this computer would decide instead of the config file.
        if std::env::var_os("ZEROFRAME_REVIEW_MODEL").is_none() {
            assert!(cfg.resolve_reviewer(None).unwrap().is_none());
            assert!(cfg.resolve_reviewer(Some(" ")).unwrap().is_none());
            cfg.review_model = Some("ollama:judge".into());
            assert_eq!(cfg.resolve_reviewer(None).unwrap().unwrap().model, "judge");
        }
        assert_eq!(cfg.resolve_reviewer(Some("ollama:other")).unwrap().unwrap().model, "other");
        assert!(cfg.resolve_reviewer(Some("nobody:x")).is_err());
        let old: ZeroFrameConfig = toml::from_str("model = \"auto\"").unwrap();
        assert_eq!(old.review_model, None);
        assert_eq!(old.review_mode, None);
        assert_eq!(old.duplex.enabled, DuplexMode::Auto);
        assert!((old.duplex.stream_fps - 3.0).abs() < f32::EPSILON);
        assert_eq!(old.duplex.stream_keepalive_ms, 1000);
        assert!(old.duplex.barge_in);
    }

    #[test]
    fn duplex_mode_parses_bool_and_string_forms() {
        let c_auto: ZeroFrameConfig = toml::from_str("[duplex]\nenabled = \"auto\"\n").unwrap();
        assert_eq!(c_auto.duplex.enabled, DuplexMode::Auto);
        assert!(!c_auto.duplex.is_explicitly_configured());

        let c_true: ZeroFrameConfig = toml::from_str("[duplex]\nenabled = true\nprovider = \"gemini\"\nstream_fps = 5.0\nbarge_in = false\n").unwrap();
        assert_eq!(c_true.duplex.enabled, DuplexMode::On);
        assert!(c_true.duplex.is_explicitly_configured());
        assert_eq!(c_true.duplex.provider.as_deref(), Some("gemini"));
        assert!((c_true.duplex.stream_fps - 5.0).abs() < f32::EPSILON);
        assert!(!c_true.duplex.barge_in);

        let c_false: ZeroFrameConfig = toml::from_str("[duplex]\nenabled = false\n").unwrap();
        assert_eq!(c_false.duplex.enabled, DuplexMode::Off);

        let c_str_on: ZeroFrameConfig = toml::from_str("[duplex]\nenabled = \"on\"\n").unwrap();
        assert_eq!(c_str_on.duplex.enabled, DuplexMode::On);

        let c_str_off: ZeroFrameConfig = toml::from_str("[duplex]\nenabled = \"off\"\n").unwrap();
        assert_eq!(c_str_off.duplex.enabled, DuplexMode::Off);
    }

    #[test]
    fn starter_config_parses_cleanly() {
        let raw = starter_config_toml("auto");
        let parsed: ZeroFrameConfig = toml::from_str(&raw).expect("starter config must be valid TOML");
        assert_eq!(parsed.model, "auto");
        assert_eq!(parsed.review_mode.as_deref(), Some("describe"));
        assert_eq!(parsed.duplex.enabled, DuplexMode::Auto);
        assert!((parsed.duplex.stream_fps - 3.0).abs() < f32::EPSILON);
        assert!(parsed.duplex.barge_in);
    }

    #[test]
    fn provider_key_and_custom_base_url_helpers_work() {
        let mut cfg = ZeroFrameConfig::default();
        cfg.providers.insert(
            "openai".into(),
            ProviderOverride {
                api_key: Some("sk-cfg-123".into()),
                base_url: Some("https://sub2api.example/v1".into()),
                ..Default::default()
            },
        );
        assert_eq!(cfg.provider_api_key("openai").as_deref(), Some("sk-cfg-123"));
        assert!(cfg.provider_has_custom_base_url("openai"));
        assert!(!cfg.provider_has_custom_base_url("gemini"));
    }
}
