//! Background input for Windows: post mouse, keyboard and wheel messages straight to one window.
//!
//! Nothing here uses `SendInput`, so the real cursor, the keyboard focus and the foreground window
//! never change. Games that only read hardware-level input (Raw Input, DirectInput,
//! `GetAsyncKeyState`) cannot see window messages and need foreground mode, unless the game takes
//! input through a connector of its own (see [`crate::connector`]): then that is used instead.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::sync::{Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tokio::sync::oneshot;
use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, HANDLE, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{ClientToScreen, ScreenToClient};
use windows::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::HiDpi::{
    GetWindowDpiAwarenessContext, PhysicalToLogicalPointForPerMonitorDPI,
    SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetLastInputInfo, LASTINPUTINFO, MAPVK_VK_TO_VSC, MapVirtualKeyW, SetKeyboardState,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_DBLCLKS, CWP_SKIPDISABLED, CWP_SKIPINVISIBLE, CWP_SKIPTRANSPARENT, ChildWindowFromPointEx,
    ClipCursor, GA_ROOT, GCL_STYLE, GUITHREADINFO, GetAncestor, GetClassLongPtrW, GetClientRect,
    GetClipCursor, GetCursorPos, GetForegroundWindow, GetGUIThreadInfo, GetWindowRect,
    GetWindowThreadProcessId, HTCLOSE, IsWindow, MSG, PM_NOREMOVE, PeekMessageW, PostMessageW,
    SC_CLOSE, SMTO_ABORTIFHUNG, SendMessageTimeoutW, SetCursorPos, SetForegroundWindow,
    WHEEL_DELTA, WM_ACTIVATEAPP, WM_CHAR, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS,
    WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDBLCLK, WM_MBUTTONDOWN, WM_MBUTTONUP,
    WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCHITTEST, WM_RBUTTONDBLCLK, WM_RBUTTONDOWN,
    WM_RBUTTONUP, WM_SETFOCUS, WM_SYSCOMMAND, WM_SYSKEYDOWN, WM_SYSKEYUP,
};
use zeroframe_core::{BackgroundInput, MouseButton, Point, TargetWindow};

use super::{is_extended_key, win_vk};
use crate::connector::{Connector, pipe_name};
use crate::{PlatformError, Result};

const MK_LBUTTON: u32 = 0x0001;
const MK_RBUTTON: u32 = 0x0002;
const MK_SHIFT: u32 = 0x0004;
const MK_CONTROL: u32 = 0x0008;
const MK_MBUTTON: u32 = 0x0010;

const VK_SHIFT: u16 = 0x10;
const VK_CONTROL: u16 = 0x11;
const VK_ALT: u16 = 0x12;
const VK_F10: u16 = 0x79;

struct Job {
    win: TargetWindow,
    input: BackgroundInput,
    reply: oneshot::Sender<Result<()>>,
}

/// Owns the single thread all background input runs on. Sharing key state with a game is a
/// per-thread relationship, so it cannot hop between pool threads.
#[derive(Default)]
pub struct BackgroundWorker {
    running: Mutex<Option<(mpsc::Sender<Job>, JoinHandle<()>)>>,
}

impl BackgroundWorker {
    pub async fn send(&self, win: TargetWindow, input: BackgroundInput) -> Result<()> {
        let stopped = || PlatformError::InputFailed("background input thread stopped".into());
        let (reply, done) = oneshot::channel();
        {
            let mut running = self.running.lock().map_err(|_| stopped())?;
            let (tx, _) = running.get_or_insert_with(|| {
                let (tx, rx) = mpsc::channel();
                (tx, thread::spawn(move || run(rx)))
            });
            tx.send(Job { win, input, reply }).map_err(|_| stopped())?;
        }
        done.await.map_err(|_| stopped())?
    }
}

impl Drop for BackgroundWorker {
    /// Wait for the thread so held keys are released before the process exits.
    fn drop(&mut self) {
        if let Ok(mut running) = self.running.lock()
            && let Some((tx, handle)) = running.take()
        {
            drop(tx);
            let _ = handle.join();
        }
    }
}

fn run(rx: mpsc::Receiver<Job>) {
    super::ensure_dpi_aware();
    // The first message call creates this thread's queue, which AttachThreadInput requires.
    let mut msg = MSG::default();
    let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) };
    let mut state = State::default();
    while let Ok(job) = rx.recv() {
        let res = state.send(&job.win, job.input);
        let _ = job.reply.send(res);
    }
}

#[derive(Default)]
struct State {
    /// Windows we told that they are active, and when, so they can be told otherwise on exit.
    activated: HashMap<isize, Instant>,
    /// Windows that grabbed the user's cursor or the foreground when told they are active.
    /// Never told again.
    grabbers: HashSet<isize>,
    /// Keys currently held down, per window, as left/right specific virtual keys.
    held: Vec<(isize, u16)>,
    /// Game thread whose key state we currently share.
    attached: Option<u32>,
    /// Virtual cursor per window, in physical pixels from the window's top-left corner.
    cursor: HashMap<isize, (i32, i32)>,
    /// Control that received the last click, for windows that do not report a focused control.
    last_clicked: HashMap<isize, isize>,
    /// Input connectors in use, per process; `None` once one was lost.
    connectors: HashMap<u32, Option<Connector>>,
}

