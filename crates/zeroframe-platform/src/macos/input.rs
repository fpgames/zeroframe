//! Low-latency macOS CoreGraphics HID input injector using public Apple frameworks:
//! 1. Sets `CGEventSourceSetLocalEventsSuppressionInterval(source, 0.0)` around
//!    `CGWarpMouseCursorPosition` to eliminate macOS's default 250 ms post-warp suppression delay.
//! 2. Uses critically damped spring interpolation for smooth cursor profiles and immediate warp
//!    for `CursorSpeed::Fast`.
//! 3. Uses configurable sub-millisecond (`250 µs` default) spacing for Unicode text injection.
//! 4. Supports relative mouse deltas (`kCGMouseEventDeltaX / Y`) and multi-key timed holds for games.

use std::ffi::c_void;
use std::thread;
use std::time::Duration;

use zeroframe_core::{CursorSpeed, MouseButton, Point, plan_cursor_path};

use crate::{PlatformError, Result};

type CGEventSourceRef = *mut c_void;
type CGEventRef = *mut c_void;

const K_CG_EVENT_SOURCE_STATE_HID_SYSTEM: i32 = 1;
const K_CG_HID_EVENT_TAP: u32 = 0;

// CGEventType values
const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;

// CGMouseButton values
const K_CG_MOUSE_BUTTON_LEFT: u32 = 0;
const K_CG_MOUSE_BUTTON_RIGHT: u32 = 1;
const K_CG_MOUSE_BUTTON_CENTER: u32 = 2;

// CGEventField values
const K_CG_MOUSE_EVENT_CLICK_STATE: u32 = 1;
const K_CG_MOUSE_EVENT_DELTA_X: u32 = 4;
const K_CG_MOUSE_EVENT_DELTA_Y: u32 = 5;
const K_CG_EVENT_SOURCE_USER_DATA: u32 = 42;

// CGScrollEventUnit
const K_CG_SCROLL_EVENT_UNIT_LINE: u32 = 1;

// CGEventFlags
const K_CG_EVENT_FLAG_MASK_SHIFT: u64 = 0x0002_0000;
const K_CG_EVENT_FLAG_MASK_CONTROL: u64 = 0x0004_0000;
const K_CG_EVENT_FLAG_MASK_ALTERNATE: u64 = 0x0008_0000;
const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;

const ZEROFRAME_USER_DATA_TAG: i64 = 0x5A45_524F_4652; // "ZEROFR"

#[repr(C)]
#[derive(Clone, Copy)]
struct CGPoint {
    x: f64,
    y: f64,
}

unsafe extern "C" {
    fn CGEventSourceCreate(state_id: i32) -> CGEventSourceRef;
    fn CGEventSourceGetLocalEventsSuppressionInterval(source: CGEventSourceRef) -> f64;
    fn CGEventSourceSetLocalEventsSuppressionInterval(source: CGEventSourceRef, seconds: f64);
    fn CGWarpMouseCursorPosition(new_cursor_position: CGPoint) -> i32;
    fn CGEventCreate(source: CGEventSourceRef) -> CGEventRef;
    fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
    fn CGEventCreateMouseEvent(
        source: CGEventSourceRef,
        mouse_type: u32,
        mouse_cursor_position: CGPoint,
        mouse_button: u32,
    ) -> CGEventRef;
    fn CGEventCreateKeyboardEvent(
        source: CGEventSourceRef,
        virtual_key: u16,
        key_down: bool,
    ) -> CGEventRef;
    fn CGEventKeyboardSetUnicodeString(
        event: CGEventRef,
        string_length: usize,
        unicode_string: *const u16,
    );
    fn CGEventCreateScrollWheelEvent2(
        source: CGEventSourceRef,
        units: u32,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
        wheel3: i32,
    ) -> CGEventRef;
    fn CGEventSetFlags(event: CGEventRef, flags: u64);
    fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
    fn CGEventPost(tap: u32, event: CGEventRef);
    fn CFRelease(cf: *const c_void);
}

struct ZeroSuppressionSource {
    src: CGEventSourceRef,
    prev_suppression: f64,
}

