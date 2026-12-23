//! Zero-API-key subscription bridges: reuse already signed-in `claude`, `codex`, or `gemini`
//! terminal CLIs in locked-down, tool-disabled mode. Credentials stay strictly inside the user's
//! own CLI; ZeroFrame never reads or copies OAuth tokens.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use zeroframe_core::CoordSpace;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::catalog::AuthMode;
use crate::config::ResolvedProvider;
use crate::http::tokio_stream_from_rx;
use crate::{ProviderError, Result, TextStream, VisionProvider, VisionRequest};

fn safe_model_arg(model: &str) -> Option<&str> {
    let m = model.trim();
    let ok = !m.is_empty()
        && m.len() <= 120
        && !m.starts_with('-')
        && m.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._:@/-".contains(c));
    ok.then_some(m)
}

pub fn find_cli_binary(program: &str, custom: &str) -> Option<PathBuf> {
    let custom = custom.trim();
    if !custom.is_empty() {
        let p = PathBuf::from(custom);
        return p.is_file().then_some(p);
    }

    let names: Vec<String> = if cfg!(windows) {
        vec![
            format!("{program}.cmd"),
            format!("{program}.exe"),
            program.to_string(),
        ]
    } else {
        vec![program.to_string()]
    };

    let mut search_dirs: Vec<PathBuf> = Vec::new();
    if let Ok(path_env) = std::env::var("PATH") {
        search_dirs.extend(std::env::split_paths(&path_env));
    }
    if let Some(home) = dirs::home_dir() {
        search_dirs.push(home.join(".local/bin"));
        search_dirs.push(home.join(".npm-global/bin"));
        search_dirs.push(home.join(".volta/bin"));
        search_dirs.push(home.join(".cargo/bin"));
    }
    #[cfg(not(windows))]
    {
        search_dirs.push(PathBuf::from("/opt/homebrew/bin"));
        search_dirs.push(PathBuf::from("/usr/local/bin"));
    }

    for dir in search_dirs {
        for name in &names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn spawn_base(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd
}

/// Claude Pro/Max subscription bridge via `claude -p --input-format stream-json --output-format stream-json --include-partial-messages`.
/// Streams partial text deltas in real time!
pub struct ClaudeCliProvider {
    resolved: ResolvedProvider,
    program: PathBuf,
}

impl ClaudeCliProvider {
    pub fn new(resolved: ResolvedProvider) -> Result<Self> {
        let program = resolved.cli_path.clone().ok_or_else(|| {
            ProviderError::MissingCredentials {
                provider: "claude-cli".into(),
                hint: "install Claude Code (`claude`) and sign in once".into(),
            }
        })?;
        Ok(Self { resolved, program })
    }
}

#[async_trait]
impl VisionProvider for ClaudeCliProvider {
    fn id(&self) -> &str {
        &self.resolved.id
    }
    fn model(&self) -> &str {
        &self.resolved.model
    }
    fn coord_space(&self) -> CoordSpace {
        self.resolved.coord_space
    }
    fn auth_mode(&self) -> AuthMode {
        AuthMode::SubscriptionCli
    }

    async fn stream(&self, req: VisionRequest) -> Result<TextStream> {
        let mut cmd = spawn_base(&self.program);
        cmd.args([
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--include-partial-messages",
            "--verbose",
            "--no-session-persistence",
        ]);
        if cfg!(windows) {
            cmd.args(["--permission-mode", "plan"]);
        } else {
            cmd.args(["--tools", ""]);
        }
        cmd.args(["--system-prompt", &req.system]);
        if let Some(m) = safe_model_arg(&self.resolved.model) {
            cmd.args(["--model", m]);
        }

        let mut content = Vec::new();
        if let Some(ref jpeg) = req.jpeg {
            let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg);
            content.push(json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": "image/jpeg",
                    "data": b64
                }
            }));
        }
        content.push(json!({"type": "text", "text": req.user}));
        let payload = json!({
            "type": "user",
            "message": {"role": "user", "content": content}
        })
        .to_string()
            + "\n";

        let mut child = cmd.spawn().map_err(|e| ProviderError::CliFailed {
            program: "claude".into(),
            detail: e.to_string(),
        })?;

        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(payload.as_bytes()).await;
            let _ = stdin.shutdown().await;
        }

        let stdout = child.stdout.take().ok_or_else(|| ProviderError::CliFailed {
            program: "claude".into(),
            detail: "stdout unavailable".into(),
        })?;

        let (tx, rx) = mpsc::channel::<Result<String>>(64);
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout).lines();
            let mut emitted_any_partial = false;
            while let Ok(Some(line)) = reader.next_line().await {
                let Ok(v) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                match v.get("type").and_then(Value::as_str) {
                    Some("stream_event") => {
                        if v.pointer("/event/type").and_then(Value::as_str)
                            == Some("content_block_delta")
                            && let Some(text) =
                                v.pointer("/event/delta/text").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            emitted_any_partial = true;
                            if tx.send(Ok(text.to_string())).await.is_err() {
                                break;
                            }
                        }
                    }
                    Some("result") => {
                        let is_err = v.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                        let res = v.get("result").and_then(Value::as_str).unwrap_or("");
                        if is_err {
                            let _ = tx
                                .send(Err(ProviderError::CliFailed {
                                    program: "claude".into(),
                                    detail: res.to_string(),
                                }))
                                .await;
                        } else if !emitted_any_partial && !res.is_empty() {
                            let _ = tx.send(Ok(res.to_string())).await;
                        }
                    }
                    _ => {}
                }
            }
            let _ = child.wait().await;
        });

        Ok(Box::pin(tokio_stream_from_rx(rx)))
    }
}

