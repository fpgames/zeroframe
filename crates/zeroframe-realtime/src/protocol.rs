//! Clean-room protocol codecs for native realtime multimodal endpoints:
//! - OpenAI Realtime API (`wss://api.openai.com/v1/realtime`)
//! - Google Gemini Live / BidiGenerateContent (`wss://generativelanguage.googleapis.com/ws/...`)
//! - Volcengine Doubao Seed-Realtime (`wss://ark.cn-beijing.volces.com/api/v3/realtime`)
//! - Alibaba Bailian Qwen-Omni-Realtime (`wss://dashscope.aliyuncs.com/api-ws/v1/realtime`)

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RealtimeProviderKind {
    OpenAiRealtime,
    GeminiLive,
    DoubaoRealtime,
    QwenOmniRealtime,
    CustomRealtime,
}

#[derive(Debug, Clone, Copy)]
pub struct RealtimeProviderSpec {
    pub id: &'static str,
    pub aliases: &'static [&'static str],
    pub kind: RealtimeProviderKind,
    pub display_name: &'static str,
    pub region: &'static str,
    pub default_ws_url: &'static str,
    pub default_webrtc_session_url: Option<&'static str>,
    pub default_model: &'static str,
    pub env_key: &'static str,
}

pub const REALTIME_SPECS: &[RealtimeProviderSpec] = &[
    RealtimeProviderSpec {
        id: "openai-realtime",
        aliases: &["openai", "openai-rt", "gpt-realtime"],
        kind: RealtimeProviderKind::OpenAiRealtime,
        display_name: "OpenAI Realtime (WebSocket / WebRTC)",
        region: "global",
        default_ws_url: "wss://api.openai.com/v1/realtime",
        default_webrtc_session_url: Some("https://api.openai.com/v1/realtime/sessions"),
        default_model: "gpt-realtime-2.1",
        env_key: "OPENAI_API_KEY",
    },
    RealtimeProviderSpec {
        id: "gemini-live",
        aliases: &["gemini", "gemini-realtime", "google-live"],
        kind: RealtimeProviderKind::GeminiLive,
        display_name: "Google Gemini Live (BidiGenerateContent)",
        region: "global",
        default_ws_url: "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent",
        default_webrtc_session_url: None,
        default_model: "models/gemini-robotics-er-2-streaming-preview",
        env_key: "GEMINI_API_KEY",
    },
    RealtimeProviderSpec {
        id: "doubao-realtime",
        aliases: &["doubao", "seed-realtime", "ark-realtime", "volc-realtime"],
        kind: RealtimeProviderKind::DoubaoRealtime,
        display_name: "Volcengine Doubao Seed-Realtime (豆包实时多模态)",
        region: "cn",
        default_ws_url: "wss://ark.cn-beijing.volces.com/api/v3/realtime",
        default_webrtc_session_url: None,
        default_model: "doubao-seed-2-2-realtime",
        env_key: "ARK_API_KEY",
    },
    RealtimeProviderSpec {
        id: "qwen-realtime",
        aliases: &["qwen", "qwen-omni-realtime", "dashscope-realtime", "bailian-realtime"],
        kind: RealtimeProviderKind::QwenOmniRealtime,
        display_name: "Alibaba Bailian Qwen-Omni-Realtime (通义千问实时多模态)",
        region: "cn",
        default_ws_url: "wss://dashscope.aliyuncs.com/api-ws/v1/realtime",
        default_webrtc_session_url: None,
        default_model: "qwen3.8-omni-flash-realtime",
        env_key: "DASHSCOPE_API_KEY",
    },
    RealtimeProviderSpec {
        id: "custom-realtime",
        aliases: &["custom", "custom-ws", "ws"],
        kind: RealtimeProviderKind::CustomRealtime,
        display_name: "Custom OpenAI-Realtime-Compatible WebSocket",
        region: "custom",
        default_ws_url: "ws://127.0.0.1:8765/v1/realtime",
        default_webrtc_session_url: None,
        default_model: "default",
        env_key: "ZEROFRAME_API_KEY",
    },
];

impl RealtimeProviderKind {
    /// Matching canonical `[providers.<id>]` section name in `config.toml`, used to reuse API
    /// keys without duplicating credentials under `[duplex]`.
    pub fn config_provider_id(self) -> &'static str {
        match self {
            Self::OpenAiRealtime => "openai",
            Self::GeminiLive => "gemini",
            Self::DoubaoRealtime => "doubao",
            Self::QwenOmniRealtime => "qwen",
            Self::CustomRealtime => "custom",
        }
    }

    pub fn spec_id(self) -> &'static str {
        match self {
            Self::OpenAiRealtime => "openai-realtime",
            Self::GeminiLive => "gemini-live",
            Self::DoubaoRealtime => "doubao-realtime",
            Self::QwenOmniRealtime => "qwen-realtime",
            Self::CustomRealtime => "custom-realtime",
        }
    }
}

