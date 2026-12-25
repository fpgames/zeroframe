pub mod connector;
pub mod mock;
pub mod service_proto;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "windows")]
pub mod windows;

use std::sync::Arc;

use async_trait::async_trait;
use zeroframe_core::{
    BackgroundInput, CaptureTarget, CapturedFrame, CursorSpeed, DisplayInfo, MouseButton, PlatformCapabilities,
    Point, TargetWindow, UiElement,
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum PlatformError {
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("target not found: {0}")]
    TargetNotFound(String),
    #[error("ambiguous window: {0}")]
    AmbiguousTarget(String),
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

    /// Windows that exist but are minimized. Kept out of `list_windows` because that runs on every
    /// frame and minimized windows cannot be captured.
    fn list_minimized_windows(&self) -> Result<Vec<TargetWindow>> {
        Ok(Vec::new())
    }

    /// Bring a minimized window back without giving it focus or covering the user's active window.
    async fn restore_window_quietly(&self, win: &TargetWindow) -> Result<()> {
        Err(PlatformError::Unsupported(format!(
            "cannot restore minimized window {} on this platform",
            win.window_id
        )))
    }

    /// Deliver input to one window without moving the real cursor, stealing keyboard focus or
    /// changing the frontmost app.
    async fn background_input(&self, win: &TargetWindow, input: BackgroundInput) -> Result<()>;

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
    /// Bring a window to the front. Errors when the OS refused, so callers never type into
    /// whatever else is in front.
    async fn focus_window(&self, window_id: u64, pid: u32) -> Result<()>;

    /// Process owning the window that receives keyboard input right now, if known.
    fn foreground_pid(&self) -> Option<u32> {
        self.list_windows()
            .ok()?
            .into_iter()
            .find(|w| w.is_focused)
            .map(|w| w.pid)
    }

    /// Top-level window currently owning keyboard focus, as `(window_id, pid)`, if known.
    fn foreground_window(&self) -> Option<(u64, u32)> {
        self.list_windows()
            .ok()?
            .into_iter()
            .find(|w| w.is_focused)
            .map(|w| (w.window_id, w.pid))
    }

    /// Top-level window that would receive a click at a global logical point, as
    /// `(window_id, pid)`; `window_id` is 0 when only the owning process is known. `None` when the
    /// platform cannot tell.
    fn window_at(&self, _at: Point) -> Result<Option<(u64, u32)>> {
        Err(PlatformError::Unsupported("cannot tell which window is at a point".into()))
    }

    /// `window_id` belongs to `target`: it is `target` itself or one of its own dialogs or popups.
    fn is_part_of_window(&self, window_id: u64, target: u64) -> bool {
        window_id == target
    }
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
    if !target.is_window() {
        return Ok(None);
    }
    select_window(platform.list_windows()?, target).map(Some)
}

/// Lock a target onto one concrete window for the rest of a session, so windows that open later
/// with the same name are never picked up. Restores the window first if it is minimized.
pub async fn pin_target(
    platform: &dyn DesktopPlatform,
    target: &CaptureTarget,
) -> Result<CaptureTarget> {
    if !target.is_window() {
        return Ok(target.clone());
    }
    let win = match resolve_target_window(platform, target) {
        Ok(Some(win)) => win,
        Ok(None) => return Ok(target.clone()),
        Err(PlatformError::TargetNotFound(missing)) => {
            let minimized = platform.list_minimized_windows().unwrap_or_default();
            match select_window(minimized, target) {
                Ok(win) => {
                    platform.restore_window_quietly(&win).await?;
                    win
                }
                Err(PlatformError::TargetNotFound(_)) => {
                    return Err(PlatformError::TargetNotFound(missing));
                }
                Err(e) => return Err(e),
            }
        }
        Err(e) => return Err(e),
    };
    Ok(CaptureTarget::Pinned {
        window_id: win.window_id,
        pid: win.pid,
    })
}

fn select_window(wins: Vec<TargetWindow>, target: &CaptureTarget) -> Result<TargetWindow> {
    let not_found = |what: String| {
        PlatformError::TargetNotFound(format!(
            "{what} (it may be closed, or full screen on another desktop / Space)"
        ))
    };
    let largest_of = |wins: Vec<TargetWindow>, pid: u32| {
        wins.into_iter()
            .filter(|w| w.pid == pid)
            .max_by(|a, b| area(a).total_cmp(&area(b)))
    };
    match target {
        CaptureTarget::PrimaryDisplay | CaptureTarget::Display(_) => {
            Err(PlatformError::Unsupported("display targets have no window".into()))
        }
        CaptureTarget::WindowId(id) => wins
            .into_iter()
            .find(|w| w.window_id == *id)
            .ok_or_else(|| not_found(format!("window_id={id}"))),
        CaptureTarget::Pid(pid) => {
            largest_of(wins, *pid).ok_or_else(|| not_found(format!("pid={pid}")))
        }
        CaptureTarget::Pinned { window_id, pid } => {
            // The OS may recycle a window id after its owner exits, so the process must match too.
            if let Some(w) = wins
                .iter()
                .find(|w| w.window_id == *window_id && w.pid == *pid)
            {
                return Ok(w.clone());
            }
            largest_of(wins, *pid)
                .ok_or_else(|| not_found(format!("bound window_id={window_id} pid={pid}")))
        }
        CaptureTarget::WindowTitle(needle) => select_by_title(wins, needle)
            .and_then(|w| w.ok_or_else(|| not_found(format!("window matching `{needle}`")))),
    }
}