/// ChatGPT Plus/Pro subscription bridge via `codex exec` (read-only ephemeral sandbox, image attached via `-i`).
pub struct CodexCliProvider {
    resolved: ResolvedProvider,
    program: PathBuf,
}

impl CodexCliProvider {
    pub fn new(resolved: ResolvedProvider) -> Result<Self> {
        let program = resolved.cli_path.clone().ok_or_else(|| {
            ProviderError::MissingCredentials {
                provider: "codex-cli".into(),
                hint: "install Codex CLI (`npm i -g @openai/codex`) and run `codex login`".into(),
            }
        })?;
        Ok(Self { resolved, program })
    }
}

#[async_trait]
impl VisionProvider for CodexCliProvider {
    fn id(&self) -> &str {
        &self.resolved.id
    }
    fn model(&self) -> &str {
        &self.resolved.model
    }
    fn coord_space(&self) -> CoordSpace {
        self.resolved.coord_space
    }
    fn auth_mode(&self) -> AuthMode {
        AuthMode::SubscriptionCli
    }

    async fn stream(&self, req: VisionRequest) -> Result<TextStream> {
        let dir = std::env::temp_dir().join(format!("zeroframe-codex-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| ProviderError::CliFailed {
                program: "codex".into(),
                detail: e.to_string(),
            })?;
        let answer_path = dir.join("answer.txt");
        let mut cmd = spawn_base(&self.program);
        cmd.arg("exec");
        if let Some(ref jpeg) = req.jpeg {
            let shot = dir.join("frame.jpg");
            tokio::fs::write(&shot, jpeg)
                .await
                .map_err(|e| ProviderError::CliFailed {
                    program: "codex".into(),
                    detail: e.to_string(),
                })?;
            cmd.arg("-i").arg(&shot);
        }
        cmd.args([
            "--skip-git-repo-check",
            "--ephemeral",
            "-s",
            "read-only",
            "-c",
            "model_reasoning_effort=low",
        ]);
        if let Some(m) = safe_model_arg(&self.resolved.model)
            && m != "default"
        {
            cmd.args(["-m", m]);
        }
        cmd.arg("-C").arg(&dir).arg("-o").arg(&answer_path).arg("-");

        let prompt = format!(
            "{}\n\nDo not run commands or read files. Reply ONLY with action lines.\n\n{}",
            req.system, req.user
        );

        let (tx, rx) = mpsc::channel::<Result<String>>(8);
        tokio::spawn(async move {
            let res = async {
                let mut child = cmd.spawn().map_err(|e| ProviderError::CliFailed {
                    program: "codex".into(),
                    detail: e.to_string(),
                })?;
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(prompt.as_bytes()).await;
                    let _ = stdin.shutdown().await;
                }
                let out = tokio::time::timeout(Duration::from_secs(180), child.wait_with_output())
                    .await
                    .map_err(|_| ProviderError::CliFailed {
                        program: "codex".into(),
                        detail: "timed out".into(),
                    })?
                    .map_err(|e| ProviderError::CliFailed {
                        program: "codex".into(),
                        detail: e.to_string(),
                    })?;
                let text = tokio::fs::read_to_string(&answer_path)
                    .await
                    .unwrap_or_default();
                if !text.trim().is_empty() {
                    Ok(text)
                } else {
                    Err(ProviderError::CliFailed {
                        program: "codex".into(),
                        detail: String::from_utf8_lossy(&out.stderr).trim().to_string(),
                    })
                }
            }
            .await;
            let _ = tokio::fs::remove_dir_all(&dir).await;
            let _ = tx.send(res).await;
        });

