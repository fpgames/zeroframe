//! Streaming HTTP providers: OpenAI-compatible (covers Doubao Ark, Bailian Qwen, Zhipu GLM,
//! Kimi, DeepSeek, SiliconFlow, MiniMax, OpenAI, Gemini, OpenRouter, xAI, Groq, Cerebras, Ollama,
//! LM Studio, custom gateways) and Anthropic Messages API.

use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use zeroframe_core::CoordSpace;
use futures_util::StreamExt;
use reqwest::Client;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::catalog::AuthMode;
use crate::config::ResolvedProvider;
use crate::{ProviderError, Result, TextStream, VisionProvider, VisionRequest};

fn build_http_client() -> Client {
    Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(180))
        .build()
        .expect("reqwest rustls client")
}

pub struct OpenAiCompatProvider {
    resolved: ResolvedProvider,
    client: Client,
}

impl OpenAiCompatProvider {
    pub fn new(resolved: ResolvedProvider) -> Result<Self> {
        Ok(Self {
            resolved,
            client: build_http_client(),
        })
    }
}

#[async_trait]
impl VisionProvider for OpenAiCompatProvider {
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
        self.resolved.auth_mode
    }

    async fn stream(&self, req: VisionRequest) -> Result<TextStream> {
        let url = format!("{}/chat/completions", self.resolved.base_url);
        let mut user_content = Vec::new();
        for jpeg in &req.images {
            let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg);
            user_content.push(json!({
                "type": "image_url",
                "image_url": {
                    "url": format!("data:image/jpeg;base64,{b64}"),
                    "detail": "high"
                }
            }));
        }
        user_content.push(json!({
            "type": "text",
            "text": req.user
        }));

        let mut payload = json!({
            "model": self.resolved.model,
            "stream": true,
            "max_tokens": req.max_tokens,
            "temperature": req.temperature,
            "messages": [
                {"role": "system", "content": req.system},
                {"role": "user", "content": user_content}
            ]
        });

        // Verified low-TTFT optimizations: disable hidden chain-of-thought thinking tokens on
        // Bailian/Qwen (`enable_thinking: false`), Doubao Ark (`thinking: {"type": "disabled"}`),
        // and Gemini (`reasoning_effort: "none"` for 2.5 Flash; `"low"` / `"medium"` for 3.x+ which
        // rejects `MINIMAL`/`none` with HTTP 400).
        if self.resolved.disable_thinking
            && let Some(obj) = payload.as_object_mut()
        {
            if self.resolved.id == "gemini" {
                let (effort, room) = gemini_thinking(&self.resolved.model, req.thorough);
                obj.insert("reasoning_effort".into(), Value::String(effort.into()));
                obj.insert("max_tokens".into(), json!(req.max_tokens + room));
            } else if self.resolved.id == "doubao" {
                obj.insert("thinking".into(), json!({"type": "disabled"}));
            } else {
                obj.insert("enable_thinking".into(), Value::Bool(false));
            }
        }

        let mut builder = self.client.post(&url).json(&payload);
        if let Some(ref key) = self.resolved.api_key {
            builder = builder.bearer_auth(key);
        }
        if self.resolved.id == "openrouter" {
            builder = builder
                .header("HTTP-Referer", "https://github.com/fpgames/zeroframe")
                .header("X-Title", "ZeroFrame");
        }

        let resp = builder
            .send()
            .await
            .map_err(|e| ProviderError::Stream(e.to_string()))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::Http {
                status: status.as_u16(),
                body: body.chars().take(500).collect(),
            });
        }

        let (tx, rx) = mpsc::channel::<Result<String>>(64);
        let mut byte_stream = resp.bytes_stream();
        tokio::spawn(async move {
            let mut buf = String::new();
            while let Some(item) = byte_stream.next().await {
                match item {
                    Ok(chunk) => {
                        buf.push_str(&String::from_utf8_lossy(&chunk));
                        while let Some(pos) = buf.find('\n') {
                            let line = buf[..pos].trim().to_string();
                            buf.drain(..=pos);
                            let Some(data) = line.strip_prefix("data:") else {
                                continue;
                            };
                            let data = data.trim();
                            if data.is_empty() || data == "[DONE]" {
                                continue;
                            }
                            if let Ok(v) = serde_json::from_str::<Value>(data)
                                && let Some(delta) = v
                                    .pointer("/choices/0/delta/content")
                                    .and_then(Value::as_str)
                                && !delta.is_empty()
                                && tx.send(Ok(delta.to_string())).await.is_err()
                            {
                                return;
                            }
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(ProviderError::Stream(e.to_string()))).await;
                        return;
                    }
                }
            }
        });

        Ok(Box::pin(tokio_stream_from_rx(rx)))
    }
}

