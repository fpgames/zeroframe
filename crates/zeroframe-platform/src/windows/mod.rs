//! Windows ultra-low-latency platform backend (Windows 10/11).
//! - Persistent `Windows.Graphics.Capture` + D3D11 staging readback (with GDI `BitBlt` fallback)
//! - Hardware ScanCode `SendInput` (`KEYEVENTF_SCANCODE`) for DirectInput/Unity/Unreal games
//! - Relative `MOUSEEVENTF_MOVE` deltas for 3D camera aiming + `PerMonitorAwareV2` DPI handling
//! - Overlay capture exclusion (`WDA_EXCLUDEFROMCAPTURE`)
//! - Process liveness (`GetExitCodeProcess`) for automated game crash detection
//! - Background mode (default): window messages to the bound window only, see `background.rs`

mod background;
mod overlay;
pub mod service;
pub mod uia;
pub mod wgc;
mod wic;

use std::collections::HashMap;
use std::mem::size_of;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use zeroframe_core::{
    BackgroundInput, CaptureMapping, CaptureTarget, CapturedFrame, CursorSpeed, DisplayInfo, FrameGate, LumaGrid,
    MouseButton, PlatformCapabilities, Point, Rect, TargetWindow, UiElement, plan_cursor_path,
};
use windows::core::{BOOL, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, HANDLE, HWND, LPARAM, POINT, RECT, STILL_ACTIVE,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, EnumDisplayMonitors, GetDC, GetDIBits, GetMonitorInfoW,
    HDC, HMONITOR, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint, ReleaseDC, SRCCOPY,
    SelectObject,
};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, IsValidSid,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel, TokenUIAccess,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentProcess, GetCurrentThreadId, GetExitCodeProcess, OpenProcess,
    OpenProcessToken, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, GetDpiForWindow,
    MDT_EFFECTIVE_DPI, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE,
    MAPVK_VK_TO_VSC, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEINPUT, MapVirtualKeyW, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, EnumWindows, GA_ROOT, GW_OWNER, GWL_EXSTYLE, GetAncestor, GetWindow,
    WindowFromPoint, GetCursorPos, GetForegroundWindow, GetSystemMetrics,
    GetWindowLongPtrW, GetWindowPlacement, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, MONITORINFOF_PRIMARY,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_RESTORE,
    SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE,
    SetForegroundWindow, SetWindowPos, ShowWindow, ShowWindowAsync, WHEEL_DELTA, WINDOWPLACEMENT,
    WS_EX_TOPMOST,
};

use crate::{DesktopPlatform, PlatformError, Result, resolve_target_window};
use background::BackgroundWorker;
use overlay::CursorOverlay;
use wgc::{WgcManager, WgcTargetKey};

pub use wgc::exclude_window_from_capture;

/// Exclude an overlay/HUD window (by numeric HWND handle) from WGC and GDI screen capture.
pub fn exclude_hwnd_from_capture(window_id: u64) -> Result<()> {
    exclude_window_from_capture(HWND(window_id as usize as *mut _))
}

const ZEROFRAME_EXTRA_INFO: usize = 0x5A46_524D; // "ZFRM"
pub(super) const ADMIN_INPUT_DENIED: &str =
    "this game runs as administrator, so Windows blocks input from normal programs. \
     Run `zeroframe service install` once (recommended, keeps an elevated helper running), \
     or start ZeroFrame (or the agent that launches it) as administrator";
static DPI_INIT: Once = Once::new();

fn ensure_dpi_aware() {
    DPI_INIT.call_once(|| unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    });
}

fn restore_cursor_enabled() -> bool {
    !std::env::var("ZEROFRAME_RESTORE_CURSOR")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"))
}

pub struct WindowsPlatform {
    seq: AtomicU64,
    gate: Mutex<FrameGate>,
    wgc: Arc<WgcManager>,
    background: BackgroundWorker,
    overlay: CursorOverlay,
}

impl Default for WindowsPlatform {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsPlatform {
    pub fn new() -> Self {
        ensure_dpi_aware();
        Self {
            seq: AtomicU64::new(0),
            gate: Mutex::new(FrameGate::default()),
            wgc: Arc::new(WgcManager::new()),
            background: BackgroundWorker::default(),
            overlay: CursorOverlay::default(),
        }
    }

    pub(super) fn is_pid_alive_sync(pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        unsafe {
            let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                return false;
            };
            let mut code = 0u32;
            let ok = GetExitCodeProcess(handle, &mut code).is_ok() && code == STILL_ACTIVE.0 as u32;
            let _ = CloseHandle(handle);
            ok
        }
    }
}

#[async_trait]
impl DesktopPlatform for WindowsPlatform {
    fn capabilities(&self) -> PlatformCapabilities {
        let wgc_supported = wgc::is_wgc_supported();
        let wgc_active = self.wgc.is_hot_active();
        let mut notes = vec![
            "Background mode (default): input goes to the bound window as window messages; the real cursor, keyboard focus and foreground window stay with the user".into(),
            "Foreground mode: hardware ScanCode SendInput for games that only read Raw Input / DirectInput; PerMonitorAwareV2 DPI enabled".into(),
        ];
        if wgc_supported {
            notes.push(
                "Windows.Graphics.Capture (D3D11 GPU hot stream + WDA_EXCLUDEFROMCAPTURE) ready with automatic GDI BitBlt fallback".into(),
            );
        } else {
            notes.push(
                "Windows.Graphics.Capture unavailable in this session; using GDI BitBlt capture fallback".into(),
            );
        }
        PlatformCapabilities {
            os: "windows".into(),
            arch: std::env::consts::ARCH.into(),
            screen_capture_granted: true,
            accessibility_granted: true,
            hot_stream_active: wgc_active,
            supports_relative_mouse: true,
            supports_scancode_input: true,
            supports_background_uia: true,
            supports_background_input: true,
            notes,
        }
    }

    fn list_displays(&self) -> Result<Vec<DisplayInfo>> {
        ensure_dpi_aware();
        Ok(enumerate_monitors()
            .into_iter()
            .map(|m| m.info)
            .collect())
    }

    fn list_windows(&self) -> Result<Vec<TargetWindow>> {
        ensure_dpi_aware();
        Ok(enumerate_windows(false))
    }

    fn list_minimized_windows(&self) -> Result<Vec<TargetWindow>> {
        ensure_dpi_aware();
        Ok(enumerate_windows(true))
    }