/// The game window for one gesture.
#[derive(Clone, Copy)]
struct Target {
    top: HWND,
    thread: u32,
    left: i32,
    origin_y: i32,
    width: f64,
    height: f64,
}

/// Where a mouse message goes: a window and a point in that window's client area.
#[derive(Clone, Copy)]
struct Spot {
    hwnd: HWND,
    client: POINT,
    /// Screen position as the game itself sees it.
    screen: POINT,
}

impl Target {
    fn offset(&self, fraction: Point) -> (i32, i32) {
        (
            (fraction.x * self.width).round().clamp(0.0, (self.width - 1.0).max(0.0)) as i32,
            (fraction.y * self.height).round().clamp(0.0, (self.height - 1.0).max(0.0)) as i32,
        )
    }

    /// A share of the window as a share of its client area, i.e. without title bar and borders.
    fn in_client(&self, fraction: Point) -> (f64, f64) {
        let p = client_of(self.top, self.physical(self.offset(fraction)));
        let (w, h) = client_size(self.top);
        (p.x as f64 / w.max(1) as f64, p.y as f64 / h.max(1) as f64)
    }

    fn physical(&self, (x, y): (i32, i32)) -> POINT {
        POINT { x: self.left + x, y: self.origin_y + y }
    }
}

impl State {
    fn send(&mut self, win: &TargetWindow, input: BackgroundInput) -> Result<()> {
        let top = HWND(win.window_id as usize as *mut c_void);
        let thread = unsafe { GetWindowThreadProcessId(top, None) };
        if thread == 0 {
            return Err(PlatformError::TargetNotFound(format!("window_id={} is gone", win.window_id)));
        }
        let t = Target {
            top,
            thread,
            left: win.bounds.x.round() as i32,
            origin_y: win.bounds.y.round() as i32,
            width: win.bounds.width,
            height: win.bounds.height,
        };
        let user_front = unsafe { GetForegroundWindow() };
        let user_input = last_user_input();
        let input = match self.connector(win.pid)? {
            Some(connector) => match connect(connector, &t, input) {
                // Done; nothing is left to be sent as window messages.
                Ok(None) => return Ok(()),
                Ok(Some(rest)) => rest,
                Err(e) => {
                    if !connector.is_open() {
                        self.connectors.insert(win.pid, None);
                    }
                    return Err(e);
                }
            },
            None => input,
        };
        self.prepare(&t)?;
        let res = match input {
            BackgroundInput::Move { at } => self.move_to(&t, t.offset(at)),
            BackgroundInput::MoveRelative { dx, dy, steps } => self.move_relative(&t, dx, dy, steps),
            BackgroundInput::Click { at, button, count } => {
                self.click(&t, t.offset(at), button, count)
            }
            BackgroundInput::Drag { from, to, duration_ms } => {
                self.drag(&t, t.offset(from), t.offset(to), duration_ms)
            }
            BackgroundInput::Scroll { dx, dy, at } => {
                let at = at.map(|f| t.offset(f)).unwrap_or_else(|| self.cursor_in(&t));
                self.scroll(&t, at, dx, dy)
            }
            BackgroundInput::Text { text, .. } => self.text(&t, &text),
            BackgroundInput::KeyDown { key } => self.key(&t, vk_of(&key)?, true),
            BackgroundInput::KeyUp { key } => self.key(&t, vk_of(&key)?, false),
            BackgroundInput::Keys { keys, hold_ms } => self.chord(&t, &keys, hold_ms),
        };
        if !is_foreground(t.top) && clip_is_inside(t.top) {
            self.stop_grabbing(&t);
        }
        // The game came to the front on its own while the user touched nothing: put the user's
        // window back. Never expected, but taking over the screen is the one thing we must not do.
        let was_front = !user_front.is_invalid() && unsafe { GetAncestor(user_front, GA_ROOT) } == t.top;
        if !was_front && is_foreground(t.top) && last_user_input() == user_input {
            self.give_back_foreground(&t, user_front);
        }
        res
    }

    /// The connector the process offers, if any. One that was in use and is gone is an error: what
    /// it did cannot be done with window messages.
    fn connector(&mut self, pid: u32) -> Result<Option<&Connector>> {
        if !matches!(self.connectors.get(&pid), Some(Some(_))) {
            match open_pipe(pid)? {
                Some(pipe) => {
                    self.connectors.insert(pid, Some(Connector::new(pipe)?));
                }
                None if self.connectors.contains_key(&pid) => {
                    return Err(PlatformError::InputFailed("the app closed its input connector".into()));
                }
                None => {}
            }
        }
        Ok(self.connectors.get(&pid).and_then(Option::as_ref))
    }

    // --- Activation ------------------------------------------------------------------------------