        Ok(Box::pin(tokio_stream_from_rx(rx)))
    }
}

/// Google Gemini CLI subscription bridge.
pub struct GeminiCliProvider {
    resolved: ResolvedProvider,
    program: PathBuf,
}

impl GeminiCliProvider {
    pub fn new(resolved: ResolvedProvider) -> Result<Self> {
        let program = resolved.cli_path.clone().ok_or_else(|| {
            ProviderError::MissingCredentials {
                provider: "gemini-cli".into(),
                hint: "install Gemini CLI (`npm i -g @google/gemini-cli`) and sign in once".into(),
            }
        })?;
        Ok(Self { resolved, program })
    }
}

#[async_trait]
impl VisionProvider for GeminiCliProvider {
    fn id(&self) -> &str {
        &self.resolved.id
    }
    fn model(&self) -> &str {
        &self.resolved.model
    }
    fn coord_space(&self) -> CoordSpace {
        self.resolved.coord_space
    }
    fn auth_mode(&self) -> AuthMode {
        AuthMode::SubscriptionCli
    }

    async fn stream(&self, req: VisionRequest) -> Result<TextStream> {
        let dir = std::env::temp_dir().join(format!("zeroframe-gemini-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| ProviderError::CliFailed {
                program: "gemini".into(),
                detail: e.to_string(),
            })?;
        let mut prompt = format!("{}\n\n{}", req.system, req.user);
        if let Some(ref jpeg) = req.jpeg {
            let shot = dir.join("frame.jpg");
            tokio::fs::write(&shot, jpeg)
                .await
                .map_err(|e| ProviderError::CliFailed {
                    program: "gemini".into(),
                    detail: e.to_string(),
                })?;
            prompt.push_str(&format!("\n\nAttached frame path: @{}", shot.display()));
        }

        let mut cmd = spawn_base(&self.program);
        if let Some(m) = safe_model_arg(&self.resolved.model)
            && m != "default"
        {
            cmd.args(["-m", m]);
        }
        cmd.args(["-p", &prompt]);

        let (tx, rx) = mpsc::channel::<Result<String>>(8);
        tokio::spawn(async move {
            let res = async {
                let child = cmd.spawn().map_err(|e| ProviderError::CliFailed {
                    program: "gemini".into(),
                    detail: e.to_string(),
                })?;
                let out = tokio::time::timeout(Duration::from_secs(180), child.wait_with_output())
                    .await
                    .map_err(|_| ProviderError::CliFailed {
                        program: "gemini".into(),
                        detail: "timed out".into(),
                    })?
                    .map_err(|e| ProviderError::CliFailed {
                        program: "gemini".into(),
                        detail: e.to_string(),
                    })?;
                let text = String::from_utf8_lossy(&out.stdout).to_string();
                if out.status.success() && !text.trim().is_empty() {
                    Ok(text)
                } else {
                    Err(ProviderError::CliFailed {
                        program: "gemini".into(),
                        detail: String::from_utf8_lossy(&out.stderr).trim().to_string(),
                    })
                }
            }
            .await;
            let _ = tokio::fs::remove_dir_all(&dir).await;
            let _ = tx.send(res).await;
        });

        Ok(Box::pin(tokio_stream_from_rx(rx)))
    }
}