    async fn restore_window_quietly(&self, win: &TargetWindow) -> Result<()> {
        let id = win.window_id;
        tokio::task::spawn_blocking(move || restore_quietly(HWND(id as usize as *mut _)))
            .await
            .map_err(|e| PlatformError::InputFailed(e.to_string()))?
    }

    async fn background_input(&self, win: &TargetWindow, input: BackgroundInput) -> Result<()> {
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
        self.background.send(win.clone(), input).await
    }

    fn is_pid_alive(&self, pid: u32) -> bool {
        Self::is_pid_alive_sync(pid)
    }

    async fn capture(
        &self,
        target: &CaptureTarget,
        max_width: u32,
        jpeg_quality: u8,
    ) -> Result<CapturedFrame> {
        ensure_dpi_aware();
        let resolved = resolve_target_window_fast(self, target)?;
        let (wgc_target, target_rect, scale_factor) = if let Some(ref w) = resolved {
            (
                WgcTargetKey::Window(w.window_id as usize as isize),
                w.bounds,
                w.scale_factor,
            )
        } else {
            let mon = resolve_monitor(target);
            (
                WgcTargetKey::Monitor(mon.hmon_raw),
                mon.info.bounds,
                mon.info.scale_factor,
            )
        };

        let fallback_window = resolved.as_ref().map(|w| w.window_id);
        let wgc = Arc::clone(&self.wgc);
        let raw_cap = tokio::task::spawn_blocking(move || {
            // Primary path: persistent Windows.Graphics.Capture + D3D11 GPU VideoProcessor
            // downscale + direct mapped staging readback + native WIC JPEG encode (< 10 ms warm).
            match wgc.grab_frame(wgc_target, max_width, jpeg_quality, Duration::from_millis(1200)) {
                Ok(frame) => Ok((
                    Some(frame.seq),
                    frame.timestamp_ms,
                    frame.src_w,
                    frame.src_h,
                    frame.out_w,
                    frame.out_h,
                    frame.jpeg,
                    frame.luma,
                )),
                Err(wgc_err) => {
                    tracing::warn!(
                        error = %wgc_err,
                        "WGC GPU capture unavailable for target; falling back to GDI BitBlt"
                    );
                    let (src_w, src_h, out_w, out_h, jpeg, luma) =
                        capture_rect_bgra(fallback_window, target_rect, max_width, jpeg_quality)?;
                    let ts = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64;
                    Ok((None, ts, src_w, src_h, out_w, out_h, jpeg, luma))
                }
            }
        })
        .await
        .map_err(|e| PlatformError::CaptureFailed(e.to_string()))??;

        let (wgc_seq, timestamp_ms, src_w, src_h, out_w, out_h, jpeg, luma) = raw_cap;
        let seq = match wgc_seq {
            Some(s) => {
                self.seq.fetch_max(s, Ordering::Relaxed);
                s
            }
            None => self.seq.fetch_add(1, Ordering::Relaxed) + 1,
        };
        let dirty_rect = self.gate.lock().unwrap().feed(luma.clone(), out_w, out_h);

        Ok(CapturedFrame {
            seq,
            timestamp_ms,
            width: out_w,
            height: out_h,
            jpeg,
            luma,
            mapping: CaptureMapping::full_display(
                target_rect,
                src_w,
                src_h,
                out_w,
                out_h,
                scale_factor,
            ),
            dirty_rect,
            window: resolved,
        })
    }

    fn cursor_position(&self) -> Result<Point> {
        ensure_dpi_aware();
        let mut pt = POINT::default();
        unsafe { GetCursorPos(&mut pt) }
            .map_err(|e| PlatformError::InputFailed(e.to_string()))?;
        Ok(Point::new(pt.x as f64, pt.y as f64))
    }

    async fn move_mouse(&self, to: Point, speed: CursorSpeed) -> Result<()> {
        self.overlay.move_to(to);
        let from = self.cursor_position().unwrap_or(to);
        tokio::task::spawn_blocking(move || {
            check_foreground_uipi(Some(to))?;
            for (pt, dt) in plan_cursor_path(from, to, speed) {
                send_mouse_abs(pt, MOUSEEVENTF_MOVE)?;
                if !dt.is_zero() {
                    thread::sleep(dt);
                }
            }
            Ok(())
        })
        .await
        .map_err(|e| PlatformError::InputFailed(e.to_string()))?
    }