    /// Many games pause or ignore input until they are told they are active. Tell only this window;
    /// the foreground window stays whatever the user is working in.
    ///
    /// `WM_ACTIVATE` is deliberately not sent: its default handling focuses the window, and a game
    /// that is allowed to take the foreground (for example because the user's terminal launched it)
    /// would then jump in front of the user.
    fn prepare(&mut self, t: &Target) -> Result<()> {
        let key = t.top.0 as isize;
        let fg = unsafe { GetForegroundWindow() };
        if is_foreground(t.top) {
            // Really active; it will be told when the user leaves it, so tell it again afterwards.
            self.activated.remove(&key);
            return Ok(());
        }
        // If the user is in another window of the same app, both share one input thread.
        let same_thread = !fg.is_invalid() && unsafe { GetWindowThreadProcessId(fg, None) } == t.thread;
        if same_thread || self.grabbers.contains(&key) {
            return Ok(());
        }
        let first = match self.activated.get(&key) {
            // Repeated now and then, in case the game saw a real deactivation in between.
            Some(at) if at.elapsed() < Duration::from_secs(2) => return Ok(()),
            Some(_) => false,
            None => true,
        };
        let before = CursorWatch::start(t.top);
        post(t.top, WM_ACTIVATEAPP, 1, 0)?;
        post(t.top, WM_SETFOCUS, 0, 0)?;
        self.activated.insert(key, Instant::now());
        if first {
            match before.watch(Duration::from_millis(120)) {
                Reaction::Calm => {}
                Reaction::GrabbedCursor => {
                    self.stop_grabbing(t);
                    before.restore();
                }
                Reaction::TookForeground => self.give_back_foreground(t, fg),
            }
        }
        Ok(())
    }

    /// The game made itself the foreground window. Return it to `user_front` and stop telling the
    /// game it is active, so it has no reason to do it again.
    fn give_back_foreground(&mut self, t: &Target, user_front: HWND) {
        let key = t.top.0 as isize;
        tracing::warn!(window_id = key, "the game took the foreground while in the background; gave it back");
        deactivate(t.top);
        self.activated.remove(&key);
        self.grabbers.insert(key);
        if user_front.is_invalid() || !unsafe { IsWindow(Some(user_front)).as_bool() } {
            return;
        }
        // Only the foreground thread may hand the foreground on; share its input state briefly.
        let me = unsafe { GetCurrentThreadId() };
        let fg_thread = unsafe { GetWindowThreadProcessId(GetForegroundWindow(), None) };
        let borrow = fg_thread != 0 && self.attached != Some(fg_thread);
        unsafe {
            let joined = borrow && AttachThreadInput(me, fg_thread, true).as_bool();
            let _ = SetForegroundWindow(user_front);
            if joined {
                let _ = AttachThreadInput(me, fg_thread, false);
            }
        }
    }

    /// The game locked the user's cursor into its window. Undo that and stop pretending it is active.
    fn stop_grabbing(&mut self, t: &Target) {
        let key = t.top.0 as isize;
        tracing::warn!(
            window_id = key,
            "the game tried to capture the mouse cursor while in the background; released it"
        );
        deactivate(t.top);
        self.activated.remove(&key);
        self.grabbers.insert(key);
        // Let the game handle the deactivation first, or it may lock the cursor again.
        thread::sleep(Duration::from_millis(60));
        unsafe {
            let _ = ClipCursor(None);
        }
    }

    // --- Mouse -----------------------------------------------------------------------------------

    fn cursor_in(&self, t: &Target) -> (i32, i32) {
        self.cursor
            .get(&(t.top.0 as isize))
            .copied()
            .unwrap_or(((t.width * 0.5) as i32, (t.height * 0.5) as i32))
    }

    /// Mouse message flags for the modifier keys currently held in this window.
    fn mouse_flags(&self, t: &Target) -> u32 {
        let held = |vk| self.is_held(t, vk);
        (if held(VK_SHIFT) { MK_SHIFT } else { 0 }) | (if held(VK_CONTROL) { MK_CONTROL } else { 0 })
    }

    fn mouse(&mut self, t: &Target, spot: &Spot, msg: u32, buttons: u32) -> Result<()> {
        let flags = buttons | self.mouse_flags(t);
        post(spot.hwnd, msg, flags as usize, pack_point(spot.client))
    }

    fn move_to(&mut self, t: &Target, at: (i32, i32)) -> Result<()> {
        self.cursor.insert(t.top.0 as isize, at);
        match locate(t.top, t.physical(at)) {
            Some(spot) => self.mouse(t, &spot, WM_MOUSEMOVE, 0),
            None => Ok(()),
        }
    }

    fn move_relative(&mut self, t: &Target, dx: f64, dy: f64, steps: u16) -> Result<()> {
        let steps = steps.max(1);
        let from = self.cursor_in(t);
        let hwnd = locate(t.top, t.physical(from)).map_or(t.top, |s| s.hwnd);
        for i in 1..=steps {
            let k = i as f64 / steps as f64;
            // Not clamped to the window: a long turn has to keep moving past the edge.
            let at = (from.0 + (dx * k).round() as i32, from.1 + (dy * k).round() as i32);
            self.cursor.insert(t.top.0 as isize, at);
            self.mouse(t, &spot_in(hwnd, t.physical(at)), WM_MOUSEMOVE, 0)?;
            if steps > 1 {
                thread::sleep(Duration::from_millis(8));
            }
        }
        Ok(())
    }

