//! Pluggable realtime transport layer:
//! - Production WebSocket client via `tokio-tungstenite` + `rustls` (zero OpenSSL C dependency)
//! - Ephemeral WebRTC SDP session negotiation helper for OpenAI Realtime / custom WebRTC endpoints

use std::sync::Arc;

use async_trait::async_trait;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

use crate::{RealtimeError, Result};

#[async_trait]
pub trait RealtimeTransport: Send {
    async fn send_text(&mut self, text: String) -> Result<()>;
    async fn recv_text(&mut self) -> Result<Option<String>>;
    async fn close(&mut self) -> Result<()>;
}

/// Concurrent outbound half of a full-duplex realtime transport.
#[async_trait]
pub trait RealtimeSender: Send + Sync {
    async fn send_text(&self, text: String) -> Result<()>;
    async fn close(&self) -> Result<()>;
}

/// Concurrent inbound half of a full-duplex realtime transport.
#[async_trait]
pub trait RealtimeReceiver: Send {
    async fn recv_text(&mut self) -> Result<Option<String>>;
}

pub struct WebSocketTransport {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
}

type WsSink = SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>;
type WsStream = SplitStream<WebSocketStream<MaybeTlsStream<TcpStream>>>;

pub struct WebSocketSender {
    sink: Arc<Mutex<WsSink>>,
}

pub struct WebSocketReceiver {
    stream: WsStream,
    sink: Arc<Mutex<WsSink>>,
}

impl WebSocketTransport {
    pub async fn connect(url: &str, headers: &[(String, String)]) -> Result<Self> {
        let mut req = url
            .into_client_request()
            .map_err(|e| RealtimeError::Transport(format!("invalid ws request `{url}`: {e}")))?;

        for (name, val) in headers {
            let hname = HeaderName::from_bytes(name.as_bytes()).map_err(|e| {
                RealtimeError::Transport(format!("invalid header name `{name}`: {e}"))
            })?;
            let hval = HeaderValue::from_str(val).map_err(|e| {
                RealtimeError::Transport(format!("invalid header value for `{name}`: {e}"))
            })?;
            req.headers_mut().insert(hname, hval);
        }

        let (ws, _resp) = connect_async(req)
            .await
            .map_err(|e| RealtimeError::Transport(format!("websocket connect failed: {e}")))?;
        Ok(Self { ws })
    }

    /// Split the WebSocket into independent concurrent sender and receiver halves for full-duplex
    /// continuous frame pumping and action streaming.
    pub fn split(self) -> (Arc<dyn RealtimeSender>, Box<dyn RealtimeReceiver>) {
        let (sink, stream) = self.ws.split();
        let sink = Arc::new(Mutex::new(sink));
        let sender = Arc::new(WebSocketSender {
            sink: Arc::clone(&sink),
        });
        let receiver = Box::new(WebSocketReceiver { stream, sink });
        (sender, receiver)
    }
}

#[async_trait]
impl RealtimeSender for WebSocketSender {
    async fn send_text(&self, text: String) -> Result<()> {
        self.sink
            .lock()
            .await
            .send(Message::Text(text.into()))
            .await
            .map_err(|e| RealtimeError::Transport(format!("websocket send failed: {e}")))
    }

    async fn close(&self) -> Result<()> {
        let _ = self.sink.lock().await.close().await;
        Ok(())
    }
}

#[async_trait]
impl RealtimeReceiver for WebSocketReceiver {
    async fn recv_text(&mut self) -> Result<Option<String>> {
        while let Some(item) = self.stream.next().await {
            match item {
                Ok(Message::Text(txt)) => return Ok(Some(txt.to_string())),
                Ok(Message::Binary(bin)) => {
                    if let Ok(s) = String::from_utf8(bin.to_vec()) {
                        return Ok(Some(s));
                    }
                }
                Ok(Message::Ping(payload)) => {
                    let _ = self.sink.lock().await.send(Message::Pong(payload)).await;
                }
                Ok(Message::Pong(_)) => {}
                Ok(Message::Close(Some(frame))) if !frame.reason.is_empty() => {
                    return Err(RealtimeError::Protocol(format!(
                        "server closed websocket ({}): {}",
                        frame.code, frame.reason
                    )));
                }
                Ok(Message::Close(_)) => return Ok(None),
                Ok(Message::Frame(_)) => {}
                Err(e) => {
                    return Err(RealtimeError::Transport(format!(
                        "websocket recv failed: {e}"
                    )));
                }
            }
        }
        Ok(None)
    }
}