    async fn move_mouse_relative(&self, dx: f64, dy: f64, steps: u16) -> Result<()> {
        let steps = steps.max(1) as usize;
        tokio::task::spawn_blocking(move || {
            check_foreground_uipi(None)?;
            let sx = dx / steps as f64;
            let sy = dy / steps as f64;
            let mut ax = 0.0;
            let mut ay = 0.0;
            for _ in 0..steps {
                ax += sx;
                ay += sy;
                let ix = ax.trunc() as i32;
                let iy = ay.trunc() as i32;
                ax -= ix as f64;
                ay -= iy as f64;
                let inp = INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx: ix,
                            dy: iy,
                            mouseData: 0,
                            dwFlags: MOUSEEVENTF_MOVE,
                            time: 0,
                            dwExtraInfo: ZEROFRAME_EXTRA_INFO,
                        },
                    },
                };
                send_inputs(&[inp])?;
                if steps > 1 {
                    thread::sleep(Duration::from_millis(8));
                }
            }
            Ok(())
        })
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
        let saved = if restore_cursor_enabled() {
            self.cursor_position().ok()
        } else {
            None
        };
        if saved.is_none() {
            self.move_mouse(at, speed).await?;
        }
        tokio::task::spawn_blocking(move || {
            if saved.is_some() {
                check_foreground_uipi(Some(at))?;
                // Instant warp minimizes physical cursor displacement; the AI virtual cursor
                // overlay provides the smooth visual cue and ripple instead.
                send_mouse_abs(at, MOUSEEVENTF_MOVE)?;
                // Let game UI raycasters (e.g. Unity EventSystem) register hover across ~2 frames
                // before the button goes down.
                thread::sleep(Duration::from_millis(35));
            }
            let (down, up) = match button {
                MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
                MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
                MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
            };
            let n = count.max(1);
            let mut result = Ok(());
            for i in 1..=n {
                if let Err(e) = send_mouse_button(down) {
                    result = Err(e);
                    break;
                }
                // 28 ms spans a full 60 FPS game frame (16.7 ms) so Unity/DirectInput never drops
                // a click between ticks.
                thread::sleep(Duration::from_millis(28));
                if let Err(e) = send_mouse_button(up) {
                    result = Err(e);
                    break;
                }
                if i < n {
                    thread::sleep(Duration::from_millis(25));
                }
            }
            if let Some(orig) = saved {
                // Keep the pointer over the button for one frame after release so UI event systems
                // commit OnPointerClick, then snap the user's real cursor straight back.
                if result.is_ok() {
                    thread::sleep(Duration::from_millis(20));
                }
                let _ = send_mouse_abs(orig, MOUSEEVENTF_MOVE);
            }
            result
        })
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
        let saved = if restore_cursor_enabled() {
            self.cursor_position().ok()
        } else {
            None
        };
        if saved.is_none() {
            self.move_mouse(from, speed).await?;
        }
        let res = tokio::task::spawn_blocking(move || {
            if saved.is_some() {
                check_foreground_uipi(Some(from))?;
                send_mouse_abs(from, MOUSEEVENTF_MOVE)?;
                thread::sleep(Duration::from_millis(35));
            }
            send_mouse_button(MOUSEEVENTF_LEFTDOWN)?;
            let steps = ((duration_ms / 8) as usize).clamp(4, 120);
            let dt = Duration::from_millis((duration_ms / steps as u64).max(4));
            for i in 1..=steps {
                let t = i as f64 / steps as f64;
                let pt = Point::new(from.x + (to.x - from.x) * t, from.y + (to.y - from.y) * t);
                if let Err(e) = send_mouse_abs(pt, MOUSEEVENTF_MOVE) {
                    let _ = send_mouse_button(MOUSEEVENTF_LEFTUP);
                    if let Some(orig) = saved {
                        let _ = send_mouse_abs(orig, MOUSEEVENTF_MOVE);
                    }
                    return Err(e);
                }
                thread::sleep(dt);
            }
            let up_res = send_mouse_button(MOUSEEVENTF_LEFTUP);
            if let Some(orig) = saved {
                if up_res.is_ok() {
                    thread::sleep(Duration::from_millis(15));
                }
                let _ = send_mouse_abs(orig, MOUSEEVENTF_MOVE);
            }
            up_res
        })
        .await
        .map_err(|e| PlatformError::InputFailed(e.to_string()))?;
        self.overlay.move_to(to);
        res
    }

    async fn scroll(&self, dx: i32, dy: i32, at: Option<Point>) -> Result<()> {
        if let Some(p) = at {
            self.overlay.move_to(p);
        }
        let saved = if at.is_some() && restore_cursor_enabled() {
            self.cursor_position().ok()
        } else {
            None
        };
        if let Some(p) = at
            && saved.is_none()
        {
            self.move_mouse(p, CursorSpeed::Fast).await?;
        }
        tokio::task::spawn_blocking(move || {
            if let Some(p) = at {
                if saved.is_some() {
                    check_foreground_uipi(Some(p))?;
                    send_mouse_abs(p, MOUSEEVENTF_MOVE)?;
                    thread::sleep(Duration::from_millis(8));
                }
            } else {
                check_foreground_uipi(None)?;
            }
            let mut batch = Vec::new();
            if dy != 0 {
                batch.push(INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx: 0,
                            dy: 0,
                            mouseData: (dy * WHEEL_DELTA as i32) as u32,
                            dwFlags: MOUSEEVENTF_WHEEL,
                            time: 0,
                            dwExtraInfo: ZEROFRAME_EXTRA_INFO,
                        },
                    },
                });
            }
            if dx != 0 {
                batch.push(INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx: 0,
                            dy: 0,
                            mouseData: (dx * WHEEL_DELTA as i32) as u32,
                            dwFlags: MOUSEEVENTF_HWHEEL,
                            time: 0,
                            dwExtraInfo: ZEROFRAME_EXTRA_INFO,
                        },
                    },
                });
            }
            let res = if !batch.is_empty() {
                send_inputs(&batch)
            } else {
                Ok(())
            };
            if let Some(orig) = saved {
                if res.is_ok() {
                    thread::sleep(Duration::from_millis(10));
                }
                let _ = send_mouse_abs(orig, MOUSEEVENTF_MOVE);
            }
            res
        })
        .await
        .map_err(|e| PlatformError::InputFailed(e.to_string()))?
    }

    async fn type_text(&self, text: &str, _interval_us: u64) -> Result<()> {
        let units: Vec<u16> = text.encode_utf16().collect();
        tokio::task::spawn_blocking(move || {
            check_foreground_uipi(None)?;
            // Single batched SendInput call for ultra-fast Unicode typing.
            let mut batch = Vec::with_capacity(units.len() * 2);
            for u in units {
                batch.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: u,
                            dwFlags: KEYEVENTF_UNICODE,
                            time: 0,
                            dwExtraInfo: ZEROFRAME_EXTRA_INFO,
                        },
                    },
                });
                batch.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: u,
                            dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                            time: 0,
                            dwExtraInfo: ZEROFRAME_EXTRA_INFO,
                        },
                    },
                });
            }
            if !batch.is_empty() {
                send_inputs(&batch)?;
            }
            Ok(())
        })
        .await
        .map_err(|e| PlatformError::InputFailed(e.to_string()))?
    }

    async fn key_down(&self, key: &str) -> Result<()> {
        let vk = win_vk(key).ok_or_else(|| PlatformError::InputFailed(format!("unknown key `{key}`")))?;
        check_foreground_uipi(None)?;
        let inp = make_scancode_key(vk, false);
        send_inputs(&[inp])
    }

    async fn key_up(&self, key: &str) -> Result<()> {
        let vk = win_vk(key).ok_or_else(|| PlatformError::InputFailed(format!("unknown key `{key}`")))?;
        check_foreground_uipi(None)?;
        let inp = make_scancode_key(vk, true);
        send_inputs(&[inp])
    }

    async fn press_keys(&self, keys: &[String], hold_ms: u64) -> Result<()> {
        let mut mod_vks = Vec::new();
        let mut main_vks = Vec::new();
        for k in keys {
            let vk = win_vk(k)
                .ok_or_else(|| PlatformError::InputFailed(format!("unknown key `{k}`")))?;
            if matches!(vk, 0xA0..=0xA5 | 0x5B | 0x5C) {
                mod_vks.push(vk);
            } else {
                main_vks.push(vk);
            }
        }
        let mut vks = Vec::with_capacity(mod_vks.len() + main_vks.len());
        vks.extend(mod_vks);
        vks.extend(main_vks);
        tokio::task::spawn_blocking(move || {
            check_foreground_uipi(None)?;
            let downs: Vec<INPUT> = vks.iter().map(|&vk| make_scancode_key(vk, false)).collect();
            send_inputs(&downs)?;
            thread::sleep(Duration::from_millis(hold_ms.max(12)));
            let ups: Vec<INPUT> = vks
                .iter()
                .rev()
                .map(|&vk| make_scancode_key(vk, true))
                .collect();
            send_inputs(&ups)?;
            Ok(())
        })
        .await
        .map_err(|e| PlatformError::InputFailed(e.to_string()))?
    }

    async fn focus_window(&self, window_id: u64, pid: u32) -> Result<()> {
        let raw = window_id as usize as isize;
        tokio::task::spawn_blocking(move || {
            let hwnd = HWND(raw as *mut _);
            if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                return Err(PlatformError::TargetNotFound(format!("window_id={window_id}")));
            }
            let mut owner_pid = pid;
            if owner_pid == 0 {
                unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner_pid)) };
            }
            // Refuse before stealing focus if UIPI will block all foreground input anyway.
            check_uipi_for_pid(owner_pid)?;
            let is_front = || unsafe {
                let fg = GetForegroundWindow();
                !fg.is_invalid() && GetAncestor(fg, GA_ROOT) == hwnd
            };
            unsafe {
                if IsIconic(hwnd).as_bool() {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                }
                let _ = SetForegroundWindow(hwnd);
            }
            if is_front() {
                return Ok(());
            }
            // Windows only lets the process that owns the foreground hand it over. Share its input
            // state for a moment so the request comes from there.
            unsafe {
                let me = GetCurrentThreadId();
                let fg_thread = GetWindowThreadProcessId(GetForegroundWindow(), None);
                let joined = fg_thread != 0 && fg_thread != me && AttachThreadInput(me, fg_thread, true).as_bool();
                let _ = BringWindowToTop(hwnd);
                let _ = SetForegroundWindow(hwnd);
                if joined {
                    let _ = AttachThreadInput(me, fg_thread, false);
                }
            }
            for _ in 0..10 {
                if is_front() {
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(PlatformError::InputFailed(format!(
                "Windows refused to bring window_id={window_id} to the front"
            )))
        })
        .await
        .map_err(|e| PlatformError::InputFailed(e.to_string()))?
    }

    fn foreground_pid(&self) -> Option<u32> {
        let fg = unsafe { GetForegroundWindow() };
        if fg.is_invalid() {
            return None;
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(fg, Some(&mut pid)) };
        (pid != 0).then_some(pid)
    }

    fn foreground_window(&self) -> Option<(u64, u32)> {
        let fg = unsafe { GetForegroundWindow() };
        if fg.is_invalid() {
            return None;
        }
        let root = unsafe { GetAncestor(fg, GA_ROOT) };
        let top = if root.is_invalid() { fg } else { root };
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(top, Some(&mut pid)) };
        (pid != 0).then_some((top.0 as usize as u64, pid))
    }

    fn is_part_of_window(&self, window_id: u64, target: u64) -> bool {
        // Dialogs and popups a window opens are owned by it.
        let mut h = HWND(window_id as usize as *mut _);
        for _ in 0..16 {
            if h.0 as usize as u64 == target {
                return true;
            }
            match unsafe { GetWindow(h, GW_OWNER) } {
                Ok(owner) if !owner.is_invalid() => h = owner,
                _ => return false,
            }
        }
        false
    }

    fn window_at(&self, at: Point) -> Result<Option<(u64, u32)>> {
        ensure_dpi_aware();
        let pt = POINT {
            x: at.x.round() as i32,
            y: at.y.round() as i32,
        };
        let hit = unsafe { WindowFromPoint(pt) };
        if hit.is_invalid() {
            return Ok(None);
        }
        let top = unsafe { GetAncestor(hit, GA_ROOT) };
        let top = if top.is_invalid() { hit } else { top };
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(top, Some(&mut pid)) };
        Ok(Some((top.0 as usize as u64, pid)))
    }

    async fn inspect_ui(
        &self,
        target: &CaptureTarget,
        at: Option<Point>,
    ) -> Result<Vec<UiElement>> {
        ensure_dpi_aware();
        let hwnd_raw = match target {
            CaptureTarget::PrimaryDisplay | CaptureTarget::Display(_) => None,
            CaptureTarget::WindowId(id) => Some(*id as usize as isize),
            _ => resolve_target_window(self, target)?
                .map(|w| w.window_id as usize as isize),
        };
        tokio::task::spawn_blocking(move || uia::inspect_window_or_point(hwnd_raw, at, 120))
            .await
            .map_err(|e| PlatformError::CaptureFailed(e.to_string()))?
    }
}

