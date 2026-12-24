//! Live check on a real Windows desktop: drive a covered, never-activated window of another process
//! and assert on what that process itself received, while the user's cursor and foreground window
//! stay put. Mirrors `live_background_macos.rs`.
//!
//! Opt-in, because it opens windows on the desktop:
//!   set ZEROFRAME_LIVE=1 && cargo test -p zeroframe-engine --test live_background_windows -- --nocapture --test-threads=1
//!
//! The "game" is this same test binary relaunched with `ZF_FIXTURE_STATE` set (see `fixture_game`),
//! so no C toolchain is needed.
#![cfg(windows)]

use std::cell::RefCell;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, ClientToScreen, CreateSolidBrush, DeleteObject, EndPaint, FillRect,
    InvalidateRect, PAINTSTRUCT, ScreenToClient,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState;
use windows::Win32::UI::WindowsAndMessaging::{
    CS_DBLCLKS, CreateWindowExW, HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SetWindowPos, DefWindowProcW, DispatchMessageW, GetClientRect,
    GetForegroundWindow, GetMessageW, GetSystemMetrics, IDC_ARROW, IsIconic, LoadCursorW, MSG,
    PostQuitMessage, RegisterClassW, SM_CXSCREEN, SM_CYSCREEN, SW_SHOWMINNOACTIVE,
    SW_SHOWNOACTIVATE, SW_SHOWNORMAL, SetCursorPos, SetForegroundWindow, ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WM_ACTIVATEAPP, WM_CHAR, WM_DESTROY,
    WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_PAINT, WM_RBUTTONDOWN, WNDCLASSW, WS_OVERLAPPEDWINDOW, WM_ACTIVATE,
};
use windows::core::{HSTRING, w};
use zeroframe_core::{CaptureTarget, CoordSpace, CursorSpeed, ExecutionMode, Point, WaitBudget};
use zeroframe_dsl::parse_script;
use zeroframe_engine::{BatchOutcome, ExecutionContext, bind_target, execute_batch};
use zeroframe_platform::{DesktopPlatform, PlatformError, native_platform};

const TITLE: &str = "ZeroFrame Live Test Game";

// --- The fixture game (runs in its own process) -------------------------------------------------

#[derive(Default)]
struct GameState {
    path: PathBuf,
    window_id: u64,
    /// Its client area as the game itself sees it.
    client: (i32, i32),
    clicks: u32,
    right_clicks: u32,
    double_clicks: u32,
    last: (i32, i32),
    down_at: (i32, i32),
    drag_dx: i32,
    yaw: i32,
    pitch: i32,
    prev_move: Option<(i32, i32)>,
    w_down: Option<(Instant, bool)>,
    w_held_ms: u128,
    sprint_ms: u128,
    jumps: u32,
    scrolls: u32,
    scroll_y: i32,
    /// Where the wheel was turned, in the client area.
    scroll_at: (i32, i32),
    typed: Vec<u16>,
    ever_active: bool,
    /// Real activations by the system. ZeroFrame never sends WM_ACTIVATE, so any is a focus steal.
    real_activations: u32,
    events: u32,
}

impl GameState {
    fn save(&self) {
        let v = json!({
            "window_id": self.window_id, "pid": std::process::id(),
            "client_w": self.client.0, "client_h": self.client.1,
            "clicks": self.clicks, "right_clicks": self.right_clicks,
            "double_clicks": self.double_clicks, "last_x": self.last.0, "last_y": self.last.1,
            "drag_dx": self.drag_dx, "yaw": self.yaw, "pitch": self.pitch,
            "w_held_ms": self.w_held_ms as u64, "sprint_ms": self.sprint_ms as u64,
            "jumps": self.jumps, "scrolls": self.scrolls, "scroll_y": self.scroll_y,
            "scroll_at_x": self.scroll_at.0, "scroll_at_y": self.scroll_at.1,
            "typed": String::from_utf16_lossy(&self.typed), "ever_active": self.ever_active,
            "real_activations": self.real_activations,
        });
        let tmp = self.path.with_extension("tmp");
        std::fs::write(&tmp, v.to_string()).unwrap();
        let _ = std::fs::rename(&tmp, &self.path);
    }
}

