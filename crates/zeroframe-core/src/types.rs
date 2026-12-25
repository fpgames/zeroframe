use serde::{Deserialize, Serialize};

use crate::coords::{CaptureMapping, Point, Rect};
use crate::luma::{DirtyRect, LumaGrid};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    /// Plan actions and trace them without injecting OS input.
    DryRun,
    /// Observe & annotate only; refuses input injection.
    Guide,
    /// Default. Always starts in pure background mode (never touches the real cursor, keyboard
    /// focus or foreground app) and automatically degrades to brief foreground bursts only when
    /// the bound window demonstrably ignores background input.
    #[default]
    Auto,
    /// Strict background-only mode. Deliver input straight to the bound window: the real cursor,
    /// keyboard focus and frontmost app are never touched; ends as inconclusive if the window
    /// ignores background input.
    Background,
    /// Always use foreground HID input (borrows focus only during input bursts, restores user
    /// focus and cursor immediately afterwards, and yields if the user moves the mouse).
    Foreground,
}

impl ExecutionMode {
    /// Whether this mode sends real OS input (as opposed to `DryRun` or `Guide`).
    pub fn is_live(self) -> bool {
        matches!(self, Self::Auto | Self::Background | Self::Foreground)
    }

    /// Whether this mode starts in background mode (requires a bound window; never grabs focus upfront).
    pub fn starts_in_background(self) -> bool {
        matches!(self, Self::Auto | Self::Background)
    }

    /// Whether this mode may automatically degrade from background to brief foreground bursts
    /// once the bound window demonstrably ignores background input.
    pub fn allows_foreground_fallback(self) -> bool {
        self == Self::Auto
    }

    /// The concrete mode used before any fallback occurs (`Auto` starts as `Background`).
    pub fn initial_effective(self) -> Self {
        if self == Self::Auto {
            Self::Background
        } else {
            self
        }
    }
}

/// One input gesture delivered to a specific window by `DesktopPlatform::background_input`.
/// Positions are fractions (`0.0..=1.0`) of the window, so they stay correct when the user moves or
/// resizes the window between the screenshot and the action.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BackgroundInput {
    Move { at: Point },
    MoveRelative { dx: f64, dy: f64, steps: u16 },
    Click { at: Point, button: MouseButton, count: u8 },
    Drag { from: Point, to: Point, duration_ms: u64 },
    Scroll { dx: i32, dy: i32, at: Option<Point> },
    Text { text: String, interval_us: u64 },
    KeyDown { key: String },
    KeyUp { key: String },
    Keys { keys: Vec<String>, hold_ms: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyModifier {
    Shift,
    Ctrl,
    Alt,
    Meta,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub id: u32,
    pub name: String,
    pub bounds: Rect,
    pub scale_factor: f64,
    pub is_primary: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TargetWindow {
    pub window_id: u64,
    pub pid: u32,
    pub app_name: String,
    pub title: String,
    pub bounds: Rect,
    pub scale_factor: f64,
    pub is_focused: bool,
    /// Minimized windows render nothing; they are restored behind other windows when bound.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_minimized: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum CaptureTarget {
    #[default]
    PrimaryDisplay,
    Display(u32),
    WindowId(u64),
    /// Window title or app name. Must identify exactly one window (see `resolve_target_window`).
    WindowTitle(String),
    Pid(u32),
    /// A window locked for the whole session. Other windows with the same name can never take its
    /// place; if the game recreates its window, only windows of the same process are considered.
    Pinned { window_id: u64, pid: u32 },
}

impl CaptureTarget {
    /// Parse a user-supplied window selector: `id:<window_id>`, `pid:<pid>`, or a title / app name.
    pub fn from_selector(raw: &str) -> Self {
        let s = raw.trim();
        if let Some((prefix, value)) = s.split_once(':') {
            let value = value.trim();
            match prefix.trim().to_ascii_lowercase().as_str() {
                "id" | "window_id" => {
                    if let Ok(id) = value.parse() {
                        return Self::WindowId(id);
                    }
                }
                "pid" => {
                    if let Ok(pid) = value.parse() {
                        return Self::Pid(pid);
                    }
                }
                _ => {}
            }
        }
        Self::WindowTitle(s.to_string())
    }

    pub fn is_window(&self) -> bool {
        !matches!(self, Self::PrimaryDisplay | Self::Display(_))
    }
}

#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub width: u32,
    pub height: u32,
    pub jpeg: Vec<u8>,
    pub luma: LumaGrid,
    pub mapping: CaptureMapping,
    pub dirty_rect: Option<DirtyRect>,
    pub window: Option<TargetWindow>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiElement {
    pub id: usize,
    pub role: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    pub bounds: Rect,
    pub enabled: bool,
    pub focused: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlatformCapabilities {
    pub os: String,
    pub arch: String,
    pub screen_capture_granted: bool,
    pub accessibility_granted: bool,
    pub hot_stream_active: bool,
    pub supports_relative_mouse: bool,
    pub supports_scancode_input: bool,
    pub supports_background_uia: bool,
    /// Can operate a bound window without taking the mouse, keyboard focus or foreground.
    pub supports_background_input: bool,
    pub notes: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selector_parses_ids_and_keeps_titles_with_colons() {
        assert_eq!(CaptureTarget::from_selector("id:15506"), CaptureTarget::WindowId(15506));
        assert_eq!(CaptureTarget::from_selector(" PID: 42 "), CaptureTarget::Pid(42));
        assert_eq!(
            CaptureTarget::from_selector("NieR: Automata"),
            CaptureTarget::WindowTitle("NieR: Automata".into())
        );
        assert_eq!(
            CaptureTarget::from_selector("id: not a number"),
            CaptureTarget::WindowTitle("id: not a number".into())
        );
    }
}
