//! Live check on a real macOS desktop: drive a covered, never-activated window and assert on what the
//! game process itself received, while the user's cursor and frontmost window stay put.
//!
//! Needs Screen Recording + Accessibility permission, so it is opt-in:
//!   ZEROFRAME_LIVE=1 cargo test -p zeroframe-engine --test live_background_macos -- --nocapture
#![cfg(target_os = "macos")]

use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use serde_json::Value;
use zeroframe_core::{
    CaptureTarget, CoordSpace, CursorSpeed, ExecutionMode, TargetWindow, WaitBudget,
};
use zeroframe_dsl::parse_script;
use zeroframe_engine::{BatchOutcome, ExecutionContext, bind_target, execute_batch};
use zeroframe_platform::{DesktopPlatform, PlatformError, native_platform};

const TITLE: &str = "ZeroFrame Live Test Game";

struct Game {
    child: Child,
    state: PathBuf,
}

impl Game {
    fn launch(bin: &PathBuf, dir: &PathBuf, name: &str, x: u32, y: u32) -> Self {
        let state = dir.join(format!("{name}.json"));
        let child = Command::new(bin)
            .args([TITLE, state.to_str().unwrap(), &x.to_string(), &y.to_string()])
            .spawn()
            .unwrap();
        for _ in 0..100 {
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

async fn act(platform: &Arc<dyn DesktopPlatform>, target: &CaptureTarget, script: &str) -> BatchOutcome {
    let frame = platform.capture(target, 1280, 75).await.unwrap();
    let ctx = ExecutionContext {
        mode: ExecutionMode::Background,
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
    assert!(res.outcomes.iter().all(|o| o.ok), "{res:?}");
    res
}

fn front(platform: &Arc<dyn DesktopPlatform>) -> Option<TargetWindow> {
    platform.list_windows().unwrap().into_iter().find(|w| w.is_focused)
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
    let bin = dir.join("canvas_game");
    let src = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../zeroframe-platform/tests/fixtures/canvas_game.m"
    );
    assert!(
        Command::new("clang")
            .args(["-fobjc-arc", "-O2", "-framework", "Cocoa", src, "-o"])
            .arg(&bin)
            .status()
            .unwrap()
            .success()
    );
    let game = Game::launch(&bin, &dir, "target", 100, 300);
    let twin = Game::launch(&bin, &dir, "twin", 160, 240);

    let platform = native_platform().unwrap();
    let user_front = front(&platform).expect("some window is in front");
    assert_ne!(user_front.title, TITLE, "the game must start in the background");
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

    let id = game.window_id();
    let target = bind_target(&platform, &CaptureTarget::WindowId(id), ExecutionMode::Background)
        .await
        .unwrap();

    // Every primitive, checked against what the game process received.
    let res = act(&platform, &target, "click 500 500").await;
    assert_eq!(res.screen_changed, Some(true), "capture of a covered window must be live");
    let s = game.read();
    assert_eq!(f(&s, "clicks"), 1.0, "exactly one click, none leaked by priming: {s}");
    let bounds = platform
        .list_windows()
        .unwrap()
        .into_iter()
        .find(|w| w.window_id == id)
        .unwrap()
        .bounds;
    let title_bar = bounds.height - 480.0;
    let (ex, ey) = (bounds.width * 0.5, bounds.height * 0.5 - title_bar);
    assert!((f(&s, "last_x") - ex).abs() <= 1.0 && (f(&s, "last_y") - ey).abs() <= 1.0, "{s}");

    act(&platform, &target, "double 300 600\nright 700 600").await;
    let s = game.read();
    assert_eq!((f(&s, "clicks"), f(&s, "double_clicks"), f(&s, "right_clicks")), (3.0, 1.0, 1.0), "{s}");

    let before = game.read();
    act(&platform, &target, "hold w+shift 1500\naim 240 -20 12\npress space").await;
    let s = game.read();
    assert!((f(&s, "sprint_ms") - 1500.0).abs() < 60.0, "{s}");
    assert_eq!(f(&s, "yaw") - f(&before, "yaw"), 240.0, "{s}");
    assert_eq!(f(&s, "pitch") - f(&before, "pitch"), -20.0, "{s}");
    assert_eq!(f(&s, "jumps"), 1.0, "{s}");

    act(&platform, &target, "drag 200 400 600 400 200\nscroll down at 500 500\ntype \"你好 zf\"").await;
    let s = game.read();
    assert!((f(&s, "drag_dx") - bounds.width * 0.4).abs() <= 1.0, "{s}");
    assert!(f(&s, "scroll_y") < 0.0, "{s}");
    assert!(s["typed"].as_str().unwrap().ends_with("你好 zf"), "{s}");

    // The user keeps their cursor and their window; the twin saw nothing at all.
    assert_eq!(platform.cursor_position().unwrap(), user_cursor);
    let now_front = front(&platform).unwrap();
    assert_eq!(now_front.window_id, user_front.window_id, "front window changed: {now_front:?}");
    let t = twin.read();
    for key in ["clicks", "yaw", "jumps", "w_held_ms", "scrolls"] {
        assert_eq!(f(&t, key), 0.0, "twin received `{key}`: {t}");
    }
    assert_eq!(t["typed"], "");

    // The bound game exits: the twin must not inherit the session.
    drop(game);
    let err = platform.capture(&target, 1280, 75).await.unwrap_err();
    assert!(matches!(err, PlatformError::TargetNotFound(_)), "{err}");
    println!("game saw: {s}");
    let _ = std::fs::remove_dir_all(&dir);
}