pub fn list_realtime_specs() -> &'static [RealtimeProviderSpec] {
    REALTIME_SPECS
}

pub fn find_realtime_spec(name: &str) -> Option<&'static RealtimeProviderSpec> {
    let needle = name.trim().to_ascii_lowercase();
    REALTIME_SPECS
        .iter()
        .find(|s| s.id == needle || s.aliases.iter().any(|a| *a == needle))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RealtimeServerEvent {
    SessionReady,
    TextDelta(String),
    TurnComplete,
    Interrupted,
    Error(String),
    Ignored,
}

/// Build the full WebSocket connection URL and HTTP upgrade headers for the selected provider.
pub fn build_ws_endpoint(
    kind: RealtimeProviderKind,
    base_url: &str,
    model: &str,
    api_key: Option<&str>,
) -> (String, Vec<(String, String)>) {
    let mut headers: Vec<(String, String)> = Vec::new();
    let url = match kind {
        RealtimeProviderKind::GeminiLive => {
            if let Some(key) = api_key.filter(|k| !k.is_empty()) {
                let sep = if base_url.contains('?') { '&' } else { '?' };
                format!("{base_url}{sep}key={key}")
            } else {
                base_url.to_string()
            }
        }
        RealtimeProviderKind::OpenAiRealtime => {
            if let Some(key) = api_key.filter(|k| !k.is_empty()) {
                headers.push(("Authorization".into(), format!("Bearer {key}")));
            }
            headers.push(("OpenAI-Beta".into(), "realtime=v1".into()));
            append_model_query(base_url, model)
        }
        RealtimeProviderKind::DoubaoRealtime
        | RealtimeProviderKind::QwenOmniRealtime
        | RealtimeProviderKind::CustomRealtime => {
            if let Some(key) = api_key.filter(|k| !k.is_empty()) {
                headers.push(("Authorization".into(), format!("Bearer {key}")));
            }
            append_model_query(base_url, model)
        }
    };
    (url, headers)
}

fn append_model_query(base_url: &str, model: &str) -> String {
    if model.is_empty() || base_url.contains("model=") {
        return base_url.to_string();
    }
    let sep = if base_url.contains('?') { '&' } else { '?' };
    format!("{base_url}{sep}model={model}")
}

/// Encode the initial session setup message sent right after WebSocket handshake.
pub fn encode_session_setup(
    kind: RealtimeProviderKind,
    model: &str,
    system_prompt: &str,
) -> String {
    match kind {
        RealtimeProviderKind::GeminiLive => {
            let model_name = if model.starts_with("models/") {
                model.to_string()
            } else {
                format!("models/{model}")
            };
            json!({
                "setup": {
                    "model": model_name,
                    "generationConfig": {
                        "responseModalities": ["TEXT"],
                        "temperature": 0.1
                    },
                    "systemInstruction": {
                        "parts": [{ "text": system_prompt }]
                    }
                }
            })
            .to_string()
        }
        RealtimeProviderKind::OpenAiRealtime
        | RealtimeProviderKind::DoubaoRealtime
        | RealtimeProviderKind::QwenOmniRealtime
        | RealtimeProviderKind::CustomRealtime => json!({
            "type": "session.update",
            "session": {
                "modalities": ["text"],
                "instructions": system_prompt,
                "temperature": 0.1,
                "turn_detection": null
            }
        })
        .to_string(),
    }
}