const SECURITY_MANDATORY_HIGH_RID: u32 = 0x3000;
const SECURITY_MANDATORY_SYSTEM_RID: u32 = 0x4000;

pub(super) struct OwnedHandle(pub(super) HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SelfPrivilege {
    integrity_rid: u32,
    ui_access: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TargetIntegrity {
    Level(u32),
    AccessDenied,
    Unknown,
}

fn uipi_blocks(caller: SelfPrivilege, target: TargetIntegrity) -> bool {
    match target {
        TargetIntegrity::Level(il) => {
            if caller.ui_access {
                il >= SECURITY_MANDATORY_SYSTEM_RID && caller.integrity_rid < il
            } else {
                caller.integrity_rid < il
            }
        }
        // A non-elevated process gets ERROR_ACCESS_DENIED opening the token of a UAC-elevated
        // process whose default token owner is BUILTIN\Administrators.
        TargetIntegrity::AccessDenied => {
            !caller.ui_access && caller.integrity_rid < SECURITY_MANDATORY_HIGH_RID
        }
        TargetIntegrity::Unknown => false,
    }
}

fn token_integrity_rid(token: HANDLE) -> Option<u32> {
    let mut len = 0u32;
    let _ = unsafe { GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut len) };
    if (len as usize) < size_of::<TOKEN_MANDATORY_LABEL>() {
        return None;
    }
    let words = (len as usize).div_ceil(size_of::<usize>());
    let mut buf = vec![0usize; words];
    unsafe {
        GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some(buf.as_mut_ptr().cast()),
            len,
            &mut len,
        )
    }
    .ok()?;
    let label = unsafe { &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL) };
    let sid = label.Label.Sid;
    if sid.is_invalid() || !unsafe { IsValidSid(sid) }.as_bool() {
        return None;
    }
    let count_ptr = unsafe { GetSidSubAuthorityCount(sid) };
    if count_ptr.is_null() {
        return None;
    }
    let count = unsafe { *count_ptr };
    if count == 0 {
        return None;
    }
    let rid_ptr = unsafe { GetSidSubAuthority(sid, (count - 1) as u32) };
    if rid_ptr.is_null() {
        return None;
    }
    Some(unsafe { *rid_ptr })
}