thread_local! {
    static GAME: RefCell<GameState> = RefCell::default();
}

fn lparam_point(lp: LPARAM) -> (i32, i32) {
    ((lp.0 & 0xFFFF) as u16 as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as u16 as i16 as i32)
}

unsafe extern "system" fn game_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    const MK_LBUTTON: usize = 0x0001;
    let p = lparam_point(lp);
    let recorded = GAME.with(|g| {
        let mut g = g.borrow_mut();
        match msg {
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                g.clicks += 1;
                if msg == WM_LBUTTONDBLCLK {
                    g.double_clicks += 1;
                }
                g.last = p;
                g.down_at = p;
                g.prev_move = Some(p);
            }
            WM_RBUTTONDOWN => {
                g.right_clicks += 1;
                g.last = p;
            }
            WM_MOUSEMOVE => {
                if wp.0 & MK_LBUTTON != 0 {
                    g.drag_dx = p.0 - g.down_at.0;
                } else if let Some(prev) = g.prev_move {
                    g.yaw += p.0 - prev.0;
                    g.pitch += p.1 - prev.1;
                }
                g.prev_move = Some(p);
            }
            WM_MOUSEWHEEL => {
                g.scrolls += 1;
                g.scroll_y += ((wp.0 >> 16) as u16 as i16 as i32) / 120;
                // The wheel comes with a screen position.
                let mut at = POINT { x: p.0, y: p.1 };
                let _ = unsafe { ScreenToClient(hwnd, &mut at) };
                g.scroll_at = (at.x, at.y);
            }
            WM_KEYDOWN => match wp.0 {
                0x20 => g.jumps += 1,
                0x57 if g.w_down.is_none() => {
                    let shift = unsafe { GetKeyState(0x10) } < 0;
                    g.w_down = Some((Instant::now(), shift));
                }
                _ => return false,
            },
            WM_KEYUP if wp.0 == 0x57 => {
                if let Some((at, shift)) = g.w_down.take() {
                    let ms = at.elapsed().as_millis();
                    g.w_held_ms += ms;
                    if shift {
                        g.sprint_ms += ms;
                    }
                }
            }
            WM_CHAR if wp.0 >= 0x20 => g.typed.push(wp.0 as u16),
            WM_ACTIVATEAPP if wp.0 != 0 => g.ever_active = true,
            WM_ACTIVATE if wp.0 & 0xFFFF != 0 => g.real_activations += 1,
            _ => return false,
        }
        g.events += 1;
        g.save();
        true
    });
    if recorded {
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }
    match msg {
        WM_PAINT => {
            // Every recorded event visibly changes the picture, so capture changes can be checked.
            let level = [40u32, 220, 110, 250, 160][GAME.with(|g| g.borrow().events) as usize % 5];
            unsafe {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                let brush = CreateSolidBrush(COLORREF(level | (level << 8) | (level << 16)));
                FillRect(hdc, &rc, brush);
                let _ = DeleteObject(brush.into());
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

fn open_window(class: windows::core::PCWSTR, title: &str, x: i32, y: i32, w: i32, h: i32) -> HWND {
    unsafe {
        let instance = GetModuleHandleW(None).unwrap();
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            &HSTRING::from(title),
            WS_OVERLAPPEDWINDOW,
            x,
            y,
            w,
            h,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .unwrap()
    }
}

fn register(class: windows::core::PCWSTR, proc_: windows::Win32::UI::WindowsAndMessaging::WNDPROC) {
    unsafe {
        let wc = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: proc_,
            hInstance: GetModuleHandleW(None).unwrap().into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap(),
            lpszClassName: class,
            ..Default::default()
        };
        assert_ne!(RegisterClassW(&wc), 0);
    }
}

fn pump() {
    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Not a real test: the body of the fixture process. Does nothing in a normal test run.
#[test]
fn fixture_game() {
    let Some(path) = std::env::var_os("ZF_FIXTURE_STATE") else { return };
    // Without this the game is an older one: on a scaled display Windows enlarges its picture and
    // it only knows its unscaled size.
    if std::env::var_os("ZF_FIXTURE_OLD").is_none() {
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }.unwrap();
    }
    let pos: Vec<i32> = std::env::var("ZF_FIXTURE_POS")
        .unwrap()
        .split(',')
        .map(|v| v.parse().unwrap())
        .collect();
    register(w!("ZeroFrameFixtureGame"), Some(game_proc));
    let hwnd = open_window(w!("ZeroFrameFixtureGame"), TITLE, pos[0], pos[1], 480, 360);
    let mut client = RECT::default();
    unsafe { GetClientRect(hwnd, &mut client) }.unwrap();
    GAME.with(|g| {
        let mut g = g.borrow_mut();
        g.path = PathBuf::from(path);
        g.window_id = hwnd.0 as usize as u64;
        g.client = (client.right, client.bottom);
        g.save();
    });
    unsafe {
        // Open behind the user's window, never taking the foreground.
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    }
    pump();
}

// --- The test ------------------------------------------------------------------------------------

struct Game {
    child: Child,
    state: PathBuf,
}

impl Game {
    fn launch(dir: &PathBuf, name: &str, x: i32, y: i32) -> Self {
        Self::launch_with(dir, name, x, y, false)
    }

    /// `old`: a game that does not know about display scaling.
    fn launch_with(dir: &PathBuf, name: &str, x: i32, y: i32, old: bool) -> Self {
        let state = dir.join(format!("{name}.json"));
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "fixture_game", "--nocapture", "--test-threads=1"])
            .env("ZF_FIXTURE_STATE", &state)
            .env("ZF_FIXTURE_POS", format!("{x},{y}"));
        if old {
            command.env("ZF_FIXTURE_OLD", "1");
        }
        let child = command.spawn().unwrap();
        for _ in 0..200 {
            if state.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(500));
        Self { child, state }
    }

    fn read(&self) -> Value {
        std::thread::sleep(Duration::from_millis(250));
        serde_json::from_str(&std::fs::read_to_string(&self.state).unwrap()).unwrap()
    }

    fn window_id(&self) -> u64 {
        self.read()["window_id"].as_u64().unwrap()
    }
}

