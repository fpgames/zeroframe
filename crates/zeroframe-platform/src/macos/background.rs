//! Background input for macOS. See `background.m` for how events reach a window without touching the
//! real cursor, keyboard focus or frontmost app.

use std::collections::{HashMap, HashSet};
use std::thread;
use std::time::Duration;

use zeroframe_core::{BackgroundInput, MouseButton, Point, TargetWindow};

use super::input::{mac_keycode, modifier_flag};
use crate::{PlatformError, Result};

unsafe extern "C" {
    fn zf_bg_believes_active(pid: u32) -> i32;
    fn zf_bg_set_active(pid: u32, window_id: u32, active: i32) -> i32;
    fn zf_bg_mouse(
        pid: u32,
        window_id: u32,
        ns_event_type: u32,
        x: f64,
        y: f64,
        click_count: i32,
        dx: i32,
        dy: i32,
        flags: u64,
    ) -> i32;
    fn zf_bg_scroll(
        pid: u32,
        window_id: u32,
        x: f64,
        y: f64,
        dx: i32,
        dy: i32,
        flags: u64,
    ) -> i32;
    fn zf_bg_key(pid: u32, keycode: u16, down: i32, flags: u64) -> i32;
    fn zf_bg_text(pid: u32, utf16: *const u16, len: usize) -> i32;
}

// NSEventType values
const LEFT_DOWN: u32 = 1;
const LEFT_UP: u32 = 2;
const RIGHT_DOWN: u32 = 3;
const RIGHT_UP: u32 = 4;
const MOVED: u32 = 5;
const LEFT_DRAGGED: u32 = 6;
const OTHER_DOWN: u32 = 25;
const OTHER_UP: u32 = 26;

/// Far outside any window: makes the window accept later clicks without hitting anything in it.
const NOWHERE: f64 = -5000.0;

#[derive(Default)]
pub struct BackgroundState {
    /// Window that last received the priming click, as `(pid, window_id)`.
    primed: Option<(u32, u32)>,
    /// Apps we told they are active, with the window used, so they can be told otherwise on exit.
    activated: HashMap<u32, u32>,
    /// Keys currently held down, per app.
    held: HashSet<(u32, String)>,
    /// Virtual cursor position per window, in window points.
    cursor: HashMap<u32, Point>,
}

struct Target {
    pid: u32,
    window: u32,
    width: f64,
    height: f64,
}

impl Target {
    fn point(&self, fraction: Point) -> Point {
        // Stay inside the frame: a click exactly on the right/bottom edge belongs to nobody.
        Point::new(
            (fraction.x * self.width).clamp(0.0, (self.width - 1.0).max(0.0)),
            (fraction.y * self.height).clamp(0.0, (self.height - 1.0).max(0.0)),
        )
    }
}

fn sent(rc: i32) -> Result<()> {
    if rc == 1 {
        Ok(())
    } else {
        Err(PlatformError::InputFailed("could not create a window event".into()))
    }
}

fn sleep_ms(ms: u64) {
    thread::sleep(Duration::from_millis(ms));
}

impl BackgroundState {
    pub fn send(&mut self, win: &TargetWindow, input: BackgroundInput) -> Result<()> {
        let t = Target {
            pid: win.pid,
            window: win.window_id as u32,
            width: win.bounds.width,
            height: win.bounds.height,
        };
        self.prepare(&t)?;
        match input {
            BackgroundInput::Move { at } => {
                let p = t.point(at);
                self.mouse(&t, MOVED, p, 0, 0, 0)
            }
            BackgroundInput::MoveRelative { dx, dy, steps } => self.move_relative(&t, dx, dy, steps),
            BackgroundInput::Click { at, button, count } => self.click(&t, t.point(at), button, count),
            BackgroundInput::Drag { from, to, duration_ms } => {
                self.drag(&t, t.point(from), t.point(to), duration_ms)
            }
            BackgroundInput::Scroll { dx, dy, at } => {
                let p = match at {
                    Some(f) => t.point(f),
                    None => self.cursor_in(&t),
                };
                self.mouse(&t, MOVED, p, 0, 0, 0)?;
                sent(unsafe {
                    zf_bg_scroll(t.pid, t.window, p.x, p.y, dx, dy, self.flags(t.pid))
                })
            }
            BackgroundInput::Text { text, interval_us } => type_text(&t, &text, interval_us),
            BackgroundInput::KeyDown { key } => self.key(&t, &key, true),
            BackgroundInput::KeyUp { key } => self.key(&t, &key, false),
            BackgroundInput::Keys { keys, hold_ms } => self.chord(&t, &keys, hold_ms),
        }
    }

