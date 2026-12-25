//! Native Win32 AI Virtual Cursor Overlay (`WDA_EXCLUDEFROMCAPTURE`, click-through, non-activating).
//!
//! Renders a lightweight 96x96 premultiplied-ARGB floating sprite directly over the desktop via
//! `UpdateLayeredWindow`:
//! - Invisible to screen capture (`SetWindowDisplayAffinity(..., WDA_EXCLUDEFROMCAPTURE)`) so vision
//!   models and 256x160 luma diffing never see it.
//! - Invisible to hit-testing (`WS_EX_TRANSPARENT` + `HTTRANSPARENT`), focus (`WS_EX_NOACTIVATE`),
//!   Alt-Tab/taskbar (`WS_EX_TOOLWINDOW`), and `zeroframe windows` (empty title).
//! - Smoothly glides between AI actions with a luminous click ripple, then fades out and sleeps at
//!   0% CPU when idle.

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::sync::{Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HBITMAP,
    HDC, HGDIOBJ, ReleaseDC, SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, HTTRANSPARENT, MSG,
    PM_REMOVE, PeekMessageW, RegisterClassExW, SW_HIDE, SW_SHOWNOACTIVATE,
    SetWindowDisplayAffinity, ShowWindow, TranslateMessage, ULW_ALPHA, UpdateLayeredWindow,
    WDA_EXCLUDEFROMCAPTURE, WM_NCHITTEST, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::PCWSTR;
use zeroframe_core::Point;

const SPRITE_SIZE: i32 = 96;
const HOTSPOT: i32 = 48;
const GLIDE_MS: f32 = 160.0;
const RIPPLE_MS: f32 = 380.0;
const IDLE_HOLD_MS: f32 = 2000.0;
const IDLE_FADE_MS: f32 = 550.0;

#[derive(Clone, Copy)]
enum Cmd {
    Move(Point),
    Click(Point),
    Shutdown,
}

/// Handle to the lazily-spawned Win32 floating AI cursor overlay.
#[derive(Default)]
pub struct CursorOverlay {
    inner: Mutex<Option<(mpsc::Sender<Cmd>, JoinHandle<()>)>>,
}

impl CursorOverlay {
    pub fn move_to(&self, at: Point) {
        self.send(Cmd::Move(at));
    }

    pub fn click_at(&self, at: Point) {
        self.send(Cmd::Click(at));
    }

    fn send(&self, cmd: Cmd) {
        if !is_enabled() {
            return;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        if let Some((tx, _)) = guard.as_ref()
            && tx.send(cmd).is_ok()
        {
            return;
        }
        // Only respawn if this wasn't Shutdown.
        if matches!(cmd, Cmd::Shutdown) {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let _ = tx.send(cmd);
        let handle = thread::spawn(move || overlay_thread(rx));
        *guard = Some((tx, handle));
    }
}

impl Drop for CursorOverlay {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.inner.lock()
            && let Some((tx, handle)) = guard.take()
        {
            let _ = tx.send(Cmd::Shutdown);
            let _ = handle.join();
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

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCHITTEST {
        return LRESULT(HTTRANSPARENT as isize);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

struct LayeredSurface {
    hwnd: HWND,
    mem_dc: HDC,
    bitmap: HBITMAP,
    old_obj: HGDIOBJ,
    bits: *mut u32,
}

impl LayeredSurface {
    fn create() -> Option<Self> {
        super::ensure_dpi_aware();
        let class_name: Vec<u16> = "ZeroFrameCursorOverlayClass\0".encode_utf16().collect();
        let hmodule = unsafe { GetModuleHandleW(None) }.ok()?;
        let hinstance = HINSTANCE(hmodule.0);

        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance,
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassExW(&wc);
        }

        // Empty window title so `zeroframe windows` and Alt-Tab never list it.
        let empty: [u16; 1] = [0];
        let ex_style = WS_EX_LAYERED
            | WS_EX_TRANSPARENT
            | WS_EX_TOPMOST
            | WS_EX_TOOLWINDOW
            | WS_EX_NOACTIVATE;
        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                PCWSTR(class_name.as_ptr()),
                PCWSTR(empty.as_ptr()),
                WS_POPUP,
                -SPRITE_SIZE,
                -SPRITE_SIZE,
                SPRITE_SIZE,
                SPRITE_SIZE,
                None,
                None,
                Some(hinstance),
                None,
            )
        }
        .ok()?;

        // Hide from WGC & GDI screen capture so ZeroFrame's vision pipeline never sees it.
        unsafe {
            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        }

        let screen_dc = unsafe { GetDC(None) };
        let mem_dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };
        if mem_dc.is_invalid() {
            unsafe {
                let _ = ReleaseDC(None, screen_dc);
                let _ = DestroyWindow(hwnd);
            }
            return None;
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: SPRITE_SIZE,
                biHeight: -SPRITE_SIZE, // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = ptr::null_mut();
        let bitmap = unsafe {
            CreateDIBSection(
                Some(screen_dc),
                &bmi,
                DIB_RGB_COLORS,
                &mut bits,
                None,
                0,
            )
        };
        unsafe {
            let _ = ReleaseDC(None, screen_dc);
        }
        let Ok(bitmap) = bitmap else {
            unsafe {
                let _ = DeleteDC(mem_dc);
                let _ = DestroyWindow(hwnd);
            }
            return None;
        };
        if bits.is_null() {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(bitmap.0));
                let _ = DeleteDC(mem_dc);
                let _ = DestroyWindow(hwnd);
            }
            return None;
        }
        let old_obj = unsafe { SelectObject(mem_dc, HGDIOBJ(bitmap.0)) };

        Some(Self {
            hwnd,
            mem_dc,
            bitmap,
            old_obj,
            bits: bits.cast::<u32>(),
        })
    }

    fn present(&mut self, pos: Point, ripple_t: Option<f32>, opacity: f32) {
        let pixels = unsafe {
            std::slice::from_raw_parts_mut(self.bits, (SPRITE_SIZE * SPRITE_SIZE) as usize)
        };
        render_cursor_sprite(pixels, SPRITE_SIZE as usize, ripple_t, opacity);

        let dst = POINT {
            x: pos.x.round() as i32 - HOTSPOT,
            y: pos.y.round() as i32 - HOTSPOT,
        };
        let size = SIZE {
            cx: SPRITE_SIZE,
            cy: SPRITE_SIZE,
        };
        let src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };

        unsafe {
            let _ = UpdateLayeredWindow(
                self.hwnd,
                None,
                Some(&dst),
                Some(&size),
                Some(self.mem_dc),
                Some(&src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
        }
    }

    fn hide(&self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }
}

impl Drop for LayeredSurface {
    fn drop(&mut self) {
        unsafe {
            let _ = SelectObject(self.mem_dc, self.old_obj);
            let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
            let _ = DeleteDC(self.mem_dc);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

fn pump_messages() {
    let mut msg = MSG::default();
    unsafe {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn overlay_thread(rx: mpsc::Receiver<Cmd>) {
    let Some(mut surface) = LayeredSurface::create() else {
        return;
    };

    let mut visible = false;
    let mut from_pos = Point::new(0.0, 0.0);
    let mut target_pos = Point::new(0.0, 0.0);
    let mut move_start = Instant::now();
    let mut click_start: Option<Instant> = None;
    let mut last_activity = Instant::now();

    loop {
        let cmd = if !visible {
            match rx.recv() {
                Ok(c) => Some(c),
                Err(_) => break,
            }
        } else {
            match rx.recv_timeout(Duration::from_millis(16)) {
                Ok(c) => Some(c),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        };

        let mut pending = cmd;
        while let Some(c) = pending {
            let now = Instant::now();
            match c {
                Cmd::Shutdown => return,
                Cmd::Move(pt) => {
                    from_pos = if visible {
                        lerp_point(from_pos, target_pos, glide_progress(move_start, now))
                    } else {
                        pt
                    };
                    target_pos = pt;
                    move_start = now;
                    last_activity = now;
                    visible = true;
                }
                Cmd::Click(pt) => {
                    from_pos = if visible {
                        lerp_point(from_pos, target_pos, glide_progress(move_start, now))
                    } else {
                        pt
                    };
                    target_pos = pt;
                    move_start = now;
                    click_start = Some(now);
                    last_activity = now;
                    visible = true;
                }
            }
            pending = rx.try_recv().ok();
        }

        pump_messages();
        if !visible {
            continue;
        }

        let now = Instant::now();
        let idle_ms = now.duration_since(last_activity).as_secs_f32() * 1000.0;
        if idle_ms >= IDLE_HOLD_MS + IDLE_FADE_MS {
            surface.hide();
            visible = false;
            click_start = None;
            continue;
        }

        let opacity = if idle_ms > IDLE_HOLD_MS {
            (1.0 - (idle_ms - IDLE_HOLD_MS) / IDLE_FADE_MS).clamp(0.0, 1.0)
        } else {
            1.0
        };

        let g = glide_progress(move_start, now);
        let cur = lerp_point(from_pos, target_pos, g);

        let ripple_t = click_start.and_then(|t0| {
            let ms = now.duration_since(t0).as_secs_f32() * 1000.0;
            if ms < RIPPLE_MS {
                Some(ms / RIPPLE_MS)
            } else {
                click_start = None;
                None
            }
        });

        surface.present(cur, ripple_t, opacity);
    }
}

fn glide_progress(start: Instant, now: Instant) -> f32 {
    let t = ((now.duration_since(start).as_secs_f32() * 1000.0) / GLIDE_MS).clamp(0.0, 1.0);
    // Smooth cubic ease-out.
    1.0 - (1.0 - t).powi(3)
}

fn lerp_point(a: Point, b: Point, t: f32) -> Point {
    let t = t as f64;
    Point::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t)
}

/// Draw an anti-aliased AI pointer (electric cyan with dark rim) centered at `(HOTSPOT, HOTSPOT)`
/// plus an optional expanding click ripple into a premultiplied-alpha BGRA buffer.
fn render_cursor_sprite(buf: &mut [u32], size: usize, ripple_t: Option<f32>, opacity: f32) {
    buf.fill(0);
    let cx = HOTSPOT as f32;
    let cy = HOTSPOT as f32;

    // 1. Expanding click ripple ring centered on the exact click hotspot.
    if let Some(t) = ripple_t {
        let ease = 1.0 - (1.0 - t).powi(2);
        let radius = 5.0 + ease * 36.0;
        let thickness = 3.0 * (1.0 - t * 0.45);
        let ring_alpha = (1.0 - t).powf(1.4) * 0.85 * opacity;
        let glow_alpha = (1.0 - t).powf(1.8) * 0.22 * opacity;

        for y in 0..size {
            let dy = y as f32 - cy;
            for x in 0..size {
                let dx = x as f32 - cx;
                let dist = (dx * dx + dy * dy).sqrt();
                let ring_d = (dist - radius).abs();
                let a = if ring_d < thickness {
                    let edge = (1.0 - (ring_d / thickness)).clamp(0.0, 1.0);
                    ring_alpha * edge
                } else if dist < radius {
                    glow_alpha * (dist / radius.max(1.0))
                } else {
                    0.0
                };
                if a > 0.004 {
                    blend_over(&mut buf[y * size + x], 0, 229, 255, a);
                }
            }
        }
    }

    // 2. Subtle hotspot glow dot right under the cursor tip.
    for y in (HOTSPOT - 8)..=(HOTSPOT + 8) {
        let dy = y as f32 - cy;
        for x in (HOTSPOT - 8)..=(HOTSPOT + 8) {
            let dx = x as f32 - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist < 6.5 {
                let a = (1.0 - dist / 6.5) * 0.35 * opacity;
                blend_over(&mut buf[y as usize * size + x as usize], 0, 229, 255, a);
            }
        }
    }

    // 3. Anti-aliased sleek pointer polygon whose tip sits at (cx, cy).
    // Two triangles forming a classic sharp pointer with indented notch:
    //   Tip:   (0, 0)
    //   Left:  (0, 24)
    //   Notch: (6.5, 18.5)
    //   Right: (17.5, 16.5)
    let p_tip = (cx, cy);
    let p_left = (cx + 1.0, cy + 24.5);
    let p_notch = (cx + 7.2, cy + 18.2);
    let p_right = (cx + 18.0, cy + 16.8);

    let min_x = (HOTSPOT - 4).max(0) as usize;
    let max_x = (HOTSPOT + 24).min(size as i32 - 1) as usize;
    let min_y = (HOTSPOT - 4).max(0) as usize;
    let max_y = (HOTSPOT + 30).min(size as i32 - 1) as usize;

    for y in min_y..=max_y {
        let py = y as f32 + 0.5;
        for x in min_x..=max_x {
            let px = x as f32 + 0.5;
            let d1 = sd_triangle((px, py), p_tip, p_left, p_notch);
            let d2 = sd_triangle((px, py), p_tip, p_notch, p_right);
            let d = d1.min(d2);

            // Soft drop shadow slightly offset down-right.
            let ds1 = sd_triangle((px - 1.5, py - 2.0), p_tip, p_left, p_notch);
            let ds2 = sd_triangle((px - 1.5, py - 2.0), p_tip, p_notch, p_right);
            let ds = ds1.min(ds2);
            if ds < 3.0 {
                let sa = ((3.0 - ds) / 3.0).clamp(0.0, 1.0) * 0.32 * opacity;
                blend_over(&mut buf[y * size + x], 8, 12, 24, sa);
            }

            if d < 2.4 {
                if d <= -1.2 {
                    // Inner electric-cyan fill
                    blend_over(&mut buf[y * size + x], 0, 229, 255, 0.96 * opacity);
                } else if d <= 0.6 {
                    // Crisp white inner rim transitioning into cyan
                    let t = ((d + 1.2) / 1.8).clamp(0.0, 1.0);
                    let r = (245.0 * t) as u8;
                    let g = (229.0 + (252.0 - 229.0) * t) as u8;
                    let b = 255u8;
                    blend_over(&mut buf[y * size + x], r, g, b, 0.98 * opacity);
                } else {
                    // Dark slate outer stroke with smooth AA falloff
                    let edge = (1.0 - ((d - 0.6) / 1.8)).clamp(0.0, 1.0);
                    blend_over(&mut buf[y * size + x], 15, 23, 42, edge * 0.95 * opacity);
                }
            }
        }
    }
}

/// Signed distance to triangle (negative inside, positive outside).
fn sd_triangle(p: (f32, f32), a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> f32 {
    let d_ab = dist_to_segment(p, a, b);
    let d_bc = dist_to_segment(p, b, c);
    let d_ca = dist_to_segment(p, c, a);
    let dist = d_ab.min(d_bc).min(d_ca);

    let s1 = cross(p, a, b);
    let s2 = cross(p, b, c);
    let s3 = cross(p, c, a);
    let has_neg = s1 < 0.0 || s2 < 0.0 || s3 < 0.0;
    let has_pos = s1 > 0.0 || s2 > 0.0 || s3 > 0.0;
    if !(has_neg && has_pos) { -dist } else { dist }
}

fn cross(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    (p.0 - b.0) * (a.1 - b.1) - (a.0 - b.0) * (p.1 - b.1)
}

fn dist_to_segment(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let abx = b.0 - a.0;
    let aby = b.1 - a.1;
    let len2 = abx * abx + aby * aby;
    if len2 <= 1e-6 {
        return ((p.0 - a.0).powi(2) + (p.1 - a.1).powi(2)).sqrt();
    }
    let t = (((p.0 - a.0) * abx + (p.1 - a.1) * aby) / len2).clamp(0.0, 1.0);
    let px = a.0 + abx * t;
    let py = a.1 + aby * t;
    ((p.0 - px).powi(2) + (p.1 - py).powi(2)).sqrt()
}

/// Premultiplied-alpha Porter-Duff `source-over` into a `0xAARRGGBB` little-endian BGRA pixel.
fn blend_over(dst: &mut u32, r: u8, g: u8, b: u8, alpha: f32) {
    let sa = alpha.clamp(0.0, 1.0);
    if sa <= 0.001 {
        return;
    }
    let cur = *dst;
    let da = ((cur >> 24) & 0xFF) as f32 / 255.0;
    let dr = ((cur >> 16) & 0xFF) as f32 / 255.0;
    let dg = ((cur >> 8) & 0xFF) as f32 / 255.0;
    let db = (cur & 0xFF) as f32 / 255.0;

    let inv = 1.0 - sa;
    let oa = sa + da * inv;
    let or = (r as f32 / 255.0) * sa + dr * inv;
    let og = (g as f32 / 255.0) * sa + dg * inv;
    let ob = (b as f32 / 255.0) * sa + db * inv;

    let a8 = (oa.clamp(0.0, 1.0) * 255.0).round() as u32;
    let r8 = (or.clamp(0.0, 1.0) * 255.0).round() as u32;
    let g8 = (og.clamp(0.0, 1.0) * 255.0).round() as u32;
    let b8 = (ob.clamp(0.0, 1.0) * 255.0).round() as u32;
    *dst = (a8 << 24) | (r8 << 16) | (g8 << 8) | b8;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_sprite_draws_opaque_pointer_and_click_ripple() {
        let mut buf = vec![0u32; (SPRITE_SIZE * SPRITE_SIZE) as usize];
        render_cursor_sprite(&mut buf, SPRITE_SIZE as usize, Some(0.35), 1.0);
        // Inside the arrow body below the hotspot must be visibly non-transparent.
        let body = buf[(HOTSPOT as usize + 10) * SPRITE_SIZE as usize + (HOTSPOT as usize + 5)];
        assert!((body >> 24) > 200, "arrow interior should be opaque: {body:#010x}");
        // Far corner should stay completely transparent.
        assert_eq!(buf[0], 0);
    }
}
