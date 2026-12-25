pub mod dispatch;
pub mod protocol;
pub mod session;
pub mod transport;

use thiserror::Error;

pub use dispatch::{
    DispatchedRun, DuplexAiExecutor, ResolvedDuplex, resolve_duplex, resolve_duplex_api_key,
    resolve_duplex_reviewer, run_with_config, to_realtime_options,
};
pub use protocol::{
    RealtimeProviderKind, RealtimeProviderSpec, RealtimeServerEvent, build_ws_endpoint,
    decode_server_message, encode_frame_and_turn, encode_frame_only, encode_response_cancel,
    encode_session_setup, encode_turn_trigger, find_realtime_spec, list_realtime_specs,
};
pub use session::{RealtimeAgentRunner, RealtimeRunOptions};
pub use transport::{
    RealtimeReceiver, RealtimeSender, RealtimeTransport, WebRtcEphemeralSession,
    WebSocketReceiver, WebSocketSender, WebSocketTransport, create_webrtc_ephemeral_session,
    exchange_webrtc_sdp,
};

#[derive(Debug, Error)]
pub enum RealtimeError {
    #[error("missing API credentials for `{provider}` (set env var `{env_key}`)")]
    MissingCredentials { provider: String, env_key: String },
    #[error("realtime connection failed before session started: {0}")]
    Connect(String),
    #[error("realtime transport error: {0}")]
    Transport(String),
    #[error("realtime protocol error: {0}")]
    Protocol(String),
    #[error("platform error: {0}")]
    Platform(String),
}

pub type Result<T> = std::result::Result<T, RealtimeError>;
