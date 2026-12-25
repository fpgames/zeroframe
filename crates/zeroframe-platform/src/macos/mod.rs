mod background;
pub mod input;
mod overlay;

use std::ffi::{CStr, c_char};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use zeroframe_core::{
    BackgroundInput, CaptureMapping, CaptureTarget, CapturedFrame, CursorSpeed, DisplayInfo, FrameGate, LumaGrid,
    MouseButton, PlatformCapabilities, Point, Rect, TargetWindow, UiElement,
};
use serde::Deserialize;

use crate::{DesktopPlatform, PlatformError, Result, resolve_target_window};
use background::BackgroundState;
use overlay::CursorOverlay;

#[repr(C)]
struct ZeroFrameOut {
    seq: u64,
    timestamp_ms: u64,
    width: u32,
    height: u32,
    source_width: u32,
    source_height: u32,
    target_x: f64,
    target_y: f64,
    target_w: f64,
    target_h: f64,
    scale_factor: f64,
    jpeg_data: *mut u8,
    jpeg_len: usize,
    luma: [u8; 256 * 160],
}

unsafe extern "C" {
    fn zf_sck_preflight_permission() -> i32;
    fn zf_sck_is_hot_active() -> i32;
    fn zf_focus_window(pid: u32, window_id: u32) -> i32;
    fn zf_frontmost_pid() -> i32;
    fn zf_window_at(x: f64, y: f64, window_id: *mut u32, pid: *mut u32) -> i32;
    fn zf_list_minimized_windows_json() -> *mut c_char;
    fn zf_restore_window_quietly(pid: u32, window_id: u32) -> i32;
    fn zf_sck_list_windows_json() -> *mut c_char;
    fn zf_ax_inspect_json(
        pid: u32,
        has_point: i32,
        px: f64,
        py: f64,
        max_elements: u32,
    ) -> *mut c_char;
    fn zf_sck_free_string(ptr: *mut c_char);
    fn zf_sck_free_frame(out: *mut ZeroFrameOut);
    fn zf_sck_grab_frame(
        target_kind: u32,
        target_id: u64,
        target_w: f64,
        target_h: f64,
        max_width: u32,
        jpeg_quality: u8,
        out: *mut ZeroFrameOut,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;

    // CoreGraphics displays & POSIX kill
    fn CGGetActiveDisplayList(max_displays: u32, active: *mut u32, count: *mut u32) -> i32;
    fn CGMainDisplayID() -> u32;
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGDisplayPixelsWide(display: u32) -> usize;
    fn kill(pid: i32, sig: i32) -> i32;

    // ApplicationServices Accessibility trust check & public TCC consent prompt
    fn AXIsProcessTrusted() -> bool;
    fn zf_request_permissions(out_screen: *mut i32, out_ax: *mut i32);
    fn zf_run_main_runloop();
    fn zf_stop_main_runloop();
}

/// Request macOS Screen Recording and Accessibility permissions using Apple's documented public
/// system prompts (`CGRequestScreenCaptureAccess` and `AXIsProcessTrustedWithOptions`).
pub fn request_permissions() -> (bool, bool) {
    let mut screen = 0i32;
    let mut ax = 0i32;
    unsafe { zf_request_permissions(&mut screen, &mut ax) };
    (screen != 0, ax != 0)
}

/// Pump the macOS main CFRunLoop until [`stop_main_runloop`] is called from the worker thread.
pub fn run_main_runloop() {
    unsafe { zf_run_main_runloop() };
}

/// Wake and exit [`run_main_runloop`] on the macOS main thread.
pub fn stop_main_runloop() {
    unsafe { zf_stop_main_runloop() };
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

#[derive(Deserialize)]
struct RawMacWindow {
    window_id: u64,
    pid: u32,
    app_name: String,
    title: String,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    scale_factor: f64,
    is_focused: bool,
    #[serde(default)]
    is_minimized: bool,
}

/// Take ownership of a malloc'd JSON window list from the native bridge.
unsafe fn parse_window_list(raw: *mut c_char) -> Result<Vec<TargetWindow>> {
    if raw.is_null() {
        return Ok(Vec::new());
    }
    let json = unsafe { CStr::from_ptr(raw) }.to_string_lossy().into_owned();
    unsafe { zf_sck_free_string(raw) };
    let parsed: Vec<RawMacWindow> = serde_json::from_str(&json)
        .map_err(|e| PlatformError::CaptureFailed(format!("window list parse failed: {e}")))?;
    Ok(parsed
        .into_iter()
        .map(|w| TargetWindow {
            window_id: w.window_id,
            pid: w.pid,
            app_name: w.app_name,
            title: w.title,
            bounds: Rect::new(w.x, w.y, w.width, w.height),
            scale_factor: w.scale_factor,
            is_focused: w.is_focused,
            is_minimized: w.is_minimized,
        })
        .collect())
}

/// Owner of the frontmost normal window.
fn front_window_pid() -> Option<u32> {
    unsafe { parse_window_list(zf_sck_list_windows_json()) }
        .ok()?
        .into_iter()
        .find(|w| w.is_focused)
        .map(|w| w.pid)
}

pub struct MacPlatform {
    gate: Mutex<FrameGate>,
    background: Arc<Mutex<BackgroundState>>,
    overlay: CursorOverlay,
}

impl Default for MacPlatform {
    fn default() -> Self {
        Self::new()
    }
}

impl MacPlatform {
    pub fn new() -> Self {
        Self {
            gate: Mutex::new(FrameGate::default()),
            background: Arc::default(),
            overlay: CursorOverlay::default(),
        }
    }
}

#[async_trait]
impl DesktopPlatform for MacPlatform {
    fn capabilities(&self) -> PlatformCapabilities {
        let sc = unsafe { zf_sck_preflight_permission() != 0 };
        let ax = unsafe { AXIsProcessTrusted() };
        let hot = unsafe { zf_sck_is_hot_active() != 0 };
        let mut notes = Vec::new();
        if !sc {
            notes.push("Grant Screen Recording permission in System Settings -> Privacy & Security".into());
        }
        if !ax {
            notes.push("Grant Accessibility permission for zero-suppression HID mouse/keyboard injection".into());
        }
        PlatformCapabilities {
            os: "macos".into(),
            arch: std::env::consts::ARCH.into(),
            screen_capture_granted: sc,
            accessibility_granted: ax,
            hot_stream_active: hot,
            supports_relative_mouse: true,
            supports_scancode_input: true,
            supports_background_uia: ax,
            supports_background_input: ax,
            notes,
        }
    }

    fn list_displays(&self) -> Result<Vec<DisplayInfo>> {
        let mut ids = [0u32; 16];
        let mut count = 0u32;
        let rc = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
        if rc != 0 {
            return Err(PlatformError::CaptureFailed(format!(
                "CGGetActiveDisplayList error {rc}"
            )));
        }
        let main_id = unsafe { CGMainDisplayID() };
        let mut out = Vec::with_capacity(count as usize);
        for &id in &ids[..count as usize] {
            let b = unsafe { CGDisplayBounds(id) };
            let px_w = unsafe { CGDisplayPixelsWide(id) } as f64;
            let scale = if b.size.width > 0.0 {
                (px_w / b.size.width).max(1.0)
            } else {
                1.0
            };
            out.push(DisplayInfo {
                id,
                name: format!("Display-{id}"),
                bounds: Rect::new(b.origin.x, b.origin.y, b.size.width, b.size.height),
                scale_factor: scale,
                is_primary: id == main_id,
            });
        }
        Ok(out)
    }

    fn list_windows(&self) -> Result<Vec<TargetWindow>> {
        unsafe { parse_window_list(zf_sck_list_windows_json()) }
    }

    fn list_minimized_windows(&self) -> Result<Vec<TargetWindow>> {
        if !unsafe { AXIsProcessTrusted() } {
            return Ok(Vec::new());
        }
        unsafe { parse_window_list(zf_list_minimized_windows_json()) }
    }

    async fn restore_window_quietly(&self, win: &TargetWindow) -> Result<()> {
        let (pid, id) = (win.pid, win.window_id as u32);
        let rc = tokio::task::spawn_blocking(move || unsafe { zf_restore_window_quietly(pid, id) })
            .await
            .map_err(|e| PlatformError::InputFailed(e.to_string()))?;
        if rc == 1 {
            Ok(())
        } else {
            Err(PlatformError::TargetNotFound(format!(
                "window_id={id} is minimized and could not be restored; please restore it once by hand"
            )))
        }
    }

    async fn background_input(&self, win: &TargetWindow, input: BackgroundInput) -> Result<()> {
        if !unsafe { AXIsProcessTrusted() } {
            return Err(PlatformError::PermissionDenied(
                "Accessibility permission is required to send input (System Settings -> Privacy & Security -> Accessibility)".into(),
            ));
        }
        let to_screen = |f: Point| {
            Point::new(
                win.bounds.x + f.x * win.bounds.width,
                win.bounds.y + f.y * win.bounds.height,
            )
        };
        match &input {
            BackgroundInput::Click { at, .. } => self.overlay.click_at(to_screen(*at)),
            BackgroundInput::Move { at } => self.overlay.move_to(to_screen(*at)),
            BackgroundInput::Drag { from, to, .. } => {
                self.overlay.click_at(to_screen(*from));
                self.overlay.move_to(to_screen(*to));
            }
            BackgroundInput::Scroll { at: Some(at), .. } => self.overlay.move_to(to_screen(*at)),
            _ => {}
        }
        let state = Arc::clone(&self.background);
        let win = win.clone();
        tokio::task::spawn_blocking(move || {
            state
                .lock()
                .map_err(|_| PlatformError::InputFailed("background input state poisoned".into()))?
                .send(&win, input)
        })
        .await
        .map_err(|e| PlatformError::InputFailed(e.to_string()))?
    }

    fn is_pid_alive(&self, pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        unsafe { kill(pid as i32, 0) == 0 }
    }

    async fn capture(
        &self,
        target: &CaptureTarget,
        max_width: u32,
        jpeg_quality: u8,
    ) -> Result<CapturedFrame> {
        let resolved = resolve_target_window(self, target)?;
        let (target_kind, target_id) = match (&resolved, target) {
            (Some(win), _) => (1u32, win.window_id),
            (None, CaptureTarget::Display(id)) => (0u32, *id as u64),
            (None, _) => (0u32, 0u64),
        };
        let window_rect = resolved.as_ref().map(|w| w.bounds);
        let (target_w, target_h) = window_rect.map_or((0.0, 0.0), |r| (r.width, r.height));

        let frame_raw = tokio::task::spawn_blocking(move || {
            let mut out = ZeroFrameOut {
                seq: 0,
                timestamp_ms: 0,
                width: 0,
                height: 0,
                source_width: 0,
                source_height: 0,
                target_x: 0.0,
                target_y: 0.0,
                target_w: 0.0,
                target_h: 0.0,
                scale_factor: 1.0,
                jpeg_data: std::ptr::null_mut(),
                jpeg_len: 0,
                luma: [0u8; 256 * 160],
            };
            let mut err_buf = [0 as c_char; 512];
            let rc = unsafe {
                zf_sck_grab_frame(
                    target_kind,
                    target_id,
                    target_w,
                    target_h,
                    max_width,
                    jpeg_quality,
                    &mut out,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if rc != 0 {
                let msg = unsafe { CStr::from_ptr(err_buf.as_ptr()) }
                    .to_string_lossy()
                    .into_owned();
                if rc == -2 || msg.to_ascii_lowercase().contains("declined") {
                    return Err(PlatformError::PermissionDenied(msg));
                }
                return Err(PlatformError::CaptureFailed(msg));
            }
            let jpeg = unsafe { std::slice::from_raw_parts(out.jpeg_data, out.jpeg_len) }.to_vec();
            let luma = LumaGrid {
                cols: LumaGrid::DEFAULT_COLS,
                rows: LumaGrid::DEFAULT_ROWS,
                samples: out.luma.to_vec(),
            };
            let mapping = CaptureMapping::full_display(
                // The stream remembers where the window was when it started; use where it is now.
                window_rect.unwrap_or(Rect::new(
                    out.target_x,
                    out.target_y,
                    out.target_w,
                    out.target_h,
                )),
                out.source_width,
                out.source_height,
                out.width,
                out.height,
                out.scale_factor,
            );
            let seq = out.seq;
            let ts = out.timestamp_ms;
            let width = out.width;
            let height = out.height;
            unsafe { zf_sck_free_frame(&mut out) };
            Ok((seq, ts, width, height, jpeg, luma, mapping))
        })
        .await
        .map_err(|e| PlatformError::CaptureFailed(e.to_string()))??;

        let (seq, timestamp_ms, width, height, jpeg, luma, mapping) = frame_raw;
        let dirty_rect = self.gate.lock().unwrap().feed(luma.clone(), width, height);

        Ok(CapturedFrame {
            seq,
            timestamp_ms,
            width,
            height,
            jpeg,
            luma,
            mapping,
            dirty_rect,
            window: resolved,
        })
    }

    fn cursor_position(&self) -> Result<Point> {
        input::cursor_position()
    }

    async fn move_mouse(&self, to: Point, speed: CursorSpeed) -> Result<()> {
        self.overlay.move_to(to);
        tokio::task::spawn_blocking(move || input::move_mouse(to, speed))
            .await
            .map_err(|e| PlatformError::InputFailed(e.to_string()))?
    }

    async fn move_mouse_relative(&self, dx: f64, dy: f64, steps: u16) -> Result<()> {
        tokio::task::spawn_blocking(move || input::move_mouse_relative(dx, dy, steps))
            .await
            .map_err(|e| PlatformError::InputFailed(e.to_string()))?
    }

    async fn click(
        &self,
        at: Point,
        button: MouseButton,
        count: u8,
        speed: CursorSpeed,
    ) -> Result<()> {
        self.overlay.click_at(at);
        tokio::task::spawn_blocking(move || input::click(at, button, count, speed))
            .await
            .map_err(|e| PlatformError::InputFailed(e.to_string()))?
    }

    async fn drag(
        &self,
        from: Point,
        to: Point,
        duration_ms: u64,
        speed: CursorSpeed,
    ) -> Result<()> {
        self.overlay.click_at(from);
        let res = tokio::task::spawn_blocking(move || input::drag(from, to, duration_ms, speed))
            .await
            .map_err(|e| PlatformError::InputFailed(e.to_string()))?;
        self.overlay.move_to(to);
        res
    }

    async fn scroll(&self, dx: i32, dy: i32, at: Option<Point>) -> Result<()> {
        if let Some(p) = at {
            self.overlay.move_to(p);
        }
        tokio::task::spawn_blocking(move || input::scroll(dx, dy, at))
            .await
            .map_err(|e| PlatformError::InputFailed(e.to_string()))?
    }

    async fn type_text(&self, text: &str, interval_us: u64) -> Result<()> {
        let text = text.to_string();
        tokio::task::spawn_blocking(move || input::type_text(&text, interval_us))
            .await
            .map_err(|e| PlatformError::InputFailed(e.to_string()))?
    }

    async fn key_down(&self, key: &str) -> Result<()> {
        let key = key.to_string();
        tokio::task::spawn_blocking(move || input::key_event(&key, true))
            .await
            .map_err(|e| PlatformError::InputFailed(e.to_string()))?
    }

    async fn key_up(&self, key: &str) -> Result<()> {
        let key = key.to_string();
        tokio::task::spawn_blocking(move || input::key_event(&key, false))
            .await
            .map_err(|e| PlatformError::InputFailed(e.to_string()))?
    }

    async fn press_keys(&self, keys: &[String], hold_ms: u64) -> Result<()> {
        let keys = keys.to_vec();
        tokio::task::spawn_blocking(move || input::press_keys(&keys, hold_ms))
            .await
            .map_err(|e| PlatformError::InputFailed(e.to_string()))?
    }

    async fn focus_window(&self, window_id: u64, pid: u32) -> Result<()> {
        let ok = unsafe { zf_focus_window(pid, window_id as u32) != 0 };
        if !ok {
            return Err(PlatformError::TargetNotFound(format!("pid={pid}")));
        }
        // Activation is asynchronous; confirm it really happened.
        for _ in 0..10 {
            if self.foreground_pid() == Some(pid) {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        Err(PlatformError::InputFailed(format!(
            "macOS did not bring pid={pid} to the front"
        )))
    }

    fn foreground_pid(&self) -> Option<u32> {
        let pid = unsafe { zf_frontmost_pid() };
        (pid > 0).then_some(pid as u32)
    }

    fn foreground_window(&self) -> Option<(u64, u32)> {
        let pid = self.foreground_pid()?;
        let win_id = unsafe { parse_window_list(zf_sck_list_windows_json()) }
            .ok()
            .and_then(|wins| {
                wins.into_iter()
                    .find(|w| w.pid == pid && w.is_focused)
                    .map(|w| w.window_id)
            })
            .unwrap_or(0);
        Some((win_id, pid))
    }

    fn window_at(&self, at: Point) -> Result<Option<(u64, u32)>> {
        let (mut id, mut pid) = (0u32, 0u32);
        let found = unsafe { zf_window_at(at.x, at.y, &mut id, &mut pid) } == 1;
        Ok(found.then_some((id as u64, pid)))
    }

    async fn inspect_ui(
        &self,
        target: &CaptureTarget,
        at: Option<Point>,
    ) -> Result<Vec<UiElement>> {
        // On-demand AXUIElement inspection: strictly opt-in so regular GPU game frames incur 0 ms AX overhead.
        if !unsafe { AXIsProcessTrusted() } {
            return Err(PlatformError::PermissionDenied(
                "Accessibility permission required for macOS inspect_ui (System Settings -> Privacy & Security -> Accessibility)".into(),
            ));
        }

        let target_pid = match target {
            CaptureTarget::Pid(pid) => *pid,
            CaptureTarget::PrimaryDisplay | CaptureTarget::Display(_) => 0,
            _ => resolve_target_window(self, target)?
                .map(|w| w.pid)
                .unwrap_or(0),
        };

        #[derive(Deserialize)]
        struct RawAxElement {
            id: usize,
            role: String,
            label: String,
            value: Option<String>,
            x: f64,
            y: f64,
            width: f64,
            height: f64,
            enabled: bool,
            focused: bool,
        }

        let raw_json = tokio::task::spawn_blocking(move || {
            let (has_pt, px, py) = match at {
                Some(p) => (1, p.x, p.y),
                None => (0, 0.0, 0.0),
            };
            let ptr = unsafe { zf_ax_inspect_json(target_pid, has_pt, px, py, 120) };
            if ptr.is_null() {
                return "[]".to_string();
            }
            let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
            unsafe { zf_sck_free_string(ptr) };
            s
        })
        .await
        .map_err(|e| PlatformError::CaptureFailed(e.to_string()))?;

        let parsed: Vec<RawAxElement> = serde_json::from_str(&raw_json)
            .map_err(|e| PlatformError::CaptureFailed(format!("AX JSON parse failed: {e}")))?;
        Ok(parsed
            .into_iter()
            .map(|r| UiElement {
                id: r.id,
                role: r.role,
                label: r.label,
                value: r.value,
                bounds: Rect::new(r.x, r.y, r.width, r.height),
                enabled: r.enabled,
                focused: r.focused,
            })
            .collect())
    }
}