/// How much a Gemini model is asked to think, and the tokens to allow for it. Thinking counts
/// towards `max_tokens`: without room of its own it uses them up, and the reply breaks off before
/// it gets to the point.
fn gemini_thinking(model: &str, thorough: bool) -> (&'static str, u32) {
    let model = model.to_ascii_lowercase();
    if model.contains("2.5") && !model.contains("pro") {
        ("none", 0)
    } else if thorough {
        ("medium", 8192)
    } else {
        ("low", 2048)
    }
}

pub struct AnthropicProvider {
    resolved: ResolvedProvider,
    client: Client,
}

impl AnthropicProvider {
    pub fn new(resolved: ResolvedProvider) -> Result<Self> {
        Ok(Self {
            resolved,
            client: build_http_client(),
        })
    }
}

#[async_trait]
impl VisionProvider for AnthropicProvider {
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
        self.resolved.auth_mode
    }

    async fn stream(&self, req: VisionRequest) -> Result<TextStream> {
        let url = format!("{}/v1/messages", self.resolved.base_url);
        let key = self
            .resolved
            .api_key
            .as_deref()
            .ok_or_else(|| ProviderError::MissingCredentials {
                provider: "anthropic".into(),
                hint: "set ANTHROPIC_API_KEY or use `claude-cli:sonnet` to reuse Claude subscription"
                    .into(),
            })?;

        let mut content = Vec::new();
        for jpeg in &req.images {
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
            "model": self.resolved.model,
            "max_tokens": req.max_tokens,
            "temperature": req.temperature,
            "stream": true,
            "system": req.system,
            "messages": [{"role": "user", "content": content}]
        });

        let resp = self
            .client
            .post(&url)
            .header("x-api-key", key)
            .header("anthropic-version", "2023-06-01")
            .json(&payload)
            .send()
            .await
            .map_err(|e| ProviderError::Stream(e.to_string()))?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::Http {
                status: status.as_u16(),
                body: body.chars().take(500).collect(),
            });
        }

        let (tx, rx) = mpsc::channel::<Result<String>>(64);
        let mut byte_stream = resp.bytes_stream();
        tokio::spawn(async move {
            let mut buf = String::new();
            while let Some(item) = byte_stream.next().await {
                match item {
                    Ok(chunk) => {
                        buf.push_str(&String::from_utf8_lossy(&chunk));
                        while let Some(pos) = buf.find('\n') {
                            let line = buf[..pos].trim().to_string();
                            buf.drain(..=pos);
                            let Some(data) = line.strip_prefix("data:") else {
                                continue;
                            };
                            let data = data.trim();
                            if data.is_empty() {
                                continue;
                            }
                            if let Ok(v) = serde_json::from_str::<Value>(data)
                                && v.get("type").and_then(Value::as_str)
                                    == Some("content_block_delta")
                                && let Some(text) =
                                    v.pointer("/delta/text").and_then(Value::as_str)
                                && !text.is_empty()
                                && tx.send(Ok(text.to_string())).await.is_err()
                            {
                                return;
                            }
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(ProviderError::Stream(e.to_string()))).await;
                        return;
                    }
                }
            }
        });

        Ok(Box::pin(tokio_stream_from_rx(rx)))
    }
}

pub(crate) fn tokio_stream_from_rx(
    rx: mpsc::Receiver<Result<String>>,
) -> impl futures_util::Stream<Item = Result<String>> {
    futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    })
}

#[cfg(test)]
mod tests {
    use super::gemini_thinking;

    #[test]
    fn gemini_gets_room_for_the_thinking_it_cannot_leave_out() {
        assert_eq!(gemini_thinking("gemini-2.5-flash", true), ("none", 0));
        for thorough in [true, false] {
            let (effort, room) = gemini_thinking("gemini-3.8-flash", thorough);
            assert!(effort != "none" && room >= 2048, "{effort} {room}");
        }
    }
}