    fn click(&mut self, t: &Target, at: (i32, i32), button: MouseButton, count: u8) -> Result<()> {
        let Some(spot) = locate(t.top, t.physical(at)) else {
            return click_frame(t.top, t.physical(at), button);
        };
        let (down, double, up, flag) = match button {
            MouseButton::Left => (WM_LBUTTONDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONUP, MK_LBUTTON),
            MouseButton::Right => (WM_RBUTTONDOWN, WM_RBUTTONDBLCLK, WM_RBUTTONUP, MK_RBUTTON),
            MouseButton::Middle => (WM_MBUTTONDOWN, WM_MBUTTONDBLCLK, WM_MBUTTONUP, MK_MBUTTON),
        };
        let wants_double =
            unsafe { GetClassLongPtrW(spot.hwnd, GCL_STYLE) } as u32 & CS_DBLCLKS.0 != 0;
        self.move_to(t, at)?;
        self.last_clicked.insert(t.top.0 as isize, spot.hwnd.0 as isize);
        let n = count.max(1);
        for i in 1..=n {
            let msg = if i % 2 == 0 && wants_double { double } else { down };
            self.mouse(t, &spot, msg, flag)?;
            thread::sleep(Duration::from_millis(16));
            self.mouse(t, &spot, up, 0)?;
            if i < n {
                thread::sleep(Duration::from_millis(25));
            }
        }
        Ok(())
    }

    fn drag(&mut self, t: &Target, from: (i32, i32), to: (i32, i32), duration_ms: u64) -> Result<()> {
        let Some(start) = locate(t.top, t.physical(from)) else {
            return Err(frame_error());
        };
        self.move_to(t, from)?;
        self.mouse(t, &start, WM_LBUTTONDOWN, MK_LBUTTON)?;
        let steps = (duration_ms / 8).clamp(4, 120);
        let pause = Duration::from_millis((duration_ms / steps).max(4));
        let mut spot = start;
        for i in 1..=steps {
            let k = i as f64 / steps as f64;
            let at = (
                from.0 + ((to.0 - from.0) as f64 * k).round() as i32,
                from.1 + ((to.1 - from.1) as f64 * k).round() as i32,
            );
            self.cursor.insert(t.top.0 as isize, at);
            // The control that got the button press keeps receiving the drag, as with real capture.
            spot = spot_in(start.hwnd, t.physical(at));
            self.mouse(t, &spot, WM_MOUSEMOVE, MK_LBUTTON)?;
            thread::sleep(pause);
        }
        self.mouse(t, &spot, WM_LBUTTONUP, 0)
    }

    fn scroll(&mut self, t: &Target, at: (i32, i32), dx: i32, dy: i32) -> Result<()> {
        self.move_to(t, at)?;
        let spot = locate(t.top, t.physical(at)).unwrap_or_else(|| spot_in(t.top, t.physical(at)));
        let flags = self.mouse_flags(t);
        for (msg, notches) in [(WM_MOUSEWHEEL, dy), (WM_MOUSEHWHEEL, dx)] {
            // One message per notch, like a physical wheel: many games only look at the sign.
            for _ in 0..notches.unsigned_abs().min(200) {
                let delta = (WHEEL_DELTA as i32 * notches.signum()) as i16 as u16 as u32;
                post(spot.hwnd, msg, ((delta << 16) | flags) as usize, pack_point(spot.screen))?;
            }
        }
        Ok(())
    }

    // --- Keyboard --------------------------------------------------------------------------------

    fn is_held(&self, t: &Target, generic: u16) -> bool {
        let top = t.top.0 as isize;
        self.held.iter().any(|&(w, vk)| w == top && generic_vk(vk) == generic)
    }

    /// The control inside the window that takes keyboard input.
    fn key_window(&self, t: &Target) -> HWND {
        let belongs = |h: HWND| {
            !h.is_invalid()
                && unsafe { IsWindow(Some(h)).as_bool() && GetAncestor(h, GA_ROOT) == t.top }
        };
        let focus = gui_info(t.thread).hwndFocus;
        if belongs(focus) {
            return focus;
        }
        self.last_clicked
            .get(&(t.top.0 as isize))
            .map(|&h| HWND(h as *mut c_void))
            .filter(|&h| belongs(h))
            .unwrap_or(t.top)
    }