fn area(w: &TargetWindow) -> f64 {
    w.bounds.width * w.bounds.height
}

/// Exact title beats exact app name beats partial match. If the best tier still holds several
/// windows this is an error listing them: silently testing the wrong window is worse than stopping.
fn select_by_title(wins: Vec<TargetWindow>, needle: &str) -> Result<Option<TargetWindow>> {
    let n = needle.trim().to_lowercase();
    if n.is_empty() {
        return Ok(None);
    }
    let tiers: [&dyn Fn(&TargetWindow) -> bool; 3] = [
        &|w| w.title.trim().to_lowercase() == n,
        &|w| w.app_name.trim().to_lowercase() == n,
        &|w| w.title.to_lowercase().contains(&n) || w.app_name.to_lowercase().contains(&n),
    ];
    for matches in tiers {
        let mut hits: Vec<TargetWindow> = wins.iter().filter(|w| matches(w)).cloned().collect();
        // Untitled helper windows (popups, tool strips) never outrank a real titled window.
        if hits.iter().any(|w| !w.title.trim().is_empty()) {
            hits.retain(|w| !w.title.trim().is_empty());
        }
        match hits.len() {
            0 => continue,
            1 => return Ok(hits.pop()),
            _ => return Err(PlatformError::AmbiguousTarget(describe_candidates(needle, &hits))),
        }
    }
    Ok(None)
}

fn describe_candidates(needle: &str, hits: &[TargetWindow]) -> String {
    let mut out = format!(
        "{} windows match `{needle}`. Choose one by its window_id:",
        hits.len()
    );
    for w in hits {
        out.push_str(&format!(
            "\n  window_id={} pid={} app=\"{}\" title=\"{}\" size={:.0}x{:.0} at ({:.0},{:.0}){}",
            w.window_id,
            w.pid,
            w.app_name,
            w.title,
            w.bounds.width,
            w.bounds.height,
            w.bounds.x,
            w.bounds.y,
            if w.is_focused { " [active]" } else { "" }
        ));
    }
    out
}

/// Create the native platform backend for the current OS.
///
/// On Windows, when running as a standard (non-elevated) user and `ZeroFrameElevatedService` is
/// active, this transparently connects over the per-user Named Pipe so all CLI and MCP commands
/// can control elevated (administrator) games without UAC prompts.
pub fn native_platform() -> Result<Arc<dyn DesktopPlatform>> {
    #[cfg(target_os = "macos")]
    {
        Ok(Arc::new(macos::MacPlatform::new()))
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(remote) = windows::service::try_connect_elevated_service() {
            return Ok(remote);
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use zeroframe_core::Rect;

    fn win(id: u64, pid: u32, app: &str, title: &str, w: f64) -> TargetWindow {
        TargetWindow {
            window_id: id,
            pid,
            app_name: app.into(),
            title: title.into(),
            bounds: Rect::new(0.0, 0.0, w, 400.0),
            scale_factor: 1.0,
            is_focused: false,
            is_minimized: false,
        }
    }

    fn title(s: &str) -> CaptureTarget {
        CaptureTarget::WindowTitle(s.into())
    }

    #[test]
    fn duplicate_titles_are_rejected_with_every_candidate_listed() {
        let wins = vec![
            win(1, 10, "MyGame", "MyGame", 800.0),
            win(2, 11, "MyGame", "MyGame", 800.0),
        ];
        let err = select_window(wins, &title("mygame")).unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, PlatformError::AmbiguousTarget(_)));
        assert!(msg.contains("window_id=1") && msg.contains("window_id=2"), "{msg}");
    }

    #[test]
    fn exact_title_wins_over_browser_tab_that_mentions_the_game() {
        let wins = vec![
            win(1, 10, "Chrome", "MyGame wiki - guide", 1600.0),
            win(2, 11, "UnityPlayer", "MyGame", 800.0),
        ];
        assert_eq!(select_window(wins, &title("MyGame")).unwrap().window_id, 2);
    }

    #[test]
    fn untitled_helper_window_does_not_make_the_match_ambiguous() {
        let wins = vec![
            win(1, 10, "MyGame", "", 200.0),
            win(2, 10, "MyGame", "Main", 800.0),
        ];
        assert_eq!(select_window(wins, &title("MyGame")).unwrap().window_id, 2);
    }

    #[test]
    fn non_ascii_titles_match_case_insensitively() {
        let wins = vec![win(1, 10, "app", "ПРИВЕТ 原神", 800.0)];
        assert_eq!(select_window(wins, &title("привет")).unwrap().window_id, 1);
    }

    #[test]
    fn pinned_window_never_switches_to_another_process() {
        let pinned = CaptureTarget::Pinned { window_id: 1, pid: 10 };
        // Window recreated by the same game: follow it, preferring the main (largest) window.
        let wins = vec![
            win(5, 10, "MyGame", "splash", 300.0),
            win(6, 10, "MyGame", "MyGame", 800.0),
            win(7, 11, "MyGame", "MyGame", 900.0),
        ];
        assert_eq!(select_window(wins, &pinned).unwrap().window_id, 6);
        // Game gone, a same-named window and even a recycled id belong to someone else.
        let wins = vec![win(1, 11, "MyGame", "MyGame", 900.0)];
        assert!(matches!(
            select_window(wins, &pinned),
            Err(PlatformError::TargetNotFound(_))
        ));
    }
}