fn token_ui_access(token: HANDLE) -> bool {
    let mut flag = 0u32;
    let mut len = 0u32;
    unsafe {
        GetTokenInformation(
            token,
            TokenUIAccess,
            Some((&mut flag as *mut u32).cast()),
            size_of::<u32>() as u32,
            &mut len,
        )
    }
    .is_ok()
        && flag != 0
}

fn self_privilege() -> Option<SelfPrivilege> {
    static CACHE: OnceLock<Option<SelfPrivilege>> = OnceLock::new();
    *CACHE.get_or_init(|| {
        let mut tok = HANDLE::default();
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) }.ok()?;
        let tok = OwnedHandle(tok);
        let integrity_rid = token_integrity_rid(tok.0)?;
        let ui_access = token_ui_access(tok.0);
        Some(SelfPrivilege {
            integrity_rid,
            ui_access,
        })
    })
}

/// Whether the current process runs with High (Administrator) integrity or higher.
pub fn is_current_process_elevated() -> bool {
    self_privilege().is_some_and(|p| p.integrity_rid >= SECURITY_MANDATORY_HIGH_RID)
}

fn query_process_integrity(pid: u32) -> TargetIntegrity {
    if pid == 0 || pid == std::process::id() {
        return TargetIntegrity::Unknown;
    }
    let proc = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(h) => OwnedHandle(h),
        Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => {
            return TargetIntegrity::AccessDenied;
        }
        Err(_) => return TargetIntegrity::Unknown,
    };
    let mut tok = HANDLE::default();
    match unsafe { OpenProcessToken(proc.0, TOKEN_QUERY, &mut tok) } {
        Ok(()) => {
            let tok = OwnedHandle(tok);
            match token_integrity_rid(tok.0) {
                Some(rid) => TargetIntegrity::Level(rid),
                None => TargetIntegrity::Unknown,
            }
        }
        Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => TargetIntegrity::AccessDenied,
        Err(_) => TargetIntegrity::Unknown,
    }
}

fn check_uipi_for_pid(pid: u32) -> Result<()> {
    if pid == 0 || pid == std::process::id() {
        return Ok(());
    }
    let Some(caller) = self_privilege() else {
        return Ok(());
    };
    if uipi_blocks(caller, query_process_integrity(pid)) {
        return Err(PlatformError::PermissionDenied(ADMIN_INPUT_DENIED.into()));
    }
    Ok(())
}

/// Windows UIPI silently drops `SendInput` when the foreground window (or the window under an
/// absolute pointer target) runs at a higher integrity level than our process. Check before
/// injecting so foreground mode fails honestly instead of reporting `"sent"`.
fn check_foreground_uipi(point: Option<Point>) -> Result<()> {
    ensure_dpi_aware();
    let mut fg_pid = 0u32;
    let fg = unsafe { GetForegroundWindow() };
    if !fg.is_invalid() {
        unsafe { GetWindowThreadProcessId(fg, Some(&mut fg_pid)) };
        check_uipi_for_pid(fg_pid)?;
    }
    if let Some(at) = point {
        let pt = POINT {
            x: at.x.round() as i32,
            y: at.y.round() as i32,
        };
        let hit = unsafe { WindowFromPoint(pt) };
        if !hit.is_invalid() {
            let top = unsafe { GetAncestor(hit, GA_ROOT) };
            let top = if top.is_invalid() { hit } else { top };
            let mut pt_pid = 0u32;
            unsafe { GetWindowThreadProcessId(top, Some(&mut pt_pid)) };
            if pt_pid != 0 && pt_pid != fg_pid {
                check_uipi_for_pid(pt_pid)?;
            }
        }
    }
    Ok(())
}

fn send_inputs(inputs: &[INPUT]) -> Result<()> {
    if inputs.is_empty() {
        return Ok(());
    }
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) } as usize;
    if sent == inputs.len() {
        return Ok(());
    }
    let err = windows::core::Error::from_thread();
    if err.code() == ERROR_ACCESS_DENIED.to_hresult() {
        return Err(PlatformError::PermissionDenied(ADMIN_INPUT_DENIED.into()));
    }
    // UIPI can cause SendInput to return 0 without setting ERROR_ACCESS_DENIED.
    check_foreground_uipi(None)?;
    Err(PlatformError::InputFailed(format!(
        "SendInput delivered {sent} of {} event(s): {err}",
        inputs.len()
    )))
}

/// Send a pure mouse button down/up event with zero delta (`dx=0, dy=0`), matching physical mouse
/// Raw Input (`RAWMOUSE`) packets so games like Unity never mistake a click for a huge drag.
fn send_mouse_button(flag: MOUSE_EVENT_FLAGS) -> Result<()> {
    let inp = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: flag,
                time: 0,
                dwExtraInfo: ZEROFRAME_EXTRA_INFO,
            },
        },
    };
    send_inputs(&[inp])
}

fn send_mouse_abs(pt: Point, flags: MOUSE_EVENT_FLAGS) -> Result<()> {
    let inp = unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN) as f64;
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN) as f64;
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1) as f64;
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1) as f64;
        let nx = (((pt.x - vx) * 65535.0) / vw).round().clamp(0.0, 65535.0) as i32;
        let ny = (((pt.y - vy) * 65535.0) / vh).round().clamp(0.0, 65535.0) as i32;
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: nx,
                    dy: ny,
                    mouseData: 0,
                    dwFlags: flags | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    time: 0,
                    dwExtraInfo: ZEROFRAME_EXTRA_INFO,
                },
            },
        }
    };
    send_inputs(&[inp])
}

/// Keys that sit outside the original keyboard block and carry the "extended" flag, so arrows are
/// not read as the numeric pad and right Ctrl/Alt are not read as the left ones.
fn is_extended_key(vk: u16) -> bool {
    matches!(vk, 0x21..=0x28 | 0x2D | 0x2E | 0x5B | 0x5C | 0xA3 | 0xA5)
}