    fn key(&mut self, t: &Target, vk: u16, down: bool) -> Result<()> {
        let entry = (t.top.0 as isize, vk);
        self.held.retain(|e| *e != entry);
        if down {
            self.held.push(entry);
            // Before the message, so the game sees the right modifiers when it handles the key.
            self.share_key_state(t.thread);
        }
        let (msg, lparam) = key_message(
            vk,
            down,
            self.is_held(t, VK_ALT),
            self.is_held(t, VK_CONTROL),
            unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) },
        );
        let res = post(self.key_window(t), msg, generic_vk(vk) as usize, lparam as isize);
        if !down {
            self.share_key_state(t.thread);
        }
        res
    }

    fn chord(&mut self, t: &Target, keys: &[String], hold_ms: u64) -> Result<()> {
        let vks = keys.iter().map(|k| vk_of(k)).collect::<Result<Vec<u16>>>()?;
        // Modifiers go down first and come up last, whatever order the script lists them in.
        let (mods, mains): (Vec<u16>, Vec<u16>) =
            vks.into_iter().partition(|&vk| generic_vk(vk) != vk || matches!(vk, 0x5B | 0x5C));
        // A shortcut is only recognized if the modifier is still down when the game gets to it.
        let least = if mods.is_empty() { 16 } else { 50 };
        let ordered: Vec<u16> = mods.into_iter().chain(mains).collect();
        for &vk in &ordered {
            self.key(t, vk, true)?;
        }
        thread::sleep(Duration::from_millis(hold_ms.max(least)));
        for &vk in ordered.iter().rev() {
            self.key(t, vk, false)?;
        }
        Ok(())
    }

    /// Posted key messages do not update what `GetKeyState` reports to the game. Sharing an input
    /// state while keys are held makes shortcuts and Shift-running work.
    fn share_key_state(&mut self, thread: u32) {
        let me = unsafe { GetCurrentThreadId() };
        let wanted = (!self.held.is_empty()).then_some(thread);
        if self.attached != wanted
            && let Some(old) = self.attached.take()
        {
            unsafe {
                let _ = SetKeyboardState(&[0u8; 256]);
                let _ = AttachThreadInput(me, old, false);
            }
        }
        let Some(thread) = wanted else { return };
        if self.attached.is_none() && unsafe { AttachThreadInput(me, thread, true) }.as_bool() {
            self.attached = Some(thread);
        }
        if self.attached.is_some() {
            let mut state = [0u8; 256];
            for &(_, vk) in &self.held {
                state[vk as usize] = 0x80;
                state[generic_vk(vk) as usize] = 0x80;
            }
            unsafe {
                let _ = SetKeyboardState(&state);
            }
        }
    }

    fn text(&mut self, t: &Target, text: &str) -> Result<()> {
        let hwnd = self.key_window(t);
        for (i, unit) in text.replace("\r\n", "\n").encode_utf16().enumerate() {
            let unit = if unit == b'\n' as u16 { b'\r' as u16 } else { unit };
            post(hwnd, WM_CHAR, unit as usize, 1)?;
            // A window's queue holds 10,000 messages; give the game time to drain long text.
            if i % 1000 == 999 {
                thread::sleep(Duration::from_millis(30));
            }
        }
        Ok(())
    }
}

/// Give `input` to the app's connector. Returns what the app reads from window messages as well.
fn connect(connector: &Connector, t: &Target, input: BackgroundInput) -> Result<Option<BackgroundInput>> {
    let at = |fraction: Point| t.in_client(fraction);
    let on_frame = |fraction: Point| {
        let (x, y) = at(fraction);
        !(0.0..1.0).contains(&x) || !(0.0..1.0).contains(&y)
    };
    let also = |kind: &str, input: BackgroundInput| connector.also_messages(kind).then_some(input);
    Ok(match input {
        // The title bar is not the app's.
        BackgroundInput::Click { at: p, .. } if on_frame(p) => Some(input),
        BackgroundInput::Drag { from, .. } if on_frame(from) => return Err(frame_error()),
        BackgroundInput::Move { at: p } => {
            connector.move_to(at(p))?;
            None
        }
        BackgroundInput::MoveRelative { dx, dy, steps } => {
            connector.aim(dx, dy, steps)?;
            None
        }
        BackgroundInput::Click { at: p, button, count } => {
            connector.click(at(p), button, count)?;
            None
        }
        BackgroundInput::Drag { from, to, duration_ms } => {
            connector.drag(at(from), at(to), duration_ms)?;
            None
        }
        BackgroundInput::Scroll { dx, dy, at: p } => {
            connector.scroll(at(p.unwrap_or(Point::new(0.5, 0.5))), dx, dy)?;
            None
        }
        BackgroundInput::Text { ref text, .. } => {
            connector.text(text)?;
            also("text", input)
        }
        BackgroundInput::KeyDown { ref key } => {
            vk_of(key)?;
            connector.key(key, true)?;
            also("keys", input)
        }
        BackgroundInput::KeyUp { ref key } => {
            vk_of(key)?;
            connector.key(key, false)?;
            also("keys", input)
        }
        BackgroundInput::Keys { ref keys, hold_ms } => {
            for key in keys {
                vk_of(key)?;
            }
            // Modifiers go down first, whatever order the script lists them in.
            let mut order: Vec<&String> = keys.iter().collect();
            order.sort_by_key(|k| vk_of(k).is_ok_and(|vk| generic_vk(vk) == vk));
            for key in &order {
                connector.key(key, true)?;
            }
            thread::sleep(Duration::from_millis(hold_ms));
            for key in order.iter().rev() {
                connector.key(key, false)?;
            }
            // Held long enough above: a text field only needs the keys themselves.
            also("keys", BackgroundInput::Keys { keys: keys.clone(), hold_ms: 0 })
        }
    })
}