    /// Make sure the game believes it is active and its window accepts clicks. The user may have
    /// clicked into the game and left again since the last action, so this is checked every time.
    fn prepare(&mut self, t: &Target) -> Result<()> {
        let active = unsafe { zf_bg_believes_active(t.pid) };
        let known = self.primed == Some((t.pid, t.window));
        if active == 1 && known || active < 0 && known {
            return Ok(());
        }
        if active != 1 {
            sent(unsafe { zf_bg_set_active(t.pid, t.window, 1) })?;
            self.activated.insert(t.pid, t.window);
            for _ in 0..15 {
                sleep_ms(20);
                if unsafe { zf_bg_believes_active(t.pid) } == 1 {
                    break;
                }
            }
        }
        // AppKit uses the first click on a non-key window only to make it key. Spend that click where
        // it cannot hit anything, and let AppKit finish with it before real input follows.
        for ty in [LEFT_DOWN, LEFT_UP] {
            sent(unsafe { zf_bg_mouse(t.pid, t.window, ty, NOWHERE, NOWHERE, 1, 0, 0, 0) })?;
            sleep_ms(80);
        }
        self.primed = Some((t.pid, t.window));
        Ok(())
    }

    fn cursor_in(&self, t: &Target) -> Point {
        self.cursor
            .get(&t.window)
            .copied()
            .unwrap_or(Point::new(t.width * 0.5, t.height * 0.5))
    }

    fn mouse(&mut self, t: &Target, ty: u32, p: Point, count: i32, dx: i32, dy: i32) -> Result<()> {
        self.cursor.insert(t.window, p);
        let flags = self.flags(t.pid);
        sent(unsafe { zf_bg_mouse(t.pid, t.window, ty, p.x, p.y, count, dx, dy, flags) })
    }

    fn move_relative(&mut self, t: &Target, dx: f64, dy: f64, steps: u16) -> Result<()> {
        let steps = steps.max(1);
        let mut p = self.cursor_in(t);
        let (mut sent_x, mut sent_y) = (0i32, 0i32);
        for i in 1..=steps {
            let k = i as f64 / steps as f64;
            let ix = (dx * k).round() as i32 - sent_x;
            let iy = (dy * k).round() as i32 - sent_y;
            sent_x += ix;
            sent_y += iy;
            p.x = (p.x + ix as f64).clamp(0.0, (t.width - 1.0).max(0.0));
            p.y = (p.y + iy as f64).clamp(0.0, (t.height - 1.0).max(0.0));
            self.mouse(t, MOVED, p, 0, ix, iy)?;
            if steps > 1 {
                sleep_ms(8);
            }
        }
        Ok(())
    }

    fn click(&mut self, t: &Target, p: Point, button: MouseButton, count: u8) -> Result<()> {
        let (down, up) = match button {
            MouseButton::Left => (LEFT_DOWN, LEFT_UP),
            MouseButton::Right => (RIGHT_DOWN, RIGHT_UP),
            MouseButton::Middle => (OTHER_DOWN, OTHER_UP),
        };
        self.mouse(t, MOVED, p, 0, 0, 0)?;
        let n = count.max(1) as i32;
        for i in 1..=n {
            self.mouse(t, down, p, i, 0, 0)?;
            sleep_ms(16);
            self.mouse(t, up, p, i, 0, 0)?;
            if i < n {
                sleep_ms(25);
            }
        }
        Ok(())
    }