/// Encode a fresh JPEG frame (and optional text observation prompt) to push over the realtime socket.
pub fn encode_frame_and_turn(
    kind: RealtimeProviderKind,
    jpeg: &[u8],
    prompt: &str,
    trigger_response: bool,
) -> Vec<String> {
    let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg);
    match kind {
        RealtimeProviderKind::GeminiLive => {
            let mut msgs = vec![
                json!({
                    "realtimeInput": {
                        "video": {
                            "mimeType": "image/jpeg",
                            "data": b64
                        }
                    }
                })
                .to_string(),
            ];
            if trigger_response {
                msgs.push(
                    json!({
                        "clientContent": {
                            "turns": [{
                                "role": "user",
                                "parts": [{ "text": prompt }]
                            }],
                            "turnComplete": true
                        }
                    })
                    .to_string(),
                );
            }
            msgs
        }
        RealtimeProviderKind::QwenOmniRealtime | RealtimeProviderKind::DoubaoRealtime => {
            let mut msgs = vec![
                json!({
                    "type": "input_image_buffer.append",
                    "image": b64
                })
                .to_string(),
            ];
            if trigger_response {
                msgs.push(
                    json!({
                        "type": "conversation.item.create",
                        "item": {
                            "type": "message",
                            "role": "user",
                            "content": [{ "type": "input_text", "text": prompt }]
                        }
                    })
                    .to_string(),
                );
                msgs.push(
                    json!({
                        "type": "response.create",
                        "response": { "modalities": ["text"] }
                    })
                    .to_string(),
                );
            }
            msgs
        }
        RealtimeProviderKind::OpenAiRealtime | RealtimeProviderKind::CustomRealtime => {
            let mut content = vec![json!({
                "type": "input_image",
                "image_url": format!("data:image/jpeg;base64,{b64}")
            })];
            if !prompt.is_empty() {
                content.push(json!({
                    "type": "input_text",
                    "text": prompt
                }));
            }
            let mut msgs = vec![
                json!({
                    "type": "conversation.item.create",
                    "item": {
                        "type": "message",
                        "role": "user",
                        "content": content
                    }
                })
                .to_string(),
            ];
            if trigger_response {
                msgs.push(
                    json!({
                        "type": "response.create",
                        "response": { "modalities": ["text"] }
                    })
                    .to_string(),
                );
            }
            msgs
        }
    }
}

/// Encode only a fresh JPEG frame for continuous full-duplex background pumping (without forcing
/// a new text response turn).
pub fn encode_frame_only(kind: RealtimeProviderKind, jpeg: &[u8]) -> Vec<String> {
    encode_frame_and_turn(kind, jpeg, "", false)
}

/// Trigger a decision turn using the most recent frame already pushed by the continuous stream
/// pump (avoids uploading the identical JPEG twice).
pub fn encode_turn_trigger(kind: RealtimeProviderKind, prompt: &str) -> Vec<String> {
    match kind {
        RealtimeProviderKind::GeminiLive => vec![
            json!({
                "clientContent": {
                    "turns": [{
                        "role": "user",
                        "parts": [{ "text": prompt }]
                    }],
                    "turnComplete": true
                }
            })
            .to_string(),
        ],
        RealtimeProviderKind::OpenAiRealtime
        | RealtimeProviderKind::DoubaoRealtime
        | RealtimeProviderKind::QwenOmniRealtime
        | RealtimeProviderKind::CustomRealtime => vec![
            json!({
                "type": "conversation.item.create",
                "item": {
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": prompt }]
                }
            })
            .to_string(),
            json!({
                "type": "response.create",
                "response": { "modalities": ["text"] }
            })
            .to_string(),
        ],
    }
}

/// Request cancellation of an in-flight model response when a major scene transition invalidates
/// actions currently being streamed (barge-in).
pub fn encode_response_cancel(kind: RealtimeProviderKind) -> Option<String> {
    match kind {
        RealtimeProviderKind::GeminiLive => None,
        RealtimeProviderKind::OpenAiRealtime
        | RealtimeProviderKind::DoubaoRealtime
        | RealtimeProviderKind::QwenOmniRealtime
        | RealtimeProviderKind::CustomRealtime => Some(json!({ "type": "response.cancel" }).to_string()),
    }
}