/// The pipe of process `pid`'s input connector, if it offers one.
fn open_pipe(pid: u32) -> Result<Option<File>> {
    /// The other end may learn who we are, but not act as us.
    const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
    const ERROR_PIPE_BUSY: i32 = 231;
    let name = pipe_name(pid);
    let pipe = match OpenOptions::new().read(true).write(true).security_qos_flags(SECURITY_IDENTIFICATION).open(&name) {
        Ok(pipe) => pipe,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
            return Err(PlatformError::InputFailed(
                "the app's input connector is in use: another ZeroFrame may be testing this window".into(),
            ));
        }
        Err(e) => return Err(PlatformError::InputFailed(format!("the app's input connector: {e}"))),
    };
    // Any program could have made a pipe of that name.
    let mut owner = 0u32;
    let known = unsafe { GetNamedPipeServerProcessId(HANDLE(pipe.as_raw_handle()), &mut owner) };
    if known.is_err() || owner != pid {
        return Err(PlatformError::InputFailed(format!("`{name}` belongs to another process ({owner}); not used")));
    }
    Ok(Some(pipe))
}

impl Drop for State {
    /// Leave the game as we found it: no stuck keys, and inactive again unless the user switched to it.
    fn drop(&mut self) {
        for (top, vk) in std::mem::take(&mut self.held) {
            let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) };
            let (msg, lparam) = key_message(vk, false, false, false, scan);
            let _ = post(HWND(top as *mut c_void), msg, generic_vk(vk) as usize, lparam as isize);
        }
        self.share_key_state(0);
        for (top, _) in self.activated.drain() {
            let top = HWND(top as *mut c_void);
            if !is_foreground(top) {
                deactivate(top);
            }
        }
    }
}

fn vk_of(key: &str) -> Result<u16> {
    win_vk(key).ok_or_else(|| PlatformError::InputFailed(format!("unknown key `{key}`")))
}

/// Windows reports Shift/Ctrl/Alt without left/right in key messages.
fn generic_vk(vk: u16) -> u16 {
    match vk {
        0xA0 | 0xA1 => VK_SHIFT,
        0xA2 | 0xA3 => VK_CONTROL,
        0xA4 | 0xA5 => VK_ALT,
        other => other,
    }
}

/// Message id and `lParam` exactly as the system builds them for a physical key.
/// `alt` / `ctrl` describe the modifiers after this event took effect.
fn key_message(vk: u16, down: bool, alt: bool, ctrl: bool, scan: u32) -> (u32, u32) {
    let is_alt = generic_vk(vk) == VK_ALT;
    let system = (alt && !ctrl) || vk == VK_F10 || (is_alt && !ctrl);
    let msg = match (system, down) {
        (true, true) => WM_SYSKEYDOWN,
        (true, false) => WM_SYSKEYUP,
        (false, true) => WM_KEYDOWN,
        (false, false) => WM_KEYUP,
    };
    let mut lparam = 1 | ((scan & 0xFF) << 16);
    if is_extended_key(vk) {
        lparam |= 1 << 24;
    }
    if alt {
        lparam |= 1 << 29;
    }
    if !down {
        lparam |= (1 << 30) | (1 << 31);
    }
    (msg, lparam)
}

fn pack_point(p: POINT) -> isize {
    let clamp = |v: i32| v.clamp(i16::MIN as i32, i16::MAX as i32) as i16 as u16 as u32;
    ((clamp(p.y) << 16) | clamp(p.x)) as isize
}

/// Positions in `lparam` are in the window's own coordinates already, so the message is sent with the
/// window's DPI awareness: sent with ours, Windows would scale them once more for an older game.
fn post(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> Result<()> {
    let sent = in_dpi_context_of(hwnd, || unsafe { PostMessageW(Some(hwnd), msg, WPARAM(wparam), LPARAM(lparam)) });
    sent.map_err(|e| {
        if e.code() == ERROR_ACCESS_DENIED.to_hresult() {
            PlatformError::PermissionDenied(
                "this game runs as administrator, so Windows blocks input from normal programs. \
                 Start ZeroFrame (or the agent that launches it) as administrator too"
                    .into(),
            )
        } else {
            PlatformError::InputFailed(format!("PostMessage: {e}"))
        }
    })
}

fn deactivate(top: HWND) {
    let _ = post(top, WM_KILLFOCUS, 0, 0);
    let _ = post(top, WM_ACTIVATEAPP, 0, 0);
}

fn gui_info(thread: u32) -> GUITHREADINFO {
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        let _ = GetGUIThreadInfo(thread, &mut info);
    }
    info
}

fn is_foreground(top: HWND) -> bool {
    let fg = unsafe { GetForegroundWindow() };
    !fg.is_invalid() && (fg == top || unsafe { GetAncestor(fg, GA_ROOT) } == top)
}

// --- Coordinates ---------------------------------------------------------------------------------