/// Hardware ScanCode key event so DirectInput / RawInput / Unity / Unreal games accept every keystroke.
fn make_scancode_key(vk: u16, key_up: bool) -> INPUT {
    let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16;
    let mut flags: KEYBD_EVENT_FLAGS = KEYEVENTF_SCANCODE;
    if key_up {
        flags |= KEYEVENTF_KEYUP;
    }
    if is_extended_key(vk) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: ZEROFRAME_EXTRA_INFO,
            },
        },
    }
}

struct MonitorEntry {
    hmon_raw: isize,
    info: DisplayInfo,
}

fn enumerate_monitors() -> Vec<MonitorEntry> {
    let mut monitors: Vec<MonitorEntry> = Vec::new();
    unsafe extern "system" fn enum_cb(
        hmon: HMONITOR,
        _hdc: HDC,
        _rc: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let list = unsafe { &mut *(data.0 as *mut Vec<MonitorEntry>) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetMonitorInfoW(hmon, &mut info).as_bool() } {
            let r = info.rcMonitor;
            let id = (list.len() + 1) as u32;
            let mut dpi_x = 96u32;
            let mut dpi_y = 96u32;
            let scale_factor = if unsafe {
                GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok()
            } && dpi_x > 0
            {
                (dpi_x as f64 / 96.0).max(1.0)
            } else {
                1.0
            };
            list.push(MonitorEntry {
                hmon_raw: hmon.0 as isize,
                info: DisplayInfo {
                    id,
                    name: format!("Monitor-{id}"),
                    bounds: Rect::new(
                        r.left as f64,
                        r.top as f64,
                        (r.right - r.left) as f64,
                        (r.bottom - r.top) as f64,
                    ),
                    scale_factor,
                    is_primary: (info.dwFlags & MONITORINFOF_PRIMARY) != 0,
                },
            });
        }
        BOOL(1)
    }

    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_cb),
            LPARAM(&mut monitors as *mut Vec<MonitorEntry> as isize),
        );
    }
    monitors
}

fn resolve_monitor(target: &CaptureTarget) -> MonitorEntry {
    let monitors = enumerate_monitors();
    if let CaptureTarget::Display(id) = target
        && let Some(found) = monitors.iter().find(|m| m.info.id == *id)
    {
        return MonitorEntry {
            hmon_raw: found.hmon_raw,
            info: found.info.clone(),
        };
    }
    if let Some(primary) = monitors.into_iter().find(|m| m.info.is_primary) {
        return primary;
    }
    let hmon = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
    MonitorEntry {
        hmon_raw: hmon.0 as isize,
        info: DisplayInfo {
            id: 1,
            name: "Monitor-1".into(),
            bounds: Rect::new(0.0, 0.0, 1920.0, 1080.0),
            scale_factor: 1.0,
            is_primary: true,
        },
    }
}

/// Fast O(1) window resolution for `WindowId` / `Pinned` targets (avoids enumerating all desktop
/// windows and querying every process on every frame). Falls back to full enumeration for title/pid.
fn resolve_target_window_fast(
    platform: &WindowsPlatform,
    target: &CaptureTarget,
) -> Result<Option<TargetWindow>> {
    match target {
        CaptureTarget::PrimaryDisplay | CaptureTarget::Display(_) => Ok(None),
        CaptureTarget::WindowId(wid) => {
            let hwnd = HWND(*wid as usize as *mut _);
            if unsafe { IsWindow(Some(hwnd)) }.as_bool()
                && let Some(mut win) = window_info(hwnd, unsafe { GetForegroundWindow() }, false)
            {
                if let Some(name) = app_name_for_pid(win.pid) {
                    win.app_name = name;
                }
                return Ok(Some(win));
            }
            Err(PlatformError::TargetNotFound(format!("window_id={wid}")))
        }
        CaptureTarget::Pinned { window_id, pid } => {
            let hwnd = HWND(*window_id as usize as *mut _);
            if unsafe { IsWindow(Some(hwnd)) }.as_bool()
                && let Some(mut win) = window_info(hwnd, unsafe { GetForegroundWindow() }, false)
                && win.pid == *pid
            {
                if let Some(name) = app_name_for_pid(win.pid) {
                    win.app_name = name;
                }
                return Ok(Some(win));
            }
            Err(PlatformError::TargetNotFound(format!(
                "window_id={window_id} pid={pid}"
            )))
        }
        _ => resolve_target_window(platform, target),
    }
}

/// GDI capture used when Windows.Graphics.Capture is unavailable. A window is asked to draw itself,
/// so other windows covering it do not end up in the picture; displays copy the screen.
fn capture_rect_bgra(
    window: Option<u64>,
    rect: Rect,
    max_width: u32,
    jpeg_quality: u8,
) -> Result<(u32, u32, u32, u32, Vec<u8>, LumaGrid)> {
    let printed = window.and_then(|id| print_window_bgra(HWND(id as usize as *mut _), rect));
    let (w, h, bgra) = match printed {
        Some(found) => found,
        None => screen_bgra(rect)?,
    };

    let src_w = w as u32;
    let src_h = h as u32;
    let stride = (src_w as usize) * 4;
    let luma = LumaGrid::from_bgra(&bgra, src_w, src_h, stride);

    let mut scratch = Vec::new();
    let (out_w, out_h, jpeg) =
        wic::encode_bgra_scaled(&bgra, src_w, src_h, stride, max_width, jpeg_quality, &mut scratch)?;

    Ok((src_w, src_h, out_w, out_h, jpeg, luma))
}

/// Top-down 32-bit pixels of a memory DC's bitmap.
unsafe fn read_bitmap(hdc_mem: HDC, hbm: windows::Win32::Graphics::Gdi::HBITMAP, w: i32, h: i32) -> Vec<u8> {
    let mut bgra = vec![0u8; (w as usize) * (h as usize) * 4];
    let mut bi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    unsafe {
        let _ = GetDIBits(
            hdc_mem,
            hbm,
            0,
            h as u32,
            Some(bgra.as_mut_ptr() as *mut _),
            &mut bi,
            DIB_RGB_COLORS,
        );
    }
    bgra
}