impl ZeroSuppressionSource {
    fn new() -> Result<Self> {
        let src = unsafe { CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM) };
        if src.is_null() {
            return Err(PlatformError::InputFailed("CGEventSourceCreate failed".into()));
        }
        let prev = unsafe { CGEventSourceGetLocalEventsSuppressionInterval(src) };
        unsafe { CGEventSourceSetLocalEventsSuppressionInterval(src, 0.0) };
        Ok(Self {
            src,
            prev_suppression: prev,
        })
    }

    fn warp(&self, p: Point) {
        unsafe {
            CGWarpMouseCursorPosition(CGPoint { x: p.x, y: p.y });
        }
    }

    fn post_mouse(&self, event_type: u32, p: Point, btn: u32, click_state: i64) {
        unsafe {
            let ev = CGEventCreateMouseEvent(self.src, event_type, CGPoint { x: p.x, y: p.y }, btn);
            if !ev.is_null() {
                CGEventSetIntegerValueField(ev, K_CG_EVENT_SOURCE_USER_DATA, ZEROFRAME_USER_DATA_TAG);
                if click_state > 0 {
                    CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_CLICK_STATE, click_state);
                }
                CGEventPost(K_CG_HID_EVENT_TAP, ev);
                CFRelease(ev);
            }
        }
    }
}

impl Drop for ZeroSuppressionSource {
    fn drop(&mut self) {
        unsafe {
            CGEventSourceSetLocalEventsSuppressionInterval(self.src, self.prev_suppression);
            CFRelease(self.src);
        }
    }
}

pub fn cursor_position() -> Result<Point> {
    unsafe {
        let ev = CGEventCreate(std::ptr::null_mut());
        if ev.is_null() {
            return Err(PlatformError::InputFailed("CGEventCreate failed".into()));
        }
        let pt = CGEventGetLocation(ev);
        CFRelease(ev);
        Ok(Point::new(pt.x, pt.y))
    }
}

fn move_mouse_with_source(src: &ZeroSuppressionSource, to: Point, speed: CursorSpeed) {
    let from = cursor_position().unwrap_or(to);
    let path = plan_cursor_path(from, to, speed);
    for (pt, dt) in path {
        src.warp(pt);
        src.post_mouse(K_CG_EVENT_MOUSE_MOVED, pt, K_CG_MOUSE_BUTTON_LEFT, 0);
        if !dt.is_zero() {
            thread::sleep(dt);
        }
    }
}

pub fn move_mouse(to: Point, speed: CursorSpeed) -> Result<()> {
    let src = ZeroSuppressionSource::new()?;
    move_mouse_with_source(&src, to, speed);
    Ok(())
}

pub fn move_mouse_relative(dx: f64, dy: f64, steps: u16) -> Result<()> {
    let steps = steps.max(1) as usize;
    let src = ZeroSuppressionSource::new()?;
    let mut cur = cursor_position().unwrap_or(Point::new(500.0, 500.0));
    let step_x = dx / steps as f64;
    let step_y = dy / steps as f64;
    let mut acc_x = 0.0;
    let mut acc_y = 0.0;

    for _ in 0..steps {
        acc_x += step_x;
        acc_y += step_y;
        let ix = acc_x.trunc() as i64;
        let iy = acc_y.trunc() as i64;
        acc_x -= ix as f64;
        acc_y -= iy as f64;
        cur.x += ix as f64;
        cur.y += iy as f64;
        src.warp(cur);
        unsafe {
            let ev = CGEventCreateMouseEvent(
                src.src,
                K_CG_EVENT_MOUSE_MOVED,
                CGPoint { x: cur.x, y: cur.y },
                K_CG_MOUSE_BUTTON_LEFT,
            );
            if !ev.is_null() {
                CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_DELTA_X, ix);
                CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_DELTA_Y, iy);
                CGEventSetIntegerValueField(ev, K_CG_EVENT_SOURCE_USER_DATA, ZEROFRAME_USER_DATA_TAG);
                CGEventPost(K_CG_HID_EVENT_TAP, ev);
                CFRelease(ev);
            }
        }
        if steps > 1 {
            thread::sleep(Duration::from_millis(8));
        }
    }
    Ok(())
}

fn restore_cursor_enabled() -> bool {
    if cfg!(test) {
        return false;
    }
    if let Ok(v) = std::env::var("ZEROFRAME_RESTORE_CURSOR")
        && matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        )
    {
        return false;
    }
    true
}