#[async_trait]
impl RealtimeTransport for WebSocketTransport {
    async fn send_text(&mut self, text: String) -> Result<()> {
        self.ws
            .send(Message::Text(text.into()))
            .await
            .map_err(|e| RealtimeError::Transport(format!("websocket send failed: {e}")))
    }

    async fn recv_text(&mut self) -> Result<Option<String>> {
        while let Some(item) = self.ws.next().await {
            match item {
                Ok(Message::Text(txt)) => return Ok(Some(txt.to_string())),
                Ok(Message::Binary(bin)) => {
                    if let Ok(s) = String::from_utf8(bin.to_vec()) {
                        return Ok(Some(s));
                    }
                }
                Ok(Message::Ping(payload)) => {
                    let _ = self.ws.send(Message::Pong(payload)).await;
                }
                Ok(Message::Pong(_)) => {}
                Ok(Message::Close(Some(frame))) if !frame.reason.is_empty() => {
                    return Err(RealtimeError::Protocol(format!(
                        "server closed websocket ({}): {}",
                        frame.code, frame.reason
                    )));
                }
                Ok(Message::Close(_)) => return Ok(None),
                Ok(Message::Frame(_)) => {}
                Err(e) => {
                    return Err(RealtimeError::Transport(format!(
                        "websocket recv failed: {e}"
                    )));
                }
            }
        }
        Ok(None)
    }

    async fn close(&mut self) -> Result<()> {
        let _ = self.ws.close(None).await;
        Ok(())
    }
}

/// Ephemeral session token response returned by WebRTC Realtime signaling endpoints
/// (such as OpenAI `/v1/realtime/sessions`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebRtcEphemeralSession {
    pub session_id: Option<String>,
    pub client_secret: String,
    pub expires_at: Option<u64>,
    pub model: String,
}

/// Request a short-lived WebRTC ephemeral client secret using the documented public REST endpoint.
pub async fn create_webrtc_ephemeral_session(
    session_url: &str,
    api_key: &str,
    model: &str,
    instructions: &str,
) -> Result<WebRtcEphemeralSession> {
    let client = reqwest::Client::new();
    let resp = client
        .post(session_url)
        .header("Authorization", format!("Bearer {api_key}"))
        .header("Content-Type", "application/json")
        .json(&json!({
            "model": model,
            "modalities": ["text"],
            "instructions": instructions
        }))
        .send()
        .await
        .map_err(|e| RealtimeError::Transport(format!("WebRTC session HTTP failed: {e}")))?;

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        return Err(RealtimeError::Protocol(format!(
            "WebRTC session endpoint returned HTTP {status}: {body}"
        )));
    }

    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| RealtimeError::Protocol(format!("invalid WebRTC session JSON: {e}")))?;
    let secret = body
        .pointer("/client_secret/value")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            RealtimeError::Protocol("missing `client_secret.value` in WebRTC session response".into())
        })?
        .to_string();

    Ok(WebRtcEphemeralSession {
        session_id: body
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        client_secret: secret,
        expires_at: body
            .pointer("/client_secret/expires_at")
            .and_then(serde_json::Value::as_u64),
        model: model.to_string(),
    })
}

/// Exchange an SDP offer for a remote SDP answer with a Realtime WebRTC endpoint
/// (for example `https://api.openai.com/v1/realtime?model=...`) using an ephemeral client secret.
pub async fn exchange_webrtc_sdp(
    realtime_http_url: &str,
    ephemeral_secret: &str,
    model: &str,
    sdp_offer: &str,
) -> Result<String> {
    let url = if model.is_empty() || realtime_http_url.contains("model=") {
        realtime_http_url.to_string()
    } else {
        let sep = if realtime_http_url.contains('?') { '&' } else { '?' };
        format!("{realtime_http_url}{sep}model={model}")
    };
    let client = reqwest::Client::new();
    let resp = client
        .post(&url)
        .header("Authorization", format!("Bearer {ephemeral_secret}"))
        .header("Content-Type", "application/sdp")
        .body(sdp_offer.to_string())
        .send()
        .await
        .map_err(|e| RealtimeError::Transport(format!("WebRTC SDP exchange HTTP failed: {e}")))?;

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        return Err(RealtimeError::Protocol(format!(
            "WebRTC SDP exchange returned HTTP {status}: {body}"
        )));
    }
    resp.text()
        .await
        .map_err(|e| RealtimeError::Protocol(format!("failed reading SDP answer: {e}")))
}