/// Run `f` with the game's own DPI awareness. Older games are scaled by Windows and expect mouse
/// positions in their unscaled coordinates.
fn in_dpi_context_of<T>(hwnd: HWND, f: impl FnOnce() -> T) -> T {
    unsafe {
        let previous = SetThreadDpiAwarenessContext(GetWindowDpiAwarenessContext(hwnd));
        let out = f();
        SetThreadDpiAwarenessContext(previous);
        out
    }
}

fn client_of(hwnd: HWND, screen: POINT) -> POINT {
    let mut p = screen;
    unsafe {
        let _ = ScreenToClient(hwnd, &mut p);
    }
    p
}

fn client_size(hwnd: HWND) -> (i32, i32) {
    let mut area = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut area);
    }
    (area.right, area.bottom)
}

fn spot_in(hwnd: HWND, physical: POINT) -> Spot {
    // As we see the window, enlarged by Windows or not.
    let (seen, seen_size) = (client_of(hwnd, physical), client_size(hwnd));
    in_dpi_context_of(hwnd, || {
        let mut screen = physical;
        if unsafe { PhysicalToLogicalPointForPerMonitorDPI(Some(hwnd), &mut screen) }.as_bool() {
            return Spot { hwnd, client: client_of(hwnd, screen), screen };
        }
        // Windows converts only points on the window. A camera turn or a drag goes on past its edge.
        let size = client_size(hwnd);
        let client = POINT { x: rescale(seen.x, seen_size.0, size.0), y: rescale(seen.y, seen_size.1, size.1) };
        let mut screen = client;
        unsafe {
            let _ = ClientToScreen(hwnd, &mut screen);
        }
        Spot { hwnd, client, screen }
    })
}

/// `v` on a length of `from`, on one of `to`.
fn rescale(v: i32, from: i32, to: i32) -> i32 {
    if from <= 0 || to <= 0 { v } else { (v as f64 * to as f64 / from as f64).round() as i32 }
}

/// The control under a physical screen point, ignoring whatever other apps are covering the window.
/// `None` when the point is on the title bar or border.
fn locate(top: HWND, physical: POINT) -> Option<Spot> {
    let mut spot = spot_in(top, physical);
    in_dpi_context_of(top, || {
        let mut area = RECT::default();
        unsafe { GetClientRect(top, &mut area) }.ok()?;
        let p = spot.client;
        if p.x < 0 || p.y < 0 || p.x >= area.right || p.y >= area.bottom {
            return None;
        }
        loop {
            let child = unsafe {
                ChildWindowFromPointEx(
                    spot.hwnd,
                    spot.client,
                    CWP_SKIPINVISIBLE | CWP_SKIPDISABLED | CWP_SKIPTRANSPARENT,
                )
            };
            if child.is_invalid() || child == spot.hwnd {
                return Some(spot);
            }
            spot.hwnd = child;
            spot.client = client_of(child, spot.screen);
        }
    })
}

fn frame_error() -> PlatformError {
    PlatformError::InputFailed(
        "this point is on the window's title bar or border, which cannot be operated in the \
         background; aim inside the game area"
            .into(),
    )
}

/// Real title-bar clicks start a loop that follows the physical mouse, so only the close button is
/// supported, through its command.
fn click_frame(top: HWND, physical: POINT, button: MouseButton) -> Result<()> {
    let screen = spot_in(top, physical).screen;
    let mut hit = 0usize;
    in_dpi_context_of(top, || unsafe {
        SendMessageTimeoutW(
            top,
            WM_NCHITTEST,
            WPARAM(0),
            LPARAM(pack_point(screen)),
            SMTO_ABORTIFHUNG,
            500,
            Some(&mut hit),
        )
    });
    if hit == HTCLOSE as usize && button == MouseButton::Left {
        return post(top, WM_SYSCOMMAND, SC_CLOSE as usize, pack_point(screen));
    }
    Err(frame_error())
}

// --- Cursor protection ---------------------------------------------------------------------------

/// `true` when the cursor is confined to an area inside this window.
fn clip_is_inside(top: HWND) -> bool {
    let (mut clip, mut win) = (RECT::default(), RECT::default());
    let ok = unsafe { GetClipCursor(&mut clip).is_ok() && GetWindowRect(top, &mut win).is_ok() };
    ok && clip.left >= win.left
        && clip.top >= win.top
        && clip.right <= win.right
        && clip.bottom <= win.bottom
        && !covers_desktop(&clip)
}

/// A borderless game can be as large as the desktop; an unconfined cursor is not a grab.
fn covers_desktop(r: &RECT) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    };
    unsafe {
        r.right - r.left >= GetSystemMetrics(SM_CXVIRTUALSCREEN)
            && r.bottom - r.top >= GetSystemMetrics(SM_CYVIRTUALSCREEN)
    }
}

/// How a game reacted to being told it is active.
enum Reaction {
    Calm,
    GrabbedCursor,
    TookForeground,
}

/// Notices a game moving or confining the user's real cursor, or taking the foreground.
struct CursorWatch {
    top: HWND,
    cursor: POINT,
    user_input: u32,
    clipped: bool,
}