pub fn click(at: Point, button: MouseButton, count: u8, speed: CursorSpeed) -> Result<()> {
    let src = ZeroSuppressionSource::new()?;
    let saved = if restore_cursor_enabled() {
        cursor_position().ok()
    } else {
        None
    };
    if saved.is_some() {
        // Instant warp minimizes physical pointer displacement; the macOS AI virtual cursor
        // overlay shows the smooth glide and click ripple instead.
        src.warp(at);
        src.post_mouse(K_CG_EVENT_MOUSE_MOVED, at, K_CG_MOUSE_BUTTON_LEFT, 0);
        thread::sleep(Duration::from_millis(25));
    } else {
        move_mouse_with_source(&src, at, speed);
    }
    let (down_ty, up_ty, btn) = match button {
        MouseButton::Left => (
            K_CG_EVENT_LEFT_MOUSE_DOWN,
            K_CG_EVENT_LEFT_MOUSE_UP,
            K_CG_MOUSE_BUTTON_LEFT,
        ),
        MouseButton::Right => (
            K_CG_EVENT_RIGHT_MOUSE_DOWN,
            K_CG_EVENT_RIGHT_MOUSE_UP,
            K_CG_MOUSE_BUTTON_RIGHT,
        ),
        MouseButton::Middle => (
            K_CG_EVENT_OTHER_MOUSE_DOWN,
            K_CG_EVENT_OTHER_MOUSE_UP,
            K_CG_MOUSE_BUTTON_CENTER,
        ),
    };
    let n = count.max(1);
    for i in 1..=n {
        src.post_mouse(down_ty, at, btn, i as i64);
        thread::sleep(Duration::from_millis(24));
        src.post_mouse(up_ty, at, btn, i as i64);
        if i < n {
            thread::sleep(Duration::from_millis(25));
        }
    }
    if let Some(orig) = saved {
        thread::sleep(Duration::from_millis(16));
        src.warp(orig);
        src.post_mouse(K_CG_EVENT_MOUSE_MOVED, orig, K_CG_MOUSE_BUTTON_LEFT, 0);
    }
    Ok(())
}

pub fn drag(from: Point, to: Point, duration_ms: u64, speed: CursorSpeed) -> Result<()> {
    let src = ZeroSuppressionSource::new()?;
    let saved = if restore_cursor_enabled() {
        cursor_position().ok()
    } else {
        None
    };
    if saved.is_some() {
        src.warp(from);
        src.post_mouse(K_CG_EVENT_MOUSE_MOVED, from, K_CG_MOUSE_BUTTON_LEFT, 0);
        thread::sleep(Duration::from_millis(12));
    } else {
        move_mouse_with_source(&src, from, speed);
    }
    src.post_mouse(K_CG_EVENT_LEFT_MOUSE_DOWN, from, K_CG_MOUSE_BUTTON_LEFT, 1);
    let steps = ((duration_ms / 8) as usize).clamp(4, 120);
    let dt = Duration::from_millis((duration_ms / steps as u64).max(4));
    for i in 1..=steps {
        let t = i as f64 / steps as f64;
        let pt = Point::new(from.x + (to.x - from.x) * t, from.y + (to.y - from.y) * t);
        src.warp(pt);
        src.post_mouse(K_CG_EVENT_LEFT_MOUSE_DRAGGED, pt, K_CG_MOUSE_BUTTON_LEFT, 1);
        thread::sleep(dt);
    }
    src.post_mouse(K_CG_EVENT_LEFT_MOUSE_UP, to, K_CG_MOUSE_BUTTON_LEFT, 1);
    if let Some(orig) = saved {
        thread::sleep(Duration::from_millis(15));
        src.warp(orig);
        src.post_mouse(K_CG_EVENT_MOUSE_MOVED, orig, K_CG_MOUSE_BUTTON_LEFT, 0);
    }
    Ok(())
}