/// Decode an incoming server JSON message into a normalized `RealtimeServerEvent`.
pub fn decode_server_message(kind: RealtimeProviderKind, raw: &str) -> RealtimeServerEvent {
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return RealtimeServerEvent::Ignored;
    };

    match kind {
        RealtimeProviderKind::GeminiLive => {
            if v.get("setupComplete").is_some() {
                return RealtimeServerEvent::SessionReady;
            }
            if let Some(err) = v.get("error") {
                return RealtimeServerEvent::Error(err.to_string());
            }
            if let Some(sc) = v.get("serverContent") {
                if sc
                    .get("interrupted")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    return RealtimeServerEvent::Interrupted;
                }
                if let Some(parts) = sc.pointer("/modelTurn/parts").and_then(Value::as_array) {
                    let mut text = String::new();
                    for p in parts {
                        if let Some(t) = p.get("text").and_then(Value::as_str) {
                            text.push_str(t);
                        }
                    }
                    if !text.is_empty() {
                        return RealtimeServerEvent::TextDelta(text);
                    }
                }
                if let Some(t) = sc
                    .pointer("/outputTranscription/text")
                    .and_then(Value::as_str)
                    && !t.is_empty()
                {
                    return RealtimeServerEvent::TextDelta(t.to_string());
                }
                if sc
                    .get("turnComplete")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    return RealtimeServerEvent::TurnComplete;
                }
            }
            RealtimeServerEvent::Ignored
        }
        RealtimeProviderKind::OpenAiRealtime
        | RealtimeProviderKind::DoubaoRealtime
        | RealtimeProviderKind::QwenOmniRealtime
        | RealtimeProviderKind::CustomRealtime => {
            let typ = v.get("type").and_then(Value::as_str).unwrap_or("");
            match typ {
                "session.created" | "session.updated" => RealtimeServerEvent::SessionReady,
                "response.text.delta"
                | "response.output_text.delta"
                | "response.audio_transcript.delta" => v
                    .get("delta")
                    .and_then(Value::as_str)
                    .map(|s| RealtimeServerEvent::TextDelta(s.to_string()))
                    .unwrap_or(RealtimeServerEvent::Ignored),
                "response.cancelled" | "response.canceled" => RealtimeServerEvent::Interrupted,
                "response.done" | "response.text.done" | "response.output_text.done" => {
                    if v.pointer("/response/status").and_then(Value::as_str) == Some("cancelled") {
                        RealtimeServerEvent::Interrupted
                    } else {
                        RealtimeServerEvent::TurnComplete
                    }
                }
                "error" => {
                    let msg = v
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| v.to_string());
                    RealtimeServerEvent::Error(msg)
                }
                _ => RealtimeServerEvent::Ignored,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_decodes_all_four_realtime_protocols() {
        let jpeg = b"\xFF\xD8\xFF\xD9";

        // 1. OpenAI Realtime
        let setup_oa = encode_session_setup(RealtimeProviderKind::OpenAiRealtime, "gpt-4o-realtime-preview", "sys");
        assert!(setup_oa.contains("session.update"));
        let frames_oa = encode_frame_and_turn(RealtimeProviderKind::OpenAiRealtime, jpeg, "click play", true);
        assert_eq!(frames_oa.len(), 2);
        assert!(frames_oa[0].contains("data:image/jpeg;base64,"));
        assert_eq!(
            decode_server_message(
                RealtimeProviderKind::OpenAiRealtime,
                r#"{"type":"response.text.delta","delta":"click 500 500\n"}"#
            ),
            RealtimeServerEvent::TextDelta("click 500 500\n".into())
        );

        // 2. Gemini Live
        let setup_gem = encode_session_setup(RealtimeProviderKind::GeminiLive, "gemini-2.5-flash", "sys");
        assert!(setup_gem.contains("models/gemini-2.5-flash"));
        let frames_gem = encode_frame_and_turn(RealtimeProviderKind::GeminiLive, jpeg, "move forward", true);
        assert_eq!(frames_gem.len(), 2);
        assert!(frames_gem[0].contains("realtimeInput"));
        assert_eq!(
            decode_server_message(
                RealtimeProviderKind::GeminiLive,
                r#"{"serverContent":{"modelTurn":{"parts":[{"text":"hold w+shift 1000\n"}]}}}"#
            ),
            RealtimeServerEvent::TextDelta("hold w+shift 1000\n".into())
        );
        assert_eq!(
            decode_server_message(
                RealtimeProviderKind::GeminiLive,
                r#"{"serverContent":{"turnComplete":true}}"#
            ),
            RealtimeServerEvent::TurnComplete
        );

        // 3. Doubao Seed-Realtime
        let frames_db = encode_frame_and_turn(RealtimeProviderKind::DoubaoRealtime, jpeg, "aim right", true);
        assert_eq!(frames_db.len(), 3);
        assert!(frames_db[0].contains("input_image_buffer.append"));

        // 4. Qwen-Omni-Realtime
        let (qwen_url, qwen_hdrs) = build_ws_endpoint(
            RealtimeProviderKind::QwenOmniRealtime,
            "wss://dashscope.aliyuncs.com/api-ws/v1/realtime",
            "qwen-omni-turbo-realtime",
            Some("sk-test"),
        );
        assert!(qwen_url.contains("model=qwen-omni-turbo-realtime"));
        assert_eq!(qwen_hdrs[0].0, "Authorization");
        assert_eq!(
            decode_server_message(
                RealtimeProviderKind::QwenOmniRealtime,
                r#"{"type":"response.audio_transcript.delta","delta":"done \"ok\"\n"}"#
            ),
            RealtimeServerEvent::TextDelta("done \"ok\"\n".into())
        );
    }
}
