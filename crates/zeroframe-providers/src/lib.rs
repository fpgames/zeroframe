pub mod catalog;
pub mod cli_bridge;
mod codex_server;
pub mod config;
pub mod http;

use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use zeroframe_core::CoordSpace;
use futures_util::Stream;
use thiserror::Error;

pub use catalog::{AuthMode, ProviderSpec, WireKind, find_spec, list_specs};
pub use config::{
    DuplexConfig, DuplexMode, ProviderOverride, ResolvedProvider, ZeroFrameConfig,
    detect_available_providers,
};

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("provider not configured: {0}")]
    NotConfigured(String),
    #[error("missing credentials for `{provider}`: {hint}")]
    MissingCredentials { provider: String, hint: String },
    #[error("http error ({status}): {body}")]
    Http { status: u16, body: String },
    #[error("cli bridge `{program}` failed: {detail}")]
    CliFailed { program: String, detail: String },
    #[error("stream error: {0}")]
    Stream(String),
}

pub type Result<T> = std::result::Result<T, ProviderError>;

impl ProviderError {
    /// A failure that may pass if the same request is sent again: the connection dropped or the
    /// service was briefly overloaded or unavailable. Not a refused key or a bad request.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Stream(_) => true,
            Self::Http { status, .. } => matches!(status, 408 | 425 | 429 | 500 | 502 | 503 | 504 | 529),
            _ => false,
        }
    }
}

pub type TextStream = Pin<Box<dyn Stream<Item = Result<String>> + Send>>;

#[derive(Debug, Clone)]
pub struct VisionRequest {
    pub system: String,
    pub user: String,
    /// JPEGs, in the order the prompt speaks of them.
    pub images: Vec<Vec<u8>>,
    pub max_tokens: u32,
    pub temperature: f32,
    /// Accuracy matters more than speed (a review): a provider that can think longer should.
    pub thorough: bool,
    /// Optional run-scoped session identifier. Stateful providers (such as `codex-cli`'s
    /// persistent `codex app-server`) reuse one thread across turns of the same session to hit
    /// prompt-prefix caching and support mid-turn `turn/steer`, while independent calls such as
    /// reviews leave this `None` for strict isolation.
    pub session_id: Option<String>,
}

#[async_trait]
pub trait VisionProvider: Send + Sync {
    fn id(&self) -> &str;
    fn model(&self) -> &str;
    fn coord_space(&self) -> CoordSpace;
    fn auth_mode(&self) -> AuthMode;

    /// Get ready for the first request, which is known to come later. Whatever goes wrong here goes
    /// wrong again, and is reported, when that request is made.
    async fn prepare(&self) {}

    /// Stream model text deltas incrementally so actions can execute line-by-line during generation.
    async fn stream(&self, req: VisionRequest) -> Result<TextStream>;

    /// Whether this provider maintains a live stateful session that supports mid-turn steering
    /// (`turn/steer`) and fast turn interruption (`turn/interrupt`) on major scene changes.
    fn supports_live_session(&self) -> bool {
        false
    }

    /// Push a fresh screenshot and steering note into an already-running turn (e.g. `codex
    /// app-server`'s `turn/steer`) when the screen jumps significantly while the model is thinking.
    /// Returns `Ok(true)` if accepted into the live turn, `Ok(false)` if unsupported or idle.
    async fn steer_session(
        &self,
        _session_id: &str,
        _images: &[Vec<u8>],
        _note: &str,
    ) -> Result<bool> {
        Ok(false)
    }

    /// Release any persistent session/thread held for `session_id` once a run ends.
    async fn end_session(&self, _session_id: &str) {}
}

/// Build a concrete `VisionProvider` from a `ResolvedProvider`.
pub fn build_provider(resolved: ResolvedProvider) -> Result<Arc<dyn VisionProvider>> {
    match resolved.wire {
        WireKind::OpenAiCompat => Ok(Arc::new(http::OpenAiCompatProvider::new(resolved)?)),
        WireKind::AnthropicMessages => Ok(Arc::new(http::AnthropicProvider::new(resolved)?)),
        WireKind::ClaudeCli => Ok(Arc::new(cli_bridge::ClaudeCliProvider::new(resolved)?)),
        WireKind::CodexCli => Ok(Arc::new(cli_bridge::CodexCliProvider::new(resolved)?)),
        WireKind::GeminiCli => Ok(Arc::new(cli_bridge::GeminiCliProvider::new(resolved)?)),
    }
}

/// How long to wait before each new attempt after a transient failure.
pub const RETRY_DELAYS_MS: [u64; 2] = [1000, 3000];

/// Start `req` on `provider`, sending it again after a transient failure
/// ([`ProviderError::is_transient`]) up to `RETRY_DELAYS_MS.len()` times.
pub async fn stream_with_retry(provider: &dyn VisionProvider, req: VisionRequest) -> Result<TextStream> {
    let mut delays = RETRY_DELAYS_MS.iter();
    loop {
        match provider.stream(req.clone()).await {
            Err(e) if e.is_transient() => match delays.next() {
                Some(&ms) => {
                    eprintln!("[ZeroFrame] {} request failed ({e}); sending it again in {ms} ms", provider.id());
                    tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                }
                None => return Err(e),
            },
            other => return other,
        }
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Flaky {
        calls: AtomicUsize,
        failures: usize,
        error: fn() -> ProviderError,
    }

    #[async_trait]
    impl VisionProvider for Flaky {
        fn id(&self) -> &str {
            "flaky"
        }
        fn model(&self) -> &str {
            "m"
        }
        fn coord_space(&self) -> CoordSpace {
            CoordSpace::Norm1000
        }
        fn auth_mode(&self) -> AuthMode {
            AuthMode::ApiKey
        }
        async fn stream(&self, _req: VisionRequest) -> Result<TextStream> {
            if self.calls.fetch_add(1, Ordering::SeqCst) < self.failures {
                return Err((self.error)());
            }
            Ok(Box::pin(futures_util::stream::iter(vec![Ok("ok".to_string())])))
        }
    }

    fn req() -> VisionRequest {
        VisionRequest {
            system: String::new(),
            user: String::new(),
            images: Vec::new(),
            max_tokens: 1,
            temperature: 0.0,
            thorough: false,
            session_id: None,
        }
    }

    #[tokio::test]
    async fn a_dropped_connection_is_tried_again_but_a_refused_key_is_not() {
        let flaky = Flaky { calls: AtomicUsize::new(0), failures: 1, error: || ProviderError::Stream("connection reset".into()) };
        assert!(stream_with_retry(&flaky, req()).await.is_ok());
        assert_eq!(flaky.calls.load(Ordering::SeqCst), 2);

        let refused = Flaky {
            calls: AtomicUsize::new(0),
            failures: 5,
            error: || ProviderError::Http { status: 401, body: "bad key".into() },
        };
        assert!(stream_with_retry(&refused, req()).await.is_err());
        assert_eq!(refused.calls.load(Ordering::SeqCst), 1);

        assert!(ProviderError::Http { status: 503, body: String::new() }.is_transient());
        assert!(!ProviderError::Http { status: 400, body: String::new() }.is_transient());
    }
}