pub fn scroll(dx: i32, dy: i32, at: Option<Point>) -> Result<()> {
    let src = ZeroSuppressionSource::new()?;
    let saved = if at.is_some() && restore_cursor_enabled() {
        cursor_position().ok()
    } else {
        None
    };
    if let Some(p) = at {
        if saved.is_some() {
            src.warp(p);
            src.post_mouse(K_CG_EVENT_MOUSE_MOVED, p, K_CG_MOUSE_BUTTON_LEFT, 0);
            thread::sleep(Duration::from_millis(8));
        } else {
            move_mouse_with_source(&src, p, CursorSpeed::Fast);
        }
    }
    unsafe {
        let ev = CGEventCreateScrollWheelEvent2(
            src.src,
            K_CG_SCROLL_EVENT_UNIT_LINE,
            2,
            dy,
            dx,
            0,
        );
        if !ev.is_null() {
            CGEventSetIntegerValueField(ev, K_CG_EVENT_SOURCE_USER_DATA, ZEROFRAME_USER_DATA_TAG);
            CGEventPost(K_CG_HID_EVENT_TAP, ev);
            CFRelease(ev);
        }
    }
    if let Some(orig) = saved {
        thread::sleep(Duration::from_millis(10));
        src.warp(orig);
        src.post_mouse(K_CG_EVENT_MOUSE_MOVED, orig, K_CG_MOUSE_BUTTON_LEFT, 0);
    }
    Ok(())
}

pub fn type_text(text: &str, interval_us: u64) -> Result<()> {
    let src = ZeroSuppressionSource::new()?;
    let dt = Duration::from_micros(interval_us);
    for ch in text.chars() {
        let mut utf16 = [0u16; 2];
        let slice = ch.encode_utf16(&mut utf16);
        unsafe {
            let down = CGEventCreateKeyboardEvent(src.src, 0, true);
            if !down.is_null() {
                CGEventKeyboardSetUnicodeString(down, slice.len(), slice.as_ptr());
                CGEventSetIntegerValueField(down, K_CG_EVENT_SOURCE_USER_DATA, ZEROFRAME_USER_DATA_TAG);
                CGEventPost(K_CG_HID_EVENT_TAP, down);
                CFRelease(down);
            }
            let up = CGEventCreateKeyboardEvent(src.src, 0, false);
            if !up.is_null() {
                CGEventKeyboardSetUnicodeString(up, slice.len(), slice.as_ptr());
                CGEventSetIntegerValueField(up, K_CG_EVENT_SOURCE_USER_DATA, ZEROFRAME_USER_DATA_TAG);
                CGEventPost(K_CG_HID_EVENT_TAP, up);
                CFRelease(up);
            }
        }
        if !dt.is_zero() {
            thread::sleep(dt);
        }
    }
    Ok(())
}

pub fn key_event(key: &str, is_down: bool) -> Result<()> {
    let src = ZeroSuppressionSource::new()?;
    let vk = mac_keycode(key).ok_or_else(|| PlatformError::InputFailed(format!("unknown key `{key}`")))?;
    unsafe {
        let ev = CGEventCreateKeyboardEvent(src.src, vk, is_down);
        if !ev.is_null() {
            CGEventSetIntegerValueField(ev, K_CG_EVENT_SOURCE_USER_DATA, ZEROFRAME_USER_DATA_TAG);
            CGEventPost(K_CG_HID_EVENT_TAP, ev);
            CFRelease(ev);
        }
    }
    Ok(())
}

pub fn press_keys(keys: &[String], hold_ms: u64) -> Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let src = ZeroSuppressionSource::new()?;
    let mut flags = 0u64;
    let mut mod_codes = Vec::new();
    let mut main_codes = Vec::new();
    for k in keys {
        let kl = k.to_ascii_lowercase();
        let flag = modifier_flag(&kl);
        let code = mac_keycode(&kl)
            .ok_or_else(|| PlatformError::InputFailed(format!("unknown key `{k}`")))?;
        if flag != 0 {
            flags |= flag;
            mod_codes.push(code);
        } else {
            main_codes.push(code);
        }
    }
    // Always press modifiers first, then regular keys; release in reverse order so chords
    // like `hold w+shift 1500` or `press ctrl+shift+r` consistently register modifiers.
    let mut ordered = Vec::with_capacity(mod_codes.len() + main_codes.len());
    ordered.extend(mod_codes);
    ordered.extend(main_codes);

    for &code in &ordered {
        unsafe {
            let ev = CGEventCreateKeyboardEvent(src.src, code, true);
            if !ev.is_null() {
                if flags != 0 {
                    CGEventSetFlags(ev, flags);
                }
                CGEventSetIntegerValueField(ev, K_CG_EVENT_SOURCE_USER_DATA, ZEROFRAME_USER_DATA_TAG);
                CGEventPost(K_CG_HID_EVENT_TAP, ev);
                CFRelease(ev);
            }
        }
    }

    let hold = Duration::from_millis(hold_ms.max(12));
    thread::sleep(hold);

    for &code in ordered.iter().rev() {
        unsafe {
            let ev = CGEventCreateKeyboardEvent(src.src, code, false);
            if !ev.is_null() {
                CGEventSetIntegerValueField(ev, K_CG_EVENT_SOURCE_USER_DATA, ZEROFRAME_USER_DATA_TAG);
                CGEventPost(K_CG_HID_EVENT_TAP, ev);
                CFRelease(ev);
            }
        }
    }
    Ok(())
}

