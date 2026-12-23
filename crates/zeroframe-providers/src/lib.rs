pub mod catalog;
pub mod cli_bridge;
pub mod config;
pub mod http;

use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use zeroframe_core::CoordSpace;
use futures_util::Stream;
use thiserror::Error;

pub use catalog::{AuthMode, ProviderSpec, WireKind, find_spec, list_specs};
pub use config::{ZeroFrameConfig, ProviderOverride, ResolvedProvider, detect_available_providers};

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
pub type TextStream = Pin<Box<dyn Stream<Item = Result<String>> + Send>>;

#[derive(Debug, Clone)]
pub struct VisionRequest {
    pub system: String,
    pub user: String,
    pub jpeg: Option<Vec<u8>>,
    pub max_tokens: u32,
    pub temperature: f32,
}

#[async_trait]
pub trait VisionProvider: Send + Sync {
    fn id(&self) -> &str;
    fn model(&self) -> &str;
    fn coord_space(&self) -> CoordSpace;
    fn auth_mode(&self) -> AuthMode;

    /// Stream model text deltas incrementally so actions can execute line-by-line during generation.
    async fn stream(&self, req: VisionRequest) -> Result<TextStream>;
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
