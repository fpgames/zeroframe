use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use zeroframe_core::{CoordSpace, CursorSpeed, ExecutionMode};
use serde::{Deserialize, Serialize};

use crate::catalog::{AuthMode, SPECS, WireKind, find_spec};
use crate::cli_bridge::find_cli_binary;
use crate::{ProviderError, Result};

/// Simple user configuration stored in `~/.config/zeroframe/config.toml` or `./zeroframe.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ZeroFrameConfig {
    /// Active model spec in `provider:model` form, or `"auto"` for zero-config auto-detection.
    /// Examples: `"auto"`, `"claude-cli:sonnet"`, `"codex-cli:default"`, `"qwen:qwen3.8-flash"`,
    /// `"doubao:doubao-seed-2-2-turbo-261215"`, `"gemini:gemini-3.8-flash"`, `"openai:gpt-6.1-terra"`.
    pub model: String,
    /// Model that reviews AI runs, same form as `model`. Not set: the model that ran them.
    pub review_model: Option<String>,
    pub mode: ExecutionMode,
    pub cursor_speed: CursorSpeed,
    pub max_image_width: u32,
    pub jpeg_quality: u8,
    pub typing_interval_us: u64,
    pub trace_dir: Option<String>,
    /// Per-provider overrides (api_key, base_url, cli_path, model).
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderOverride>,
}

impl Default for ZeroFrameConfig {
    fn default() -> Self {
        Self {
            model: "auto".into(),
            review_model: None,
            mode: ExecutionMode::default(),
            cursor_speed: CursorSpeed::Fast,
            max_image_width: 1280,
            jpeg_quality: 75,
            typing_interval_us: 250,
            trace_dir: None,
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

# Active model for standalone `zeroframe run` / MCP `desktop_run_task`:
#   "auto"                        -> auto-detect env keys, signed-in subscription CLI, or local Ollama
#   "claude-cli:sonnet"           -> reuse Claude Pro/Max subscription via `claude` CLI (no API key)
#   "codex-cli:default"           -> reuse ChatGPT Plus/Pro subscription via `codex` CLI (no API key)
#   "gemini-cli:default"          -> reuse Google Gemini CLI subscription (no API key)
#   "ollama:qwen3-vl:8b"          -> local Ollama vision model (no API key)
#   "qwen:qwen3-vl-plus"          -> Alibaba Bailian (DASHSCOPE_API_KEY)
#   "doubao:doubao-seed-2-2-turbo"-> Volcengine Ark (ARK_API_KEY)
#   "zhipu:glm-5v-turbo"          -> Zhipu BigModel (ZHIPU_API_KEY)
#   "openai:gpt-6.1-terra"        -> OpenAI (OPENAI_API_KEY)
#   "anthropic:claude-sonnet-5-6" -> Anthropic (ANTHROPIC_API_KEY)
#   "gemini:gemini-3.8-flash"     -> Google Gemini (GEMINI_API_KEY)
#   "openrouter:google/gemini-3.8-flash" -> OpenRouter (OPENROUTER_API_KEY)
model = "{recommended_model}"

# Another model that only decides whether a run passed (default: the same model). One that reads
# screenshots well is worth it here, e.g. a signed-in Codex next to a fast tester:
# review_model = "codex-cli:default"

# Execution defaults tuned for ultra-low latency & black-box game testing:
# auto       = (default) always start in background (never touches mouse/keyboard/focus); degrade to brief foreground bursts only if the window ignores background input
# background = strict background only; never touches your mouse, keyboard focus or active app
# foreground = foreground HID bursts from step 1 (still restores focus between turns and yields on mouse movement)
mode = "auto"             # auto | background | foreground | dry_run | guide
cursor_speed = "fast"     # fast | balanced | deliberate
max_image_width = 1280
jpeg_quality = 75
typing_interval_us = 250  # 0.25 ms per char

# Optional: uncomment only the providers you want to configure in this file
# (or simply export ARK_API_KEY / DASHSCOPE_API_KEY / OPENAI_API_KEY / etc.)

# [providers.qwen]
# api_key = "sk-..."
# model = "qwen3-vl-plus"

# [providers.doubao]
# api_key = "..."
# model = "doubao-seed-2-2-turbo"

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
    }
}
