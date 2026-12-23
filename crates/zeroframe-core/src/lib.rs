pub mod coords;
pub mod luma;
pub mod motion;
pub mod report;
pub mod timing;
pub mod trace;
pub mod types;

pub use coords::{CaptureMapping, CoordSpace, Point, Rect, fit_patch_aligned};
pub use luma::{DirtyRect, FrameGate, LumaGrid};
pub use motion::{
    AmbientModel, ChangeDetector, ChangeScore, MotionMask, StableDetector, change_score,
    changed_beyond_animation, changed_share,
};
pub use report::{
    SuiteCaseReport, SuiteReport, load_trace_events, render_run_html, render_run_junit_xml,
    render_suite_html, render_suite_junit_xml,
};
pub use timing::{CursorSpeed, WaitBudget, cursor_ease, plan_cursor_path};
pub use trace::{AnomalyKind, ExpectationCheck, TestReport, TestTraceRecorder, TokenUsage, TraceEvent};
pub use types::{
    BackgroundInput, CaptureTarget, CapturedFrame, DisplayInfo, ExecutionMode, KeyModifier, MouseButton,
    PlatformCapabilities, TargetWindow, UiElement,
};