pub(super) fn modifier_flag(key: &str) -> u64 {
    match key {
        "shift" | "lshift" | "rshift" => K_CG_EVENT_FLAG_MASK_SHIFT,
        "ctrl" | "control" | "lctrl" | "rctrl" => K_CG_EVENT_FLAG_MASK_CONTROL,
        "alt" | "option" | "opt" | "ralt" => K_CG_EVENT_FLAG_MASK_ALTERNATE,
        "cmd" | "command" | "meta" | "super" | "win" => K_CG_EVENT_FLAG_MASK_COMMAND,
        _ => 0,
    }
}

/// US ANSI virtual keycodes (hardware scancode level — works directly with Unity/Unreal/Metal games).
pub(super) fn mac_keycode(key: &str) -> Option<u16> {
    Some(match key.to_ascii_lowercase().as_str() {
        "a" => 0x00, "s" => 0x01, "d" => 0x02, "f" => 0x03, "h" => 0x04, "g" => 0x05,
        "z" => 0x06, "x" => 0x07, "c" => 0x08, "v" => 0x09, "b" => 0x0B, "q" => 0x0C,
        "w" => 0x0D, "e" => 0x0E, "r" => 0x0F, "y" => 0x10, "t" => 0x11,
        "1" => 0x12, "2" => 0x13, "3" => 0x14, "4" => 0x15, "6" => 0x16, "5" => 0x17,
        "=" | "equal" => 0x18, "9" => 0x19, "7" => 0x1A, "-" | "minus" => 0x1B,
        "8" => 0x1C, "0" => 0x1D, "]" => 0x1E, "o" => 0x1F, "u" => 0x20, "[" => 0x21,
        "i" => 0x22, "p" => 0x23, "enter" | "return" => 0x24, "l" => 0x25, "j" => 0x26,
        "'" => 0x27, "k" => 0x28, ";" => 0x29, "\\" => 0x2A, "," => 0x2B, "/" => 0x2C,
        "n" => 0x2D, "m" => 0x2E, "." => 0x2F, "tab" => 0x30, "space" | "spacebar" => 0x31,
        "`" | "grave" => 0x32, "backspace" | "delete" => 0x33, "esc" | "escape" => 0x35,
        "cmd" | "command" | "meta" | "super" | "win" => 0x37,
        "shift" | "lshift" => 0x38, "capslock" => 0x39,
        "alt" | "option" | "opt" => 0x3A, "ctrl" | "control" | "lctrl" => 0x3B,
        "rshift" => 0x3C, "ralt" => 0x3D, "rctrl" => 0x3E,
        "f1" => 0x7A, "f2" => 0x78, "f3" => 0x63, "f4" => 0x76, "f5" => 0x60, "f6" => 0x61,
        "f7" => 0x62, "f8" => 0x64, "f9" => 0x65, "f10" => 0x6D, "f11" => 0x67, "f12" => 0x6F,
        "home" => 0x73, "pageup" | "pgup" => 0x74, "forwarddelete" | "del" => 0x75,
        "end" => 0x77, "pagedown" | "pgdn" => 0x79,
        "left" => 0x7B, "right" => 0x7C, "down" => 0x7D, "up" => 0x7E,
        _ => return None,
    })
}
