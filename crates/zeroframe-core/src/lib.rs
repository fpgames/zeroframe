pub mod coords;
pub mod luma;
pub mod timing;
pub mod trace;
pub mod types;

pub use coords::{CaptureMapping, CoordSpace, Point, Rect, fit_patch_aligned};
pub use luma::{DirtyRect, FrameGate, LumaGrid};
pub use timing::{CursorSpeed, WaitBudget, cursor_ease, plan_cursor_path};
pub use trace::{AnomalyKind, TestReport, TestTraceRecorder, TraceEvent};
pub use types::{
    CaptureTarget, CapturedFrame, DisplayInfo, ExecutionMode, KeyModifier, MouseButton,
    PlatformCapabilities, TargetWindow, UiElement,
};
