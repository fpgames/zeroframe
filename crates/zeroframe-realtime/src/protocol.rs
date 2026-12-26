//! Protocol codecs for native realtime multimodal endpoints:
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

    /// Most pictures per second the provider's documentation allows or recommends.
    fn max_stream_fps(self) -> f32 {
        match self {
            // "max 1 frame per second"; Qwen: "1 image per second".
            Self::GeminiLive | Self::QwenOmniRealtime => 1.0,
            Self::OpenAiRealtime | Self::DoubaoRealtime | Self::CustomRealtime => 10.0,
        }
    }

    /// The rate really used when `wanted` pictures per second are asked for.
    pub fn stream_fps(self, wanted: f32) -> f32 {
        wanted.clamp(0.5, self.max_stream_fps())
    }

    /// Qwen takes pictures of up to 256 KB in Base64, which a rich game scene exceeds at high quality.
    pub(crate) fn jpeg_quality(self, wanted: u8) -> u8 {
        if self == Self::QwenOmniRealtime { wanted.min(60) } else { wanted }
    }

    /// Whether the session can be told to drop its oldest pictures when it gets too long.
    pub fn has_rolling_context(self) -> bool {
        self == Self::GeminiLive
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
    /// The provider is about to close the connection; the session has to go on over a new one.
    GoAway,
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

/// Encode the initial session setup message sent right after WebSocket handshake. With
/// `rolling_context`, a provider that ends sessions after a couple of minutes of video is asked to
/// drop the oldest pictures instead ([`RealtimeProviderKind::has_rolling_context`]).
pub fn encode_session_setup(
    kind: RealtimeProviderKind,
    model: &str,
    system_prompt: &str,
    rolling_context: bool,
) -> String {
    match kind {
        RealtimeProviderKind::GeminiLive => {
            let model_name = if model.starts_with("models/") {
                model.to_string()
            } else {
                format!("models/{model}")
            };
            let mut setup = json!({
                "model": model_name,
                "generationConfig": {
                    "responseModalities": ["TEXT"],
                    "temperature": 0.1
                },
                "systemInstruction": {
                    "parts": [{ "text": system_prompt }]
                }
            });
            if rolling_context {
                setup["contextWindowCompression"] = json!({ "slidingWindow": {} });
            }
            json!({ "setup": setup }).to_string()
        }
        RealtimeProviderKind::OpenAiRealtime => json!({
            "type": "session.update",
            "session": {
                "type": "realtime",
                "output_modalities": ["text"],
                "instructions": system_prompt,
                "audio": { "input": { "turn_detection": null } }
            }
        })
        .to_string(),
        RealtimeProviderKind::DoubaoRealtime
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

/// Pictures kept in an OpenAI session, where each one stays in the conversation and is read again
/// with every reply.
const OPENAI_KEEPS_PICTURES: u64 = 5;

/// Start of the `event_id` of messages that may come too late. The provider answers those with an
/// error naming the id, which changes nothing.
const MAY_FAIL: &str = "zf_may_fail";

fn text_message(content: Value) -> String {
    json!({
        "type": "conversation.item.create",
        "item": { "type": "message", "role": "user", "content": content }
    })
    .to_string()
}

fn openai_image(jpeg: &[u8]) -> Value {
    let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg);
    json!({ "type": "input_image", "image_url": format!("data:image/jpeg;base64,{b64}") })
}

/// A tenth of a second of silence (16 kHz, 16 bit, mono). Qwen takes pictures only along with sound.
fn qwen_silence() -> String {
    let silence = base64::engine::general_purpose::STANDARD.encode([0u8; 3200]);
    json!({ "type": "input_audio_buffer.append", "audio": silence }).to_string()
}

/// Encode the `nth` picture of the running broadcast. It asks for no reply.
pub fn encode_frame_only(kind: RealtimeProviderKind, jpeg: &[u8], nth: u64) -> Vec<String> {
    let b64 = || base64::engine::general_purpose::STANDARD.encode(jpeg);
    match kind {
        RealtimeProviderKind::GeminiLive => vec![
            json!({ "realtimeInput": { "video": { "mimeType": "image/jpeg", "data": b64() } } })
                .to_string(),
        ],
        RealtimeProviderKind::QwenOmniRealtime => vec![
            qwen_silence(),
            json!({ "type": "input_image_buffer.append", "image": b64() }).to_string(),
        ],
        RealtimeProviderKind::DoubaoRealtime => {
            vec![json!({ "type": "input_image_buffer.append", "image": b64() }).to_string()]
        }
        RealtimeProviderKind::OpenAiRealtime => {
            let id = |n: u64| format!("zf_pic_{n}");
            let mut msgs = vec![
                json!({
                    "type": "conversation.item.create",
                    "item": {
                        "id": id(nth),
                        "type": "message",
                        "role": "user",
                        "content": [openai_image(jpeg)]
                    }
                })
                .to_string(),
            ];
            if let Some(old) = nth.checked_sub(OPENAI_KEEPS_PICTURES) {
                msgs.push(
                    json!({
                        "type": "conversation.item.delete",
                        "event_id": format!("{MAY_FAIL}_{old}"),
                        "item_id": id(old)
                    })
                    .to_string(),
                );
            }
            msgs
        }
        RealtimeProviderKind::CustomRealtime => vec![text_message(json!([openai_image(jpeg)]))],
    }
}

/// Ask for a decision on this picture. `system_prompt` is what the session was set up with: Qwen has
/// no text messages, so each question goes into the instructions along with it.
pub fn encode_frame_and_turn(
    kind: RealtimeProviderKind,
    system_prompt: &str,
    jpeg: &[u8],
    prompt: &str,
) -> Vec<String> {
    match kind {
        RealtimeProviderKind::OpenAiRealtime | RealtimeProviderKind::CustomRealtime => {
            let content = json!([openai_image(jpeg), { "type": "input_text", "text": prompt }]);
            vec![text_message(content), response_create(kind)]
        }
        _ => {
            let mut msgs = encode_frame_only(kind, jpeg, 0);
            msgs.extend(encode_turn_trigger(kind, system_prompt, prompt));
            msgs
        }
    }
}

fn response_create(kind: RealtimeProviderKind) -> String {
    match kind {
        RealtimeProviderKind::OpenAiRealtime => {
            json!({ "type": "response.create", "response": { "output_modalities": ["text"] } })
        }
        RealtimeProviderKind::QwenOmniRealtime => json!({ "type": "response.create" }),
        _ => json!({ "type": "response.create", "response": { "modalities": ["text"] } }),
    }
    .to_string()
}

/// Ask for a decision on the picture the broadcast has sent last (avoids uploading the identical
/// JPEG twice).
pub fn encode_turn_trigger(
    kind: RealtimeProviderKind,
    system_prompt: &str,
    prompt: &str,
) -> Vec<String> {
    match kind {
        RealtimeProviderKind::GeminiLive => vec![
            json!({
                "clientContent": {
                    "turns": [{ "role": "user", "parts": [{ "text": prompt }] }],
                    "turnComplete": true
                }
            })
            .to_string(),
        ],
        RealtimeProviderKind::QwenOmniRealtime => vec![
            json!({
                "type": "session.update",
                "session": { "instructions": format!("{system_prompt}\n\n{prompt}") }
            })
            .to_string(),
            // Commits the pictures as well, and fails without any sound.
            qwen_silence(),
            json!({ "type": "input_audio_buffer.commit" }).to_string(),
            response_create(kind),
        ],
        RealtimeProviderKind::OpenAiRealtime
        | RealtimeProviderKind::DoubaoRealtime
        | RealtimeProviderKind::CustomRealtime => vec![
            text_message(json!([{ "type": "input_text", "text": prompt }])),
            response_create(kind),
        ],
    }
}

/// Request cancellation of an in-flight model response when a major scene transition invalidates
/// actions currently being streamed (barge-in).
pub fn encode_response_cancel(kind: RealtimeProviderKind) -> Option<String> {
    match kind {
        RealtimeProviderKind::GeminiLive => None,
        // The reply may be over before this arrives.
        RealtimeProviderKind::OpenAiRealtime => Some(
            json!({ "type": "response.cancel", "event_id": format!("{MAY_FAIL}_cancel") }).to_string(),
        ),
        RealtimeProviderKind::DoubaoRealtime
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
            if v.get("goAway").is_some() {
                return RealtimeServerEvent::GoAway;
            }
            if let Some(sc) = v.get("serverContent") {
                let is = |key: &str| sc.get(key).and_then(Value::as_bool).unwrap_or(false);
                if is("interrupted") {
                    // An interrupted reply still gets its own `turnComplete`, at times in the
                    // same message.
                    return if is("turnComplete") {
                        RealtimeServerEvent::TurnComplete
                    } else {
                        RealtimeServerEvent::Interrupted
                    };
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
                if is("turnComplete") {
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
                // `response.text.done` / `response.output_text.done` come before it and only close
                // one part: taking them for the end would make `response.done` end the next turn.
                "response.done" => {
                    match v.pointer("/response/status").and_then(Value::as_str) {
                        Some("cancelled") => RealtimeServerEvent::Interrupted,
                        Some("failed") => RealtimeServerEvent::Error(
                            v.pointer("/response/status_details/error/message")
                                .and_then(Value::as_str)
                                .unwrap_or("the provider could not answer")
                                .to_string(),
                        ),
                        _ => RealtimeServerEvent::TurnComplete,
                    }
                }
                // Something that came too late, as the end of a reply that was over by then.
                "error"
                    if v.pointer("/error/code").and_then(Value::as_str)
                        == Some("response_cancel_not_active")
                        || v.pointer("/error/event_id")
                            .and_then(Value::as_str)
                            .is_some_and(|id| id.starts_with(MAY_FAIL)) =>
                {
                    RealtimeServerEvent::Ignored
                }
                "error"
                    if v.pointer("/error/code").and_then(Value::as_str) == Some("session_expired") =>
                {
                    RealtimeServerEvent::GoAway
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
        let setup_oa = encode_session_setup(RealtimeProviderKind::OpenAiRealtime, "gpt-4o-realtime-preview", "sys", true);
        assert!(setup_oa.contains("session.update"));
        let frames_oa = encode_frame_and_turn(RealtimeProviderKind::OpenAiRealtime, "sys", jpeg, "click play");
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
        let setup_gem = encode_session_setup(RealtimeProviderKind::GeminiLive, "gemini-2.5-flash", "sys", true);
        assert!(setup_gem.contains("models/gemini-2.5-flash"));
        // Without it the session ends after two minutes of video.
        let setup: Value = serde_json::from_str(&setup_gem).unwrap();
        assert!(setup["setup"]["contextWindowCompression"]["slidingWindow"].is_object(), "{setup}");
        let plain = encode_session_setup(RealtimeProviderKind::GeminiLive, "gemini-2.5-flash", "sys", false);
        assert!(!plain.contains("contextWindowCompression"));
        let frames_gem = encode_frame_and_turn(RealtimeProviderKind::GeminiLive, "sys", jpeg, "move forward");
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
        let frames_db = encode_frame_and_turn(RealtimeProviderKind::DoubaoRealtime, "sys", jpeg, "aim right");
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
    #[test]
    fn a_reply_ends_once_however_the_provider_closes_it() {
        let oa = |raw| decode_server_message(RealtimeProviderKind::OpenAiRealtime, raw);
        assert_eq!(oa(r#"{"type":"response.output_text.done","text":"click 1 1"}"#), RealtimeServerEvent::Ignored);
        assert_eq!(oa(r#"{"type":"response.done","response":{"status":"completed"}}"#), RealtimeServerEvent::TurnComplete);
        assert_eq!(oa(r#"{"type":"response.done","response":{"status":"cancelled"}}"#), RealtimeServerEvent::Interrupted);
        assert_eq!(
            oa(r#"{"type":"error","error":{"code":"response_cancel_not_active","message":"no active response"}}"#),
            RealtimeServerEvent::Ignored
        );
        let gem = |raw| decode_server_message(RealtimeProviderKind::GeminiLive, raw);
        assert_eq!(gem(r#"{"serverContent":{"interrupted":true}}"#), RealtimeServerEvent::Interrupted);
        assert_eq!(gem(r#"{"serverContent":{"interrupted":true,"turnComplete":true}}"#), RealtimeServerEvent::TurnComplete);
    }

    fn sent(msgs: Vec<String>) -> Vec<Value> {
        msgs.iter().map(|m| serde_json::from_str(m).unwrap()).collect()
    }

    #[test]
    fn openai_messages_follow_its_documentation() {
        let kind = RealtimeProviderKind::OpenAiRealtime;
        let setup = &sent(vec![encode_session_setup(kind, "gpt-realtime-2.1", "sys", true)])[0]["session"];
        assert_eq!((&setup["type"], &setup["output_modalities"]), (&json!("realtime"), &json!(["text"])));
        assert!(setup["audio"]["input"].as_object().unwrap()["turn_detection"].is_null());
        assert!(setup.get("modalities").is_none() && setup.get("temperature").is_none(), "{setup}");
        let turn = sent(encode_turn_trigger(kind, "sys", "what now?"));
        assert_eq!(turn[1]["response"], json!({ "output_modalities": ["text"] }));
        let (_, headers) = build_ws_endpoint(kind, "wss://x/v1/realtime", "m", Some("k"));
        assert_eq!(headers.len(), 1, "{headers:?}");

        // Old pictures are taken out of the conversation, and it does not matter if one is gone.
        assert_eq!(encode_frame_only(kind, b"jpg", 4).len(), 1);
        let ninth = sent(encode_frame_only(kind, b"jpg", 9));
        assert_eq!((&ninth[0]["item"]["id"], &ninth[1]["item_id"]), (&json!("zf_pic_9"), &json!("zf_pic_4")));
        let gone = json!({ "type": "error", "error": { "message": "no such item", "event_id": ninth[1]["event_id"] } });
        assert_eq!(decode_server_message(kind, &gone.to_string()), RealtimeServerEvent::Ignored);
        let failed = r#"{"type":"response.done","response":{"status":"failed","status_details":{"error":{"message":"quota"}}}}"#;
        assert_eq!(decode_server_message(kind, failed), RealtimeServerEvent::Error("quota".into()));
    }

    #[test]
    fn qwen_gets_sound_with_every_picture_and_the_question_as_instructions() {
        let kind = RealtimeProviderKind::QwenOmniRealtime;
        let turn = sent(encode_frame_and_turn(kind, "sys", b"jpg", "what now?"));
        let types: Vec<_> = turn.iter().map(|m| m["type"].as_str().unwrap()).collect();
        assert_eq!(
            types,
            [
                "input_audio_buffer.append",
                "input_image_buffer.append",
                "session.update",
                "input_audio_buffer.append",
                "input_audio_buffer.commit",
                "response.create"
            ]
        );
        assert_eq!(turn[2]["session"], json!({ "instructions": "sys\n\nwhat now?" }));
    }

    #[test]
    fn never_sends_more_pictures_than_the_provider_takes() {
        assert_eq!(RealtimeProviderKind::GeminiLive.stream_fps(3.0), 1.0);
        assert_eq!(RealtimeProviderKind::QwenOmniRealtime.stream_fps(10.0), 1.0);
        assert_eq!(RealtimeProviderKind::GeminiLive.stream_fps(0.1), 0.5);
        assert_eq!(RealtimeProviderKind::OpenAiRealtime.stream_fps(3.0), 3.0);
    }
}
