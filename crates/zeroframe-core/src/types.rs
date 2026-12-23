use serde::{Deserialize, Serialize};

use crate::coords::{CaptureMapping, Rect};
use crate::luma::{DirtyRect, LumaGrid};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    /// Plan actions and trace them without injecting OS input.
    DryRun,
    /// Observe & annotate only; refuses input injection.
    Guide,
    /// Target-window background input (AX / UIA / PostMessage) without hijacking the cursor.
    Background,
    /// Full HID foreground input (fastest & required for GPU-rendered games).
    #[default]
    Foreground,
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
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum CaptureTarget {
    #[default]
    PrimaryDisplay,
    Display(u32),
    WindowId(u64),
    WindowTitle(String),
    Pid(u32),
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
    pub notes: Vec<String>,
}