impl Drop for Game {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

unsafe extern "system" fn user_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

/// The window the "user" is working in, covering both games. Returns its handle.
fn open_user_window() -> u64 {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        register(w!("ZeroFrameFixtureUser"), Some(user_proc));
        let hwnd = open_window(w!("ZeroFrameFixtureUser"), "ZeroFrame Live Test User", 20, 60, 760, 600);
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
            let _ = SetForegroundWindow(hwnd);
        }
        tx.send(hwnd.0 as usize as u64).unwrap();
        pump();
    });
    let id = rx.recv().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    id
}

fn hwnd(id: u64) -> HWND {
    HWND(id as usize as *mut _)
}

fn foreground() -> u64 {
    unsafe { GetForegroundWindow() }.0 as usize as u64
}

async fn act(platform: &Arc<dyn DesktopPlatform>, target: &CaptureTarget, script: &str) -> BatchOutcome {
    let res = act_in(platform, target, script, ExecutionMode::Background).await;
    assert!(res.outcomes.iter().all(|o| o.ok), "{res:?}");
    res
}

async fn act_in(
    platform: &Arc<dyn DesktopPlatform>,
    target: &CaptureTarget,
    script: &str,
    mode: ExecutionMode,
) -> BatchOutcome {
    let frame = platform.capture(target, 1280, 75).await.unwrap();
    let ctx = ExecutionContext {
        mode,
        coord_space: CoordSpace::Norm1000,
        cursor_speed: CursorSpeed::Fast,
        typing_interval_us: 250,
        target: target.clone(),
        max_image_width: 1280,
        jpeg_quality: 75,
        mapping: frame.mapping,
        watch: Default::default(),
    };
    let actions = parse_script(script).unwrap();
    let res = execute_batch(
        platform,
        &ctx,
        &actions,
        &mut WaitBudget::zero(),
        &AtomicBool::new(false),
        1,
        None,
    )
    .await;
    println!("after `{}`: foreground {:#x}", script.replace('\n', " | "), foreground());
    res
}

