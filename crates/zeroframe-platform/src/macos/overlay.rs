//! Native macOS AI Virtual Cursor Overlay (`NSWindowSharingNone`, click-through, non-activating).
//!
//! Mirror of `windows/overlay.rs`: renders a smooth electric-cyan AI pointer and click ripple
//! invisible to ScreenCaptureKit captures. Disable via `ZEROFRAME_OVERLAY=0` or
//! `ZEROFRAME_CURSOR_OVERLAY=0`.

use zeroframe_core::Point;

unsafe extern "C" {
    fn zf_overlay_move(x: f64, y: f64);
    fn zf_overlay_click(x: f64, y: f64);
    fn zf_overlay_shutdown();
}

#[derive(Default)]
pub struct CursorOverlay;

impl CursorOverlay {
    pub fn move_to(&self, at: Point) {
        if is_enabled() {
            unsafe { zf_overlay_move(at.x, at.y) };
        }
    }

    pub fn click_at(&self, at: Point) {
        if is_enabled() {
            unsafe { zf_overlay_click(at.x, at.y) };
        }
    }
}

impl Drop for CursorOverlay {
    fn drop(&mut self) {
        if is_enabled() {
            unsafe { zf_overlay_shutdown() };
        }
    }
}

fn is_enabled() -> bool {
    if cfg!(test) {
        return false;
    }
    for key in ["ZEROFRAME_CURSOR_OVERLAY", "ZEROFRAME_OVERLAY"] {
        if let Ok(v) = std::env::var(key)
            && matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "off" | "no"
            )
        {
            return false;
        }
    }
    true
}