fn screen_bgra(rect: Rect) -> Result<(i32, i32, Vec<u8>)> {
    let w = (rect.width.round() as i32).max(1);
    let h = (rect.height.round() as i32).max(1);
    let x = rect.x.round() as i32;
    let y = rect.y.round() as i32;
    unsafe {
        let hdc_screen = GetDC(None);
        let hdc_mem = CreateCompatibleDC(Some(hdc_screen));
        let hbm = CreateCompatibleBitmap(hdc_screen, w, h);
        let old = SelectObject(hdc_mem, hbm.into());
        let ok = BitBlt(hdc_mem, 0, 0, w, h, Some(hdc_screen), x, y, SRCCOPY);
        let bgra = read_bitmap(hdc_mem, hbm, w, h);
        SelectObject(hdc_mem, old);
        let _ = DeleteObject(hbm.into());
        let _ = DeleteDC(hdc_mem);
        let _ = ReleaseDC(None, hdc_screen);
        ok.map_err(|e| PlatformError::CaptureFailed(e.to_string()))?;
        Ok((w, h, bgra))
    }
}

/// Have the window render itself (`PW_RENDERFULLCONTENT` also covers DirectX content), then crop the
/// invisible resize border so the result lines up with `visible` (the DWM frame bounds).
fn print_window_bgra(hwnd: HWND, visible: Rect) -> Option<(i32, i32, Vec<u8>)> {
    const PW_RENDERFULLCONTENT: u32 = 0x2;
    let mut wr = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut wr) }.ok()?;
    let (full_w, full_h) = (wr.right - wr.left, wr.bottom - wr.top);
    if full_w <= 0 || full_h <= 0 {
        return None;
    }
    let full = unsafe {
        let hdc_screen = GetDC(None);
        let hdc_mem = CreateCompatibleDC(Some(hdc_screen));
        let hbm = CreateCompatibleBitmap(hdc_screen, full_w, full_h);
        let old = SelectObject(hdc_mem, hbm.into());
        let printed = PrintWindow(hwnd, hdc_mem, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool();
        let bgra = printed.then(|| read_bitmap(hdc_mem, hbm, full_w, full_h));
        SelectObject(hdc_mem, old);
        let _ = DeleteObject(hbm.into());
        let _ = DeleteDC(hdc_mem);
        let _ = ReleaseDC(None, hdc_screen);
        bgra?
    };
    let ox = ((visible.x.round() as i32) - wr.left).clamp(0, full_w - 1);
    let oy = ((visible.y.round() as i32) - wr.top).clamp(0, full_h - 1);
    let w = (visible.width.round() as i32).clamp(1, full_w - ox);
    let h = (visible.height.round() as i32).clamp(1, full_h - oy);
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for row in oy..oy + h {
        let start = ((row * full_w + ox) * 4) as usize;
        out.extend_from_slice(&full[start..start + (w * 4) as usize]);
    }
    // A window that cannot render off-screen prints nothing but black; let the caller fall back.
    if out.chunks_exact(4).all(|px| px[0] == 0 && px[1] == 0 && px[2] == 0) {
        return None;
    }
    Some((w, h, out))
}

/// Visible, titled, uncloaked top-level windows; either the normal ones or only the minimized ones.
fn enumerate_windows(minimized: bool) -> Vec<TargetWindow> {
    struct Ctx {
        fg: HWND,
        minimized: bool,
        out: Vec<TargetWindow>,
    }
    let mut ctx = Ctx {
        fg: unsafe { GetForegroundWindow() },
        minimized,
        out: Vec::new(),
    };

    unsafe extern "system" fn enum_win(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = unsafe { &mut *(lparam.0 as *mut Ctx) };
        if let Some(win) = window_info(hwnd, ctx.fg, ctx.minimized) {
            ctx.out.push(win);
        }
        BOOL(1)
    }

    unsafe {
        let _ = EnumWindows(Some(enum_win), LPARAM(&mut ctx as *mut Ctx as isize));
    }
    let names = app_names(ctx.out.iter().map(|w| w.pid));
    for w in &mut ctx.out {
        if let Some(name) = names.get(&w.pid) {
            w.app_name = name.clone();
        }
    }
    ctx.out
}

fn window_info(hwnd: HWND, fg: HWND, minimized: bool) -> Option<TargetWindow> {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() != minimized {
            return None;
        }
    }
    let mut cloaked: u32 = 0;
    let _ = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            size_of::<u32>() as u32,
        )
    };
    if cloaked != 0 {
        return None;
    }

    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return None;
    }
    let mut buf = vec![0u16; (len + 1) as usize];
    let got = unsafe { GetWindowTextW(hwnd, &mut buf) };
    let title = String::from_utf16_lossy(&buf[..got.max(0) as usize]);

    let mut rect = RECT::default();
    if minimized {
        // Where it will reappear when restored.
        let mut placement = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        unsafe { GetWindowPlacement(hwnd, &mut placement) }.ok()?;
        rect = placement.rcNormalPosition;
    } else {
        let got_dwm = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                &mut rect as *mut RECT as *mut _,
                size_of::<RECT>() as u32,
            )
            .is_ok()
        };
        if !got_dwm {
            unsafe { GetWindowRect(hwnd, &mut rect) }.ok()?;
        }
    }
    let w = (rect.right - rect.left) as f64;
    let h = (rect.bottom - rect.top) as f64;
    if w < 64.0 || h < 64.0 {
        return None;
    }

    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let scale_factor = if dpi > 0 {
        (dpi as f64 / 96.0).max(1.0)
    } else {
        1.0
    };
    Some(TargetWindow {
        window_id: hwnd.0 as usize as u64,
        pid,
        // Replaced by the executable name when it can be read.
        app_name: title.clone(),
        title,
        bounds: Rect::new(rect.left as f64, rect.top as f64, w, h),
        scale_factor,
        is_focused: hwnd == fg,
        is_minimized: minimized,
    })
}

static APP_NAME_CACHE: Mutex<Option<HashMap<u32, String>>> = Mutex::new(None);

/// Executable name without `.exe` per process, e.g. `MyGame`. Window lists are read on every frame,
/// so names are cached; entries for processes that no longer own a window are dropped.
fn app_names(pids: impl Iterator<Item = u32>) -> HashMap<u32, String> {
    let mut guard = APP_NAME_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let cache = guard.get_or_insert_with(HashMap::new);
    let mut current = HashMap::new();
    for pid in pids {
        if current.contains_key(&pid) {
            continue;
        }
        let name = match cache.get(&pid) {
            Some(name) => Some(name.clone()),
            None => process_name(pid),
        };
        if let Some(name) = name {
            current.insert(pid, name);
        }
    }
    *cache = current.clone();
    current
}