    fn drag(&mut self, t: &Target, from: Point, to: Point, duration_ms: u64) -> Result<()> {
        self.mouse(t, MOVED, from, 0, 0, 0)?;
        self.mouse(t, LEFT_DOWN, from, 1, 0, 0)?;
        let steps = (duration_ms / 8).clamp(4, 120);
        let pause = (duration_ms / steps).max(4);
        let mut prev = from;
        for i in 1..=steps {
            let k = i as f64 / steps as f64;
            let p = Point::new(from.x + (to.x - from.x) * k, from.y + (to.y - from.y) * k);
            let dx = p.x.round() as i32 - prev.x.round() as i32;
            let dy = p.y.round() as i32 - prev.y.round() as i32;
            self.mouse(t, LEFT_DRAGGED, p, 1, dx, dy)?;
            prev = p;
            sleep_ms(pause);
        }
        self.mouse(t, LEFT_UP, to, 1, 0, 0)
    }

    fn flags(&self, pid: u32) -> u64 {
        self.held
            .iter()
            .filter(|(p, _)| *p == pid)
            .fold(0, |f, (_, k)| f | modifier_flag(k) | device_modifier_bit(k))
    }

    fn key(&mut self, t: &Target, key: &str, down: bool) -> Result<()> {
        let key = key.to_ascii_lowercase();
        let code = mac_keycode(&key)
            .ok_or_else(|| PlatformError::InputFailed(format!("unknown key `{key}`")))?;
        let entry = (t.pid, key);
        if down {
            self.held.insert(entry);
        } else {
            self.held.remove(&entry);
        }
        sent(unsafe { zf_bg_key(t.pid, code, down as i32, self.flags(t.pid)) })
    }

    fn chord(&mut self, t: &Target, keys: &[String], hold_ms: u64) -> Result<()> {
        if let Some(bad) = keys.iter().find(|k| mac_keycode(k).is_none()) {
            return Err(PlatformError::InputFailed(format!("unknown key `{bad}`")));
        }
        // Modifiers go down first and come up last, whatever order the script lists them in.
        let (mods, mains): (Vec<&String>, Vec<&String>) = keys
            .iter()
            .partition(|k| modifier_flag(&k.to_ascii_lowercase()) != 0);
        let ordered: Vec<&String> = mods.into_iter().chain(mains).collect();
        for k in &ordered {
            self.key(t, k, true)?;
        }
        sleep_ms(hold_ms.max(16));
        for k in ordered.iter().rev() {
            self.key(t, k, false)?;
        }
        Ok(())
    }
}

impl Drop for BackgroundState {
    /// Leave the game as we found it: no stuck keys, and inactive again unless the user switched to it.
    fn drop(&mut self) {
        let held: Vec<(u32, String)> = self.held.drain().collect();
        for (pid, key) in held {
            if let Some(code) = mac_keycode(&key) {
                unsafe { zf_bg_key(pid, code, 0, 0) };
            }
        }
        let front = super::front_window_pid();
        for (pid, window) in self.activated.drain() {
            if front != Some(pid) {
                unsafe { zf_bg_set_active(pid, window, 0) };
            }
        }
    }
}

fn type_text(t: &Target, text: &str, interval_us: u64) -> Result<()> {
    for ch in text.chars() {
        let mut buf = [0u16; 2];
        let units = ch.encode_utf16(&mut buf);
        sent(unsafe { zf_bg_text(t.pid, units.as_ptr(), units.len()) })?;
        if interval_us > 0 {
            thread::sleep(Duration::from_micros(interval_us));
        }
    }
    Ok(())
}

/// Left/right modifier bits (IOKit `NX_DEVICE*KEYMASK`). Some game frameworks read these instead of
/// the generic Shift/Ctrl/Alt/Cmd flags.
fn device_modifier_bit(key: &str) -> u64 {
    match key {
        "ctrl" | "control" | "lctrl" => 0x0001,
        "shift" | "lshift" => 0x0002,
        "rshift" => 0x0004,
        "cmd" | "command" | "meta" | "super" | "win" => 0x0008,
        "alt" | "option" | "opt" => 0x0020,
        "ralt" => 0x0040,
        "rctrl" => 0x2000,
        _ => 0,
    }
}