fn f(v: &Value, key: &str) -> f64 {
    v[key].as_f64().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn covered_same_named_window_is_driven_without_disturbing_the_user() {
    if std::env::var_os("ZEROFRAME_LIVE").is_none() {
        eprintln!("skipped: set ZEROFRAME_LIVE=1 to run against the real desktop");
        return;
    }
    let dir = std::env::temp_dir().join(format!("zf-live-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    let platform = native_platform().unwrap();
    let game = Game::launch(&dir, "target", 100, 150);
    let twin = Game::launch(&dir, "twin", 160, 200);
    // Opened last so it covers both games, like a user working in front of a test run.
    let user = open_user_window();
    let id = game.window_id();
    // Park the real cursor away from every window, so only ZeroFrame's input can reach the games.
    unsafe {
        let _ = SetCursorPos(GetSystemMetrics(SM_CXSCREEN) - 4, GetSystemMetrics(SM_CYSCREEN) - 4);
    }
    std::thread::sleep(Duration::from_millis(200));

    let user_front = foreground();
    println!("foreground before: {user_front:#x} (user window {user:#x}), game {id:#x}");
    assert_ne!(user_front, id, "the game must start in the background");
    let user_cursor = platform.cursor_position().unwrap();

    // Two windows share the title: refuse to guess.
    let by_title = CaptureTarget::WindowTitle(TITLE.into());
    let err = bind_target(&platform, &by_title, ExecutionMode::Background)
        .await
        .unwrap_err();
    assert!(
        matches!(err.downcast_ref(), Some(PlatformError::AmbiguousTarget(_))),
        "{err}"
    );
    println!("{err}\n");

    let target = bind_target(&platform, &CaptureTarget::WindowId(id), ExecutionMode::Background)
        .await
        .unwrap();

    // Every primitive, checked against what the game process received.
    let res = act(&platform, &target, "click 500 500").await;
    assert_eq!(res.screen_changed, Some(true), "capture of a covered window must be live");
    let s = game.read();
    assert_eq!(f(&s, "clicks"), 1.0, "exactly one click: {s}");
    let bounds = platform
        .list_windows()
        .unwrap()
        .into_iter()
        .find(|w| w.window_id == id)
        .unwrap()
        .bounds;
    let mut origin = POINT::default();
    let _ = unsafe { ClientToScreen(hwnd(id), &mut origin) };
    let expect = |fx: f64, fy: f64| {
        (
            bounds.x.round() + (fx * bounds.width).round() - origin.x as f64,
            bounds.y.round() + (fy * bounds.height).round() - origin.y as f64,
        )
    };
    let (ex, ey) = expect(0.5, 0.5);
    assert!((f(&s, "last_x") - ex).abs() <= 1.0 && (f(&s, "last_y") - ey).abs() <= 1.0, "expected ({ex},{ey}): {s}");

    act(&platform, &target, "double 300 600\nright 700 600").await;
    let s = game.read();
    assert_eq!((f(&s, "clicks"), f(&s, "double_clicks"), f(&s, "right_clicks")), (3.0, 1.0, 1.0), "{s}");

    let before = game.read();
    act(&platform, &target, "hold w+shift 1500\naim 240 -20 12\npress space").await;
    let s = game.read();
    assert!((f(&s, "sprint_ms") - 1500.0).abs() < 120.0, "Shift must be seen as held while W is down: {s}");
    assert_eq!(f(&s, "yaw") - f(&before, "yaw"), 240.0, "{s}");
    assert_eq!(f(&s, "pitch") - f(&before, "pitch"), -20.0, "{s}");
    assert_eq!(f(&s, "jumps"), 1.0, "{s}");

    act(&platform, &target, "drag 200 400 600 400 200\nscroll down at 500 500\ntype \"你好 zf\"").await;
    let s = game.read();
    assert!((f(&s, "drag_dx") - bounds.width * 0.4).abs() <= 2.0, "{s}");
    assert!(f(&s, "scroll_y") < 0.0, "{s}");
    assert!(s["typed"].as_str().unwrap().ends_with("你好 zf"), "{s}");

    // The user keeps their cursor and their window; the twin saw nothing at all.
    assert_eq!(platform.cursor_position().unwrap(), user_cursor);
    assert_eq!(foreground(), user_front, "foreground window changed");
    assert_eq!(f(&s, "real_activations"), 0.0, "the game was really activated: {s}");
    let t = twin.read();
    for key in ["clicks", "yaw", "jumps", "w_held_ms", "scrolls"] {
        assert_eq!(f(&t, key), 0.0, "twin received `{key}`: {t}");
    }
    assert_eq!(t["typed"], "");

    // A minimized game is restored behind the user's window when a session binds to it.
    let clicks_before = f(&game.read(), "clicks");
    unsafe {
        let _ = ShowWindow(hwnd(id), SW_SHOWMINNOACTIVE);
    }
    std::thread::sleep(Duration::from_millis(500));
    assert!(unsafe { IsIconic(hwnd(id)) }.as_bool());
    let restored = bind_target(&platform, &CaptureTarget::WindowId(id), ExecutionMode::Background)
        .await
        .unwrap();
    assert!(!unsafe { IsIconic(hwnd(id)) }.as_bool(), "window was not restored");
    act(&platform, &restored, "click 500 500").await;
    assert_eq!(f(&game.read(), "clicks"), clicks_before + 1.0, "click after restore");
    assert_eq!(foreground(), user_front, "restoring took the foreground");
    assert_eq!(f(&game.read(), "real_activations"), 0.0, "restoring activated the game");
    assert_eq!(platform.cursor_position().unwrap(), user_cursor);

    // Foreground mode: what the safety guard sees must match the real desktop.
    let game_pid = platform
        .list_windows()
        .unwrap()
        .into_iter()
        .find(|w| w.window_id == id)
        .unwrap()
        .pid;
    let me = std::process::id();
    let inside = Point::new(bounds.x + bounds.width / 2.0, bounds.y + bounds.height / 2.0);
    assert_eq!(platform.foreground_pid(), Some(me), "the user's window is in front");
    assert_eq!(platform.window_at(inside).unwrap(), Some((user, me)), "the user's window covers the game");
    let fg = act_in(&platform, &restored, "click 500 500", ExecutionMode::Foreground).await;
    assert!(fg.outcomes[0].ok, "{fg:?}");
    assert_eq!(platform.foreground_pid(), Some(game_pid), "foreground mode brings the game forward");
    assert_eq!(platform.window_at(inside).unwrap(), Some((id, game_pid)));
    assert_eq!(f(&game.read(), "clicks"), clicks_before + 2.0, "foreground click");
    // Another window floats over the game: the click is refused and nothing is sent.
    unsafe {
        let _ = SetWindowPos(hwnd(user), Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    }
    std::thread::sleep(Duration::from_millis(200));
    let blocked = act_in(&platform, &restored, "click 500 500", ExecutionMode::Foreground).await;
    assert!(blocked.outcomes[0].blocked, "{blocked:?}");
    assert_eq!(f(&game.read(), "clicks"), clicks_before + 2.0, "a covered click must not be sent");
    unsafe {
        let _ = SetWindowPos(hwnd(user), Some(HWND_NOTOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    }

    // The game's window grows: the next picture is the whole window, not cut off at its old size.
    let old = platform.capture(&restored, 1280, 75).await.unwrap().window.unwrap().bounds;
    unsafe {
        let (w, h) = (old.width as i32 + 260, old.height as i32 + 60);
        let _ = SetWindowPos(hwnd(id), Some(HWND_NOTOPMOST), 0, 0, w, h, SWP_NOMOVE | SWP_NOACTIVATE);
    }
    std::thread::sleep(Duration::from_millis(400));
    let grown = platform.capture(&restored, 1280, 75).await.unwrap();
    let now = grown.window.as_ref().unwrap().bounds;
    assert!(now.width > old.width + 100.0, "{old:?} -> {now:?}");
    let (picture, window) = (grown.width as f64 / grown.height as f64, now.width / now.height);
    assert!((picture - window).abs() < 0.03, "picture {}x{} of a window {now:?}", grown.width, grown.height);

    // The bound game exits: the same-named twin must not inherit the session.
    drop(game);
    std::thread::sleep(Duration::from_millis(300));
    let err = platform.capture(&target, 1280, 75).await.unwrap_err();
    assert!(matches!(err, PlatformError::TargetNotFound(_)), "{err}");
    println!("game saw: {s}");

    // An older game that Windows enlarges on a scaled display gets everything where it was aimed,
    // in its own coordinates. (On an unscaled display this is just another game.)
    // Foreground mode left the real cursor where this window opens: Windows would tell it so.
    unsafe {
        let _ = SetCursorPos(GetSystemMetrics(SM_CXSCREEN) - 4, GetSystemMetrics(SM_CYSCREEN) - 4);
    }
    std::thread::sleep(Duration::from_millis(200));
    let game = Game::launch_with(&dir, "old", 100, 150, true);
    let id = game.window_id();
    unsafe {
        let _ = SetForegroundWindow(hwnd(user));
    }
    let target = bind_target(&platform, &CaptureTarget::WindowId(id), ExecutionMode::Background).await.unwrap();
    let bounds = platform.list_windows().unwrap().into_iter().find(|w| w.window_id == id).unwrap().bounds;
    let (mut origin, mut area) = (POINT::default(), RECT::default());
    unsafe {
        let _ = ClientToScreen(hwnd(id), &mut origin);
        GetClientRect(hwnd(id), &mut area).unwrap();
    }
    let s = game.read();
    let scale = area.right as f64 / f(&s, "client_w");
    println!("old game: {bounds:?}, enlarged {scale:.2} times");
    let expect = |fx: f64, fy: f64| {
        ((bounds.x + fx * bounds.width - origin.x as f64) / scale, (bounds.y + fy * bounds.height - origin.y as f64) / scale)
    };
    let close = |s: &Value, x: &str, y: &str, at: (f64, f64)| {
        assert!((f(s, x) - at.0).abs() <= 1.5 && (f(s, y) - at.1).abs() <= 1.5, "expected {at:?} in {x}, {y}: {s}");
    };
    for (x, y) in [(500, 500), (100, 200), (900, 900)] {
        act(&platform, &target, &format!("click {x} {y}")).await;
        close(&game.read(), "last_x", "last_y", expect(x as f64 / 1000.0, y as f64 / 1000.0));
    }
    act(&platform, &target, "scroll down at 700 400").await;
    close(&game.read(), "scroll_at_x", "scroll_at_y", expect(0.7, 0.4));
    act(&platform, &target, "drag 200 400 600 400 200").await;
    let s = game.read();
    assert!((f(&s, "drag_dx") - bounds.width * 0.4 / scale).abs() <= 2.0, "{s}");
    // Turning the camera goes on past the window's edge.
    act(&platform, &target, "move 500 500").await;
    let before = f(&game.read(), "yaw");
    act(&platform, &target, "aim 1500 0 12").await;
    let s = game.read();
    assert!((f(&s, "yaw") - before - 1500.0 / scale).abs() <= 2.0, "yaw was {before}: {s}");
    let _ = std::fs::remove_dir_all(&dir);
}