fn app_name_for_pid(pid: u32) -> Option<String> {
    let mut guard = APP_NAME_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let cache = guard.get_or_insert_with(HashMap::new);
    if let Some(name) = cache.get(&pid) {
        return Some(name.clone());
    }
    let name = process_name(pid)?;
    cache.insert(pid, name.clone());
    Some(name)
}

fn process_name(pid: u32) -> Option<String> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(handle);
        ok.ok()?;
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        let file = path.rsplit(['\\', '/']).next().unwrap_or(&path);
        let stem = file.strip_suffix(".exe").or_else(|| file.strip_suffix(".EXE")).unwrap_or(file);
        (!stem.is_empty()).then(|| stem.to_string())
    }
}

/// Un-minimize a window without activating it, and keep the user's window in front of it.
fn restore_quietly(hwnd: HWND) -> Result<()> {
    let gone = || PlatformError::TargetNotFound(format!("window_id={} is gone", hwnd.0 as usize));
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return Err(gone());
        }
        let fg = GetForegroundWindow();
        // Async: a frozen game must not freeze the test run as well.
        let _ = ShowWindowAsync(hwnd, SW_SHOWNOACTIVATE);
        for _ in 0..75 {
            if !IsWindow(Some(hwnd)).as_bool() {
                return Err(gone());
            }
            if !IsIconic(hwnd).as_bool() {
                let fg_topmost = GetWindowLongPtrW(fg, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0;
                if !fg.is_invalid() && fg != hwnd && !fg_topmost {
                    let _ = SetWindowPos(
                        hwnd,
                        Some(fg),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                    );
                }
                return Ok(());
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
    Err(PlatformError::TargetNotFound(format!(
        "window_id={} is minimized and did not respond to being restored; restore it once by hand",
        hwnd.0 as usize
    )))
}

fn win_vk(key: &str) -> Option<u16> {
    let kl = key.to_ascii_lowercase();
    if kl.len() == 1 {
        let b = kl.as_bytes()[0];
        if b.is_ascii_lowercase() {
            return Some((b - b'a' + 0x41) as u16);
        }
        if b.is_ascii_digit() {
            return Some(b as u16);
        }
    }
    Some(match kl.as_str() {
        "backspace" => 0x08,
        "tab" => 0x09,
        "enter" | "return" => 0x0D,
        "shift" | "lshift" => 0xA0,
        "rshift" => 0xA1,
        "ctrl" | "control" | "lctrl" => 0xA2,
        "rctrl" => 0xA3,
        "alt" | "option" | "opt" => 0xA4,
        "ralt" => 0xA5,
        "esc" | "escape" => 0x1B,
        "space" | "spacebar" => 0x20,
        "pageup" | "pgup" => 0x21,
        "pagedown" | "pgdn" => 0x22,
        "end" => 0x23,
        "home" => 0x24,
        "left" => 0x25,
        "up" => 0x26,
        "right" => 0x27,
        "down" => 0x28,
        "insert" | "ins" => 0x2D,
        "delete" | "del" | "forwarddelete" => 0x2E,
        "capslock" => 0x14,
        "win" | "meta" | "super" | "cmd" | "command" | "lwin" => 0x5B,
        "rwin" => 0x5C,
        ";" => 0xBA, "=" | "equal" => 0xBB, "," => 0xBC, "-" | "minus" => 0xBD, "." => 0xBE,
        "/" => 0xBF, "`" | "grave" => 0xC0, "[" => 0xDB, "\\" => 0xDC, "]" => 0xDD, "'" => 0xDE,
        "f1" => 0x70, "f2" => 0x71, "f3" => 0x72, "f4" => 0x73, "f5" => 0x74, "f6" => 0x75,
        "f7" => 0x76, "f8" => 0x77, "f9" => 0x78, "f10" => 0x79, "f11" => 0x7A, "f12" => 0x7B,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_platform_initializes_with_wgc_manager() {
        let plat = WindowsPlatform::new();
        let caps = plat.capabilities();
        assert_eq!(caps.os, "windows");
        assert!(caps.supports_scancode_input);
        assert!(caps.supports_relative_mouse);
        assert!(caps.supports_background_input);
        assert!(!plat.wgc.is_hot_active());
        // Display enumeration should succeed even on headless CI runners.
        assert!(plat.list_displays().is_ok());
    }

    #[test]
    fn uipi_blocks_matches_windows_integrity_rules() {
        let medium = SelfPrivilege {
            integrity_rid: 0x2000,
            ui_access: false,
        };
        let high = SelfPrivilege {
            integrity_rid: SECURITY_MANDATORY_HIGH_RID,
            ui_access: false,
        };
        let ui_access = SelfPrivilege {
            integrity_rid: 0x2010,
            ui_access: true,
        };

        assert!(!uipi_blocks(medium, TargetIntegrity::Level(0x1000)));
        assert!(!uipi_blocks(medium, TargetIntegrity::Level(0x2000)));
        assert!(uipi_blocks(medium, TargetIntegrity::Level(SECURITY_MANDATORY_HIGH_RID)));
        assert!(uipi_blocks(medium, TargetIntegrity::AccessDenied));
        assert!(!uipi_blocks(medium, TargetIntegrity::Unknown));

        assert!(!uipi_blocks(high, TargetIntegrity::Level(0x2000)));
        assert!(!uipi_blocks(high, TargetIntegrity::Level(SECURITY_MANDATORY_HIGH_RID)));
        assert!(uipi_blocks(high, TargetIntegrity::Level(SECURITY_MANDATORY_SYSTEM_RID)));
        assert!(!uipi_blocks(high, TargetIntegrity::AccessDenied));

        assert!(!uipi_blocks(ui_access, TargetIntegrity::Level(SECURITY_MANDATORY_HIGH_RID)));
        assert!(uipi_blocks(ui_access, TargetIntegrity::Level(SECURITY_MANDATORY_SYSTEM_RID)));
        assert!(!uipi_blocks(ui_access, TargetIntegrity::AccessDenied));
    }

    #[test]
    fn self_privilege_reads_current_process_token() {
        let privs = self_privilege().expect("current process token integrity must be readable");
        assert!(privs.integrity_rid >= 0x1000, "{privs:?}");
        assert!(check_uipi_for_pid(std::process::id()).is_ok());
    }
}