impl CursorWatch {
    fn start(top: HWND) -> Self {
        Self {
            top,
            cursor: real_cursor(),
            user_input: last_user_input(),
            clipped: clip_is_inside(top),
        }
    }

    fn watch(&self, period: Duration) -> Reaction {
        let center = window_center(self.top);
        let near = |p: POINT| (p.x - center.x).abs() <= 1 && (p.y - center.y).abs() <= 1;
        let mut centered = 0;
        for _ in 0..(period.as_millis() / 10) {
            thread::sleep(Duration::from_millis(10));
            let untouched = last_user_input() == self.user_input;
            if is_foreground(self.top) {
                // The user switching to the game themselves is fine.
                return if untouched { Reaction::TookForeground } else { Reaction::Calm };
            }
            if !self.clipped && clip_is_inside(self.top) {
                return Reaction::GrabbedCursor;
            }
            let now = real_cursor();
            // Moved although the user touched nothing, or pinned to the middle of the game.
            if now != self.cursor && untouched {
                return Reaction::GrabbedCursor;
            }
            if near(now) && !near(self.cursor) {
                centered += 1;
            }
        }
        if centered >= 3 { Reaction::GrabbedCursor } else { Reaction::Calm }
    }

    fn restore(&self) {
        unsafe {
            let _ = SetCursorPos(self.cursor.x, self.cursor.y);
        }
    }
}

fn real_cursor() -> POINT {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    p
}

fn last_user_input() -> u32 {
    let mut info = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    unsafe {
        let _ = GetLastInputInfo(&mut info);
    }
    info.dwTime
}

fn window_center(top: HWND) -> POINT {
    let mut area = RECT::default();
    unsafe {
        let _ = GetClientRect(top, &mut area);
    }
    let mut p = POINT { x: area.right / 2, y: area.bottom / 2 };
    unsafe {
        let _ = ClientToScreen(top, &mut p);
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_messages_match_physical_keys() {
        // W: scan 0x11, first press / release
        assert_eq!(key_message(0x57, true, false, false, 0x11), (WM_KEYDOWN, 0x0011_0001));
        assert_eq!(key_message(0x57, false, false, false, 0x11), (WM_KEYUP, 0xC011_0001));
        // Arrow keys carry the extended bit so they are not read as the numeric pad.
        assert_eq!(key_message(0x25, true, false, false, 0x4B), (WM_KEYDOWN, 0x014B_0001));
        // Alt+F4 is a system key with the context bit; Ctrl+Alt combinations are not.
        assert_eq!(key_message(0x73, true, true, false, 0x3E), (WM_SYSKEYDOWN, 0x203E_0001));
        assert_eq!(key_message(0x73, true, true, true, 0x3E).0, WM_KEYDOWN);
        // Releasing Alt itself: already up, still a system message.
        assert_eq!(key_message(0xA4, false, false, false, 0x38), (WM_SYSKEYUP, 0xC038_0001));
    }

    #[test]
    fn points_past_the_edge_go_on_in_the_windows_own_scale() {
        // 720 pixels wide on the screen, 480 to the game.
        assert_eq!(rescale(1062, 720, 480), 708);
        assert_eq!(rescale(-60, 720, 480), -40);
        // Not enlarged, or minimized: as it is.
        assert_eq!(rescale(1062, 720, 720), 1062);
        assert_eq!(rescale(1062, 0, 0), 1062);
    }

    #[test]
    fn points_survive_packing_with_negative_coordinates() {
        let l = pack_point(POINT { x: -3, y: 700 }) as u32;
        assert_eq!((l as u16 as i16, (l >> 16) as u16 as i16), (-3, 700));
    }

    /// A connector offered by this very process, as a game would offer its own.
    #[test]
    fn the_connector_of_the_tested_process_is_found_and_used() {
        use std::sync::mpsc::channel;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::windows::named_pipe::ServerOptions;

        let pid = std::process::id();
        assert!(open_pipe(pid).unwrap().is_none());
        let (ready, is_ready) = channel();
        let (told, was_told) = channel();
        let server = thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async {
                let pipe = ServerOptions::new().first_pipe_instance(true).create(pipe_name(pid)).unwrap();
                ready.send(()).unwrap();
                pipe.connect().await.unwrap();
                let mut pipe = BufReader::new(pipe);
                let mut line = String::new();
                while pipe.read_line(&mut line).await.unwrap_or(0) > 0 {
                    told.send(std::mem::take(&mut line)).unwrap();
                    pipe.write_all(b"{\"ok\":true,\"version\":1}\n").await.unwrap();
                }
            });
        });
        is_ready.recv().unwrap();
        let connector = Connector::new(open_pipe(pid).unwrap().unwrap()).unwrap();
        connector.click((0.25, 0.75), MouseButton::Left, 1).unwrap();
        drop(connector);
        server.join().unwrap();
        let told: Vec<String> = was_told.iter().collect();
        assert!(told[0].contains("hello") && told[1].contains("\"x\":0.25"), "{told:?}");
    }
}
