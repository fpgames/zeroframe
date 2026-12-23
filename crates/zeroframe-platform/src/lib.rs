pub mod mock;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "windows")]
pub mod windows;

use std::sync::Arc;

use async_trait::async_trait;
use zeroframe_core::{
    CaptureTarget, CapturedFrame, CursorSpeed, DisplayInfo, MouseButton, PlatformCapabilities,
    Point, TargetWindow, UiElement,
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum PlatformError {
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("target not found: {0}")]
    TargetNotFound(String),
    #[error("capture failed: {0}")]
    CaptureFailed(String),
    #[error("input injection failed: {0}")]
    InputFailed(String),
    #[error("unsupported on this platform: {0}")]
    Unsupported(String),
}

pub type Result<T> = std::result::Result<T, PlatformError>;

#[async_trait]
pub trait DesktopPlatform: Send + Sync {
    fn capabilities(&self) -> PlatformCapabilities;
    fn list_displays(&self) -> Result<Vec<DisplayInfo>>;
    fn list_windows(&self) -> Result<Vec<TargetWindow>>;
    fn is_pid_alive(&self, pid: u32) -> bool;

    /// Capture latest frame from the persistent hot stream (or warm up stream on first call).
    async fn capture(
        &self,
        target: &CaptureTarget,
        max_width: u32,
        jpeg_quality: u8,
    ) -> Result<CapturedFrame>;

    fn cursor_position(&self) -> Result<Point>;
    async fn move_mouse(&self, to: Point, speed: CursorSpeed) -> Result<()>;
    async fn move_mouse_relative(&self, dx: f64, dy: f64, steps: u16) -> Result<()>;
    async fn click(
        &self,
        at: Point,
        button: MouseButton,
        count: u8,
        speed: CursorSpeed,
    ) -> Result<()>;
    async fn drag(
        &self,
        from: Point,
        to: Point,
        duration_ms: u64,
        speed: CursorSpeed,
    ) -> Result<()>;
    async fn scroll(&self, dx: i32, dy: i32, at: Option<Point>) -> Result<()>;
    async fn type_text(&self, text: &str, interval_us: u64) -> Result<()>;
    async fn key_down(&self, key: &str) -> Result<()>;
    async fn key_up(&self, key: &str) -> Result<()>;
    async fn press_keys(&self, keys: &[String], hold_ms: u64) -> Result<()>;
    async fn focus_window(&self, window_id: u64, pid: u32) -> Result<()>;
    async fn inspect_ui(
        &self,
        target: &CaptureTarget,
        at: Option<Point>,
    ) -> Result<Vec<UiElement>>;
}

/// Resolve a `CaptureTarget` against the current live window list.
pub fn resolve_target_window(
    platform: &dyn DesktopPlatform,
    target: &CaptureTarget,
) -> Result<Option<TargetWindow>> {
    match target {
        CaptureTarget::PrimaryDisplay | CaptureTarget::Display(_) => Ok(None),
        CaptureTarget::WindowId(id) => {
            let wins = platform.list_windows()?;
            wins.into_iter()
                .find(|w| w.window_id == *id)
                .map(Some)
                .ok_or_else(|| PlatformError::TargetNotFound(format!("window_id={id}")))
        }
        CaptureTarget::Pid(pid) => {
            let wins = platform.list_windows()?;
            wins.into_iter()
                .find(|w| w.pid == *pid)
                .map(Some)
                .ok_or_else(|| PlatformError::TargetNotFound(format!("pid={pid}")))
        }
        CaptureTarget::WindowTitle(needle) => {
            let needle_l = needle.to_ascii_lowercase();
            let wins = platform.list_windows()?;
            wins.into_iter()
                .find(|w| {
                    w.title.to_ascii_lowercase().contains(&needle_l)
                        || w.app_name.to_ascii_lowercase().contains(&needle_l)
                })
                .map(Some)
                .ok_or_else(|| PlatformError::TargetNotFound(format!("window matching `{needle}`")))
        }
    }
}

/// Create the native platform backend for the current OS.
pub fn native_platform() -> Result<Arc<dyn DesktopPlatform>> {
    #[cfg(target_os = "macos")]
    {
        Ok(Arc::new(macos::MacPlatform::new()))
    }
    #[cfg(target_os = "windows")]
    {
        Ok(Arc::new(windows::WindowsPlatform::new()))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Err(PlatformError::Unsupported(
            "native backend currently supports macOS and Windows; use MockPlatform for tests"
                .into(),
        ))
    }
}
