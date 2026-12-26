//! Results must reflect what the screen really did: waits after input are not shortened, background
//! animation is not mistaken for a reaction, `done` and `assert` are not passes by themselves, and
//! foreground input never lands in another app.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::stream;
use zeroframe_core::{CaptureTarget, CoordSpace, ExecutionMode, Rect, WaitBudget};
use zeroframe_dsl::{Action, parse_script};
use zeroframe_engine::{AgentRunner, ExecutionContext, RunOptions, bind_target, execute_batch};
use zeroframe_platform::DesktopPlatform;
use zeroframe_platform::mock::MockPlatform;
use zeroframe_providers::{AuthMode, TextStream, VisionProvider, VisionRequest};

/// Replies to the agent and to the reviewer from separate scripts, and keeps every request.
struct Scripted {
    agent: Vec<&'static str>,
    reviewer: Vec<&'static str>,
    turns: Mutex<(usize, usize)>,
    requests: Mutex<Vec<VisionRequest>>,
    /// How long the agent thinks before each reply; the runner watches the screen meanwhile.
    think: Duration,
    /// How many requests had been made when it was asked to get ready.
    prepared_at: Mutex<Vec<usize>>,
    /// Called with the agent's turn (from 0) when its request arrives.
    on_turn: Option<Box<dyn Fn(usize) + Send + Sync>>,
}

impl Scripted {
    fn new(agent: Vec<&'static str>, reviewer: Vec<&'static str>) -> Arc<Self> {
        Self::with(agent, reviewer, 0, None)
    }

    fn thinking(agent: Vec<&'static str>, think_ms: u64, on_turn: Option<Box<dyn Fn(usize) + Send + Sync>>) -> Arc<Self> {
        Self::with(agent, vec![], think_ms, on_turn)
    }

    fn with(
        agent: Vec<&'static str>,
        reviewer: Vec<&'static str>,
        think_ms: u64,
        on_turn: Option<Box<dyn Fn(usize) + Send + Sync>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            agent,
            reviewer,
            turns: Mutex::new((0, 0)),
            requests: Mutex::new(Vec::new()),
            prepared_at: Mutex::new(Vec::new()),
            think: Duration::from_millis(think_ms),
            on_turn,
        })
    }

    fn agent_prompts(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| !is_review(r))
            .map(|r| r.user.clone())
            .collect()
    }

    fn reviews(&self) -> usize {
        self.requests.lock().unwrap().iter().filter(|r| is_review(r)).count()
    }
}

fn is_review(r: &VisionRequest) -> bool {
    r.system.contains("experienced QA reviewer")
}

#[async_trait]
impl VisionProvider for Scripted {
    fn id(&self) -> &str {
        "scripted"
    }
    fn model(&self) -> &str {
        "scripted"
    }
    fn coord_space(&self) -> CoordSpace {
        CoordSpace::Norm1000
    }
    fn auth_mode(&self) -> AuthMode {
        AuthMode::Local
    }
    async fn prepare(&self) {
        self.prepared_at.lock().unwrap().push(self.requests.lock().unwrap().len());
    }
    async fn stream(&self, req: VisionRequest) -> zeroframe_providers::Result<TextStream> {
        let review = is_review(&req);
        self.requests.lock().unwrap().push(req);
        let (reply, turn) = {
            let mut t = self.turns.lock().unwrap();
            let (script, i) = if review {
                (&self.reviewer, &mut t.1)
            } else {
                (&self.agent, &mut t.0)
            };
            let r = script.get(*i).or(script.last()).copied().unwrap_or("");
            *i += 1;
            (r, *i - 1)
        };
        if !review && let Some(hook) = &self.on_turn {
            hook(turn);
        }
        if review || self.think.is_zero() {
            return Ok(Box::pin(stream::iter([Ok(reply.to_string())])));
        }
        let think = self.think;
        Ok(Box::pin(stream::once(async move {
            tokio::time::sleep(think).await;
            Ok(reply.to_string())
        })))
    }
}

fn opts(task: &str) -> RunOptions {
    RunOptions {
        task: task.into(),
        target: CaptureTarget::WindowTitle("DemoGame".into()),
        max_steps: 8,
        settle_timeout_ms: 100,
        ..Default::default()
    }
}

async fn context(platform: &Arc<dyn DesktopPlatform>, mode: ExecutionMode) -> ExecutionContext {
    let target = bind_target(platform, &CaptureTarget::WindowTitle("DemoGame".into()), mode)
        .await
        .unwrap();
    let frame = platform.capture(&target, 1280, 70).await.unwrap();
    ExecutionContext {
        mode,
        coord_space: CoordSpace::Norm1000,
        cursor_speed: zeroframe_core::CursorSpeed::Fast,
        typing_interval_us: 0,
        target,
        max_image_width: 1280,
        jpeg_quality: 70,
        mapping: frame.mapping,
        watch: Default::default(),
    }
}

fn script(s: &str) -> Vec<Action> {
    parse_script(s).unwrap()
}

#[tokio::test]
async fn model_latency_never_shortens_a_wait_after_input() {
    let platform: Arc<dyn DesktopPlatform> = Arc::new(MockPlatform::new());
    let ctx = context(&platform, ExecutionMode::Background).await;
    let stop = AtomicBool::new(false);

    // 3 s of model latency was "spent" before these actions arrived.
    let mut credit = WaitBudget::from_elapsed(Duration::from_millis(3000));
    let started = Instant::now();
    let res = execute_batch(&platform, &ctx, &script("click 500 500\nwait 300"), &mut credit, &stop, 1, None).await;
    assert_eq!(res.outcomes[1].wait_saved_ms, 0, "{res:#?}");
    assert!(started.elapsed() >= Duration::from_millis(300));

    // Before any input the latency still covers the wait.
    let mut credit = WaitBudget::from_elapsed(Duration::from_millis(3000));
    let res = execute_batch(&platform, &ctx, &script("wait 300\nclick 500 500"), &mut credit, &stop, 1, None).await;
    assert_eq!(res.outcomes[0].wait_saved_ms, 300, "{res:#?}");
}

#[tokio::test]
async fn wait_change_ignores_background_animation() {
    let mock = Arc::new(MockPlatform::new());
    mock.set_animated(true);
    let platform: Arc<dyn DesktopPlatform> = mock.clone();
    let ctx = context(&platform, ExecutionMode::Background).await;
    let stop = AtomicBool::new(false);

    // The click does nothing; only the title animation moves.
    mock.set_frozen(true);
    let mut credit = WaitBudget::zero();
    let res = execute_batch(&platform, &ctx, &script("click 500 500\nwait_change 1200"), &mut credit, &stop, 1, None).await;
    let wait = &res.outcomes[1];
    assert!(wait.note.as_deref().unwrap().starts_with("TIMED OUT"), "{res:#?}");
    assert!(wait.exec_ms >= 1100, "{res:#?}");
    assert_eq!(res.screen_changed, Some(false), "{res:#?}");

    // The click really changes the screen: seen well before the timeout despite the animation.
    // (Generous bound: debug-build mock captures are slow on shared CI machines.)
    mock.set_frozen(false);
    let res = execute_batch(&platform, &ctx, &script("click 500 500\nwait_change 5000"), &mut credit, &stop, 1, None).await;
    let wait = &res.outcomes[1];
    assert!(wait.note.as_deref().unwrap().starts_with("screen changed"), "{res:#?}");
    assert!(wait.exec_ms < 3000, "{res:#?}");
}

#[tokio::test]
async fn wait_stable_settles_on_a_looping_animation() {
    let mock = Arc::new(MockPlatform::new());
    mock.set_animated(true);
    let platform: Arc<dyn DesktopPlatform> = mock.clone();
    let ctx = context(&platform, ExecutionMode::Background).await;
    let stop = AtomicBool::new(false);
    let mut credit = WaitBudget::zero();
    let res = execute_batch(&platform, &ctx, &script("click 500 500\nwait_stable 8000"), &mut credit, &stop, 1, None).await;
    let wait = &res.outcomes[1];
    assert!(wait.note.as_deref().unwrap().starts_with("screen settled"), "{res:#?}");
    assert!(wait.exec_ms < 5000, "{res:#?}");
}

#[tokio::test]
async fn freeze_is_reported_when_input_stops_having_an_effect_on_an_animated_screen() {
    let mock = Arc::new(MockPlatform::new());
    mock.set_animated(true);
    let m = mock.clone();
    // The first click works, then the game hangs.
    let provider = Scripted::thinking(vec!["click 500 500\n"], 0, Some(Box::new(move |turn| m.set_frozen(turn > 0))));
    let runner = AgentRunner::new(mock.clone(), provider.clone());
    let report = runner
        .run(
            RunOptions {
                freeze_threshold_steps: 3,
                max_steps: 6,
                ..opts("press start")
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
    assert!(!report.passed && !report.inconclusive, "{report:#?}");
    assert!(report.anomalies.iter().any(|a| a.contains("freeze")), "{report:#?}");
    assert!(provider.agent_prompts()[2].contains("reacted to your last inputs: NO"));

    // The same animation with input that works is not a freeze.
    let mock = Arc::new(MockPlatform::new());
    mock.set_animated(true);
    let provider = Scripted::new(vec!["click 500 500\n"], vec![]);
    let report = AgentRunner::new(mock, provider.clone())
        .run(
            RunOptions {
                freeze_threshold_steps: 3,
                max_steps: 5,
                ..opts("press start")
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
    assert!(!report.anomalies.iter().any(|a| a.contains("freeze")), "{report:#?}");
    assert!(provider.agent_prompts()[1].contains("reacted to your last inputs: yes"));
}

#[tokio::test]
async fn done_in_the_same_reply_as_input_is_refused() {
    let mock = Arc::new(MockPlatform::new());
    let provider = Scripted::new(
        vec!["click 500 500\ndone \"settings saved\"\nclick 10 10\n", "done \"settings saved\"\n"],
        vec!["pass 1 #1 \"saved toast visible\"\n"],
    );
    let report = AgentRunner::new(mock.clone(), provider.clone())
        .run(opts("save settings"), Arc::new(AtomicBool::new(false)))
        .await
        .unwrap();
    assert!(report.passed, "{report:#?}");
    assert_eq!(report.total_steps, 2);
    assert_eq!(provider.reviews(), 1);
    let second = &provider.agent_prompts()[1];
    assert!(second.contains("REJECTED: the same reply sent input"), "{second}");
    // Nothing after the refused `done` was executed.
    let clicks = mock.recorded_events().iter().filter(|e| e.contains("Click {")).count();
    assert_eq!(clicks, 1);
}

#[tokio::test]
async fn every_expectation_must_be_confirmed_on_screen() {
    let mock = Arc::new(MockPlatform::new());
    let provider = Scripted::new(
        vec!["done \"volume muted\"\n"],
        // Expectation 2 is never confirmed.
        vec!["pass 1 #1 \"settings menu open\"\nfail 2 #1 \"slider still at 80\"\n", "pass 1 #1 \"menu open\"\n"],
    );
    let report = AgentRunner::new(mock, provider.clone())
        .run(
            RunOptions {
                expectations: vec!["Settings menu is open".into(), "Volume slider is at 0".into()],
                ..opts("mute the game")
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
    assert!(!report.passed, "{report:#?}");
    assert_eq!(provider.reviews(), 3, "fails after three refused done claims");
    assert!(report.summary.contains("Volume slider is at 0"), "{}", report.summary);
    assert_eq!(report.verification.len(), 2);
    assert!(report.verification[0].passed());
    assert_eq!(report.verification[1].verdict, "unsure");
    let prompts = provider.agent_prompts();
    assert!(prompts[1].contains("REJECTED by the reviewer") && prompts[1].contains("slider still at 80"));
    // In the end nothing shows the game at fault.
    assert!(report.inconclusive, "{report:#?}");
    let junit = zeroframe_core::render_run_junit_xml(&report);
    assert!(junit.contains("<error") && junit.contains("Volume slider is at 0"), "{junit}");
}

#[tokio::test]
async fn results_and_timeouts_reach_the_model() {
    let mock = Arc::new(MockPlatform::new());
    mock.set_frozen(true);
    let provider = Scripted::new(vec!["click 500 500\nwait_change 300\n", "fail \"stuck\"\n"], vec![]);
    let _ = AgentRunner::new(mock, provider.clone())
        .run(opts("open the map"), Arc::new(AtomicBool::new(false)))
        .await
        .unwrap();
    let second = &provider.agent_prompts()[1];
    assert!(second.contains("click 500 500 -> sent"), "{second}");
    assert!(second.contains("wait_change 300 -> TIMED OUT"), "{second}");
}

#[tokio::test]
async fn foreground_input_is_never_sent_to_another_app() {
    let mock = Arc::new(MockPlatform::new());
    let platform: Arc<dyn DesktopPlatform> = mock.clone();
    let ctx = context(&platform, ExecutionMode::Foreground).await;
    let stop = AtomicBool::new(false);
    let mut credit = WaitBudget::zero();

    // The user's chat app is in front and the OS refuses to switch.
    mock.set_front_pid(Some(999));
    mock.set_refuse_focus(true);
    let res = execute_batch(&platform, &ctx, &script("type \"hello\""), &mut credit, &stop, 1, None).await;
    let out = &res.outcomes[0];
    assert!(out.blocked && !out.ok, "{res:#?}");
    assert!(out.error.as_deref().unwrap().contains("not the active window"), "{res:#?}");
    assert!(!mock.recorded_events().iter().any(|e| e.starts_with("type")));

    // Switching works: input goes through.
    mock.set_refuse_focus(false);
    let res = execute_batch(&platform, &ctx, &script("type \"hello\""), &mut credit, &stop, 1, None).await;
    assert!(res.outcomes[0].ok, "{res:#?}");
    assert!(mock.recorded_events().iter().any(|e| e.starts_with("type")));

    // Another window covers the left half: clicks there are refused, the right half is fine.
    mock.set_cover(Some((Rect::new(0.0, 0.0, 640.0, 720.0), 77, 999)));
    let res = execute_batch(&platform, &ctx, &script("click 100 500"), &mut credit, &stop, 1, None).await;
    assert!(res.outcomes[0].blocked, "{res:#?}");
    assert!(res.outcomes[0].error.as_deref().unwrap().contains("covered"), "{res:#?}");
    let res = execute_batch(&platform, &ctx, &script("click 900 500"), &mut credit, &stop, 1, None).await;
    assert!(res.outcomes[0].ok, "{res:#?}");
    let clicks = mock.recorded_events().iter().filter(|e| e.starts_with("click")).count();
    assert_eq!(clicks, 1);
}

#[tokio::test]
async fn a_refused_foreground_input_stops_the_run() {
    let mock = Arc::new(MockPlatform::new());
    mock.set_front_pid(Some(999));
    mock.set_refuse_focus(true);
    let provider = Scripted::new(vec!["click 500 500\n"], vec![]);
    let stop = Arc::new(AtomicBool::new(false));
    let report = AgentRunner::new(mock.clone(), provider.clone())
        .run(
            RunOptions {
                mode: ExecutionMode::Foreground,
                ..opts("press start")
            },
            stop.clone(),
        )
        .await
        .unwrap();
    assert!(!report.passed);
    assert_eq!(report.total_steps, 1);
    assert!(report.summary.starts_with("Stopped for safety"), "{}", report.summary);
    assert!(!mock.recorded_events().iter().any(|e| e.starts_with("click")));
    assert!(!stop.load(Ordering::Relaxed));
}

#[tokio::test]
async fn the_reviewer_sees_the_runs_screens_in_time_order() {
    let mock = Arc::new(MockPlatform::new());
    let provider = Scripted::new(
        vec!["click 500 500\ncheckpoint \"shop_open\"\n", "press esc\n", "done \"shop opened and closed\"\n"],
        vec!["pass 1 #2,#3 \"shop dialog in #2, closed again in #3\"\n"],
    );
    let report = AgentRunner::new(mock, provider.clone())
        .run(
            RunOptions {
                expectations: vec!["The shop opens, and closing it returns to the main screen".into()],
                ..opts("open and close the shop")
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
    assert!(report.passed, "{report:#?}");
    // The report keeps the tester's checkpoint name; the reviewer never saw it.
    assert_eq!(
        report.verification[0].frames,
        vec!["#2 steps 1-2 (checkpoint \"shop_open\")", "#3 now (same picture since step 3)"]
    );
    let review = provider.requests.lock().unwrap().iter().find(|r| is_review(r)).cloned().unwrap();
    assert!(review.user.contains("#1 step 1\n"), "{}", review.user);
    assert!(review.user.contains("#2 steps 1-2: "), "{}", review.user);
    assert!(review.user.contains("#3 now (same picture since step 3): "), "{}", review.user);
    assert!(review.user.contains("% of the picture differs from #1"), "{}", review.user);
    assert!(review.user.contains("step 1: click 500 500"), "{}", review.user);
    assert!(review.user.contains("step 2: press esc"), "{}", review.user);
    for words in ["shop_open", "shop opened and closed", "checkpoint", "claim"] {
        assert!(!review.user.contains(words), "the tester's words `{words}` reached the reviewer: {}", review.user);
    }
    let sheet = image::load_from_memory(&review.images[0]).unwrap();
    // Three screenshots, as large as they fit.
    assert!(sheet.height() > sheet.width() && sheet.height() <= 1568, "{}x{}", sheet.width(), sheet.height());
}

#[tokio::test]
async fn a_checkpoint_without_its_screenshot_is_a_failure() {
    let platform: Arc<dyn DesktopPlatform> = Arc::new(MockPlatform::new());
    let ctx = context(&platform, ExecutionMode::Background).await;
    let dir = std::env::temp_dir().join(format!("zf-cp-{}", uuid::Uuid::new_v4()));
    let mut rec = zeroframe_core::TestTraceRecorder::create(&dir, "run").unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let out = zeroframe_engine::execute_action(
        &platform,
        &ctx,
        &script("checkpoint \"lobby\"")[0],
        &mut WaitBudget::zero(),
        &AtomicBool::new(false),
        1,
        Some(&mut rec),
    )
    .await;
    assert!(!out.ok, "{out:#?}");
    assert!(out.error.as_deref().unwrap().contains("could not be saved"), "{out:#?}");
    assert!(out.keyframe.is_none());
}

#[tokio::test]
async fn foreground_clicks_need_the_target_itself_under_the_point() {
    let mock = Arc::new(MockPlatform::new());
    let platform: Arc<dyn DesktopPlatform> = mock.clone();
    let ctx = context(&platform, ExecutionMode::Foreground).await;
    let stop = AtomicBool::new(false);
    let mut credit = WaitBudget::zero();

    // Another window of the game's own process lies on top.
    mock.set_cover(Some((Rect::new(0.0, 0.0, 1280.0, 720.0), 555, 4242)));
    let res = execute_batch(&platform, &ctx, &script("click 500 500"), &mut credit, &stop, 1, None).await;
    assert!(res.outcomes[0].blocked, "{res:#?}");
    assert!(res.outcomes[0].error.as_deref().unwrap().contains("another window of the same app"), "{res:#?}");

    // Nothing at the point takes clicks: refuse rather than guess.
    mock.set_cover(None);
    let mut small = MockPlatform::window(1001, 4242, "DemoGame - BlackBox Test Window");
    small.bounds = Rect::new(0.0, 0.0, 100.0, 100.0);
    mock.set_windows(vec![small]);
    let res = execute_batch(&platform, &ctx, &script("click 500 500"), &mut credit, &stop, 1, None).await;
    assert!(res.outcomes[0].blocked, "{res:#?}");
    assert!(!mock.recorded_events().iter().any(|e| e.starts_with("click")));
}

#[tokio::test]
async fn a_failed_before_each_stops_the_case_before_it_starts() {
    let yaml = r#"
name: "setup"
window: "DemoGame"
mode: foreground
before_each:
  - click 500 500
cases:
  - name: "needs the lobby"
    kind: ai
    task: "Open the shop"
"#;
    let mock = Arc::new(MockPlatform::new());
    mock.set_front_pid(Some(999));
    mock.set_refuse_focus(true);
    let provider = Scripted::new(vec!["done \"ok\"\n"], vec!["pass 1 #1 \"ok\"\n"]);
    let report = zeroframe_engine::SuiteRunner::new(mock.clone())
        .run(
            &zeroframe_engine::TestSuiteSpec::from_yaml_str(yaml).unwrap(),
            std::path::Path::new("."),
            zeroframe_engine::SuiteRunOptions {
                provider_override: Some(provider.clone()),
                ..Default::default()
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
    let case = &report.cases[0].report;
    assert!(!case.passed, "{case:#?}");
    assert!(case.summary.contains("before_each `click 500 500` failed"), "{}", case.summary);
    assert!(provider.requests.lock().unwrap().is_empty(), "the case must not start");
}

#[tokio::test]
async fn require_change_needs_the_screen_to_react_not_just_input() {
    let yaml = r#"
name: "reaction"
window: "DemoGame"
cases:
  - name: "button does something"
    kind: ai
    task: "Press start"
    max_steps: 3
    expect:
      require_change: true
"#;
    let mock = Arc::new(MockPlatform::new());
    mock.set_frozen(true);
    let provider = Scripted::new(vec!["click 500 500\n", "done \"started\"\n"], vec!["pass 1 #1 \"start screen\"\n"]);
    let report = zeroframe_engine::SuiteRunner::new(mock)
        .run(
            &zeroframe_engine::TestSuiteSpec::from_yaml_str(yaml).unwrap(),
            std::path::Path::new("."),
            zeroframe_engine::SuiteRunOptions {
                provider_override: Some(provider),
                ..Default::default()
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
    let case = &report.cases[0].report;
    assert!(!case.passed, "{case:#?}");
    assert_eq!(case.screen_reactions, 0);
    assert!(case.anomalies.iter().any(|a| a.contains("no input visibly changed it")), "{case:#?}");
}

#[tokio::test]
async fn preconditions_and_steps_are_checked_in_order() {
    let yaml = r#"
name: "accounts"
window: "DemoGame"
cases:
  - name: "switch account"
    kind: ai
    preconditions:
      - "Logged in as test02"
    steps:
      - "Switch the account to test02"
      - "Enter the training ground"
    check_steps: true
    expected:
      - "The training ground is shown"
    max_steps: 6
"#;
    let provider = Scripted::new(
        vec!["click 500 500\ntype \"test02\"\n", "done \"in training\"\n", "done \"in training\"\n"],
        vec![
            // Step 2 is shown done before step 1: not a pass.
            "pass 1 #2 \"test02 in the account box\"\npass 2 #2 \"account list shows test02\"\npass 3 #1 \"training\"\npass 4 #2 \"training ground\"\n",
            "pass 1 #2 \"test02 in the account box\"\npass 2 #1,#2 \"account switched to test02\"\npass 3 #2 \"training ground opened\"\npass 4 #2 \"training ground\"\n",
        ],
    );
    let report = zeroframe_engine::SuiteRunner::new(Arc::new(MockPlatform::new()))
        .run(
            &zeroframe_engine::TestSuiteSpec::from_yaml_str(yaml).unwrap(),
            std::path::Path::new("."),
            zeroframe_engine::SuiteRunOptions {
                provider_override: Some(provider.clone()),
                ..Default::default()
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
    let case = &report.cases[0].report;
    assert!(case.passed, "{case:#?}");
    assert_eq!(provider.reviews(), 2);
    let kinds: Vec<&str> = case.verification.iter().map(|c| c.kind.as_str()).collect();
    assert_eq!(kinds, vec!["precondition", "step 1/2", "step 2/2", "expected"]);

    let requests = provider.requests.lock().unwrap().clone();
    assert!(requests[0].user.contains("Preconditions that must hold"), "{}", requests[0].user);
    let review = requests.iter().find(|r| is_review(r)).unwrap();
    for line in [
        "1. [precondition] Logged in as test02",
        "2. [step 1/2] Switch the account to test02",
        "3. [step 2/2] Enter the training ground",
        "4. [expected] The training ground is shown",
        "Black-box test case: switch account",
        "step 1: type \"test02\"",
    ] {
        assert!(review.user.contains(line), "missing `{line}` in: {}", review.user);
    }
    assert!(!review.user.contains("Rules:"), "the tester's instructions are not the reviewer's: {}", review.user);
    // The first, out-of-order review was rejected with the reason the tester can act on.
    let retry = provider.agent_prompts().last().cloned().unwrap();
    assert!(retry.contains("before step 1"), "{retry}");
}

#[tokio::test]
async fn a_closer_look_must_confirm_every_pass() {
    let dir = std::env::temp_dir().join(format!("zf-close-look-{}", std::process::id()));
    let provider = Scripted::new(
        vec!["click 500 500\n", "done \"shop open\"\n", "done \"shop open\"\n"],
        vec![
            "#1: lobby\n#2: shop dialog\npass 1 #2 \"shop dialog\"\n",
            "#2: settings page with a volume slider\nfail #2 \"the settings page, not the shop\"\n",
            "#1: lobby\n#2: shop dialog\npass 1 #2 \"shop dialog with items\"\n",
            "#2: shop dialog listing items and prices\npass #2 \"the shop items\"\n",
        ],
    );
    let report = AgentRunner::new(Arc::new(MockPlatform::new()), provider.clone())
        .run(
            RunOptions {
                expectations: vec!["The shop is open".into()],
                review_mode: zeroframe_engine::ReviewMode::CloseLook,
                trace_dir: Some(dir.clone()),
                ..opts("open the shop")
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
    assert!(report.passed, "{report:#?}");
    assert_eq!(provider.reviews(), 4);
    let requests = provider.requests.lock().unwrap().clone();
    let reviews: Vec<&VisionRequest> = requests.iter().filter(|r| is_review(r)).collect();
    assert!(reviews[0].system.contains("First, before judging anything, write one line per screenshot"));
    // Judged again from scratch: the first review's words are not passed on.
    assert!(reviews[1].user.contains("Check: [expected] The shop is open"), "{}", reviews[1].user);
    assert!(!reviews[1].user.contains("shop dialog"), "{}", reviews[1].user);
    assert!(reviews[1].user.contains("#2 now"), "{}", reviews[1].user);
    // The rejected closer look sent the tester back to work with the reason.
    let retry = provider.agent_prompts().last().cloned().unwrap();
    assert!(retry.contains("did not confirm it: the settings page"), "{retry}");
    // Every review's prompts and replies are kept next to the trace.
    let run_dir = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    let transcripts: Vec<String> = std::fs::read_dir(&run_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with("_verify.txt"))
        .map(|e| std::fs::read_to_string(e.path()).unwrap())
        .collect();
    assert_eq!(transcripts.len(), 2);
    assert!(transcripts.iter().any(|t| t.contains("== closer look: The shop is open (#1, #2) ==") && t.contains("fail #2")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_closer_look_turns_a_misread_failure_into_unsure() {
    let provider = Scripted::new(
        vec!["click 500 500\n", "done \"room open\"\n", "done \"room open\"\n"],
        vec![
            "#1: lobby\n#2: room\nfail 1 #2 \"a login page\"\n",
            "#2: room with a player seated\npass #2 \"the room with a player seated\"\n",
            "#1: lobby\n#2: room\npass 1 #2 \"room with a player seated\"\n",
            "#2: room with a player seated\npass #2 \"the room with a player seated\"\n",
        ],
    );
    let report = AgentRunner::new(Arc::new(MockPlatform::new()), provider.clone())
        .run(
            RunOptions {
                expectations: vec!["The room is open with a player seated".into()],
                review_mode: zeroframe_engine::ReviewMode::CloseLook,
                ..opts("open a room")
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
    assert!(report.passed, "{report:#?}");
    assert_eq!(provider.reviews(), 4);
    let requests = provider.requests.lock().unwrap().clone();
    let reviews: Vec<&VisionRequest> = requests.iter().filter(|r| is_review(r)).collect();
    assert!(!reviews[1].user.contains("login page"), "{}", reviews[1].user);
    // The tester is told the failure was not confirmed, not that the run failed.
    let retry = provider.agent_prompts().last().cloned().unwrap();
    assert!(retry.contains("did not confirm the failure: it found the check met"), "{retry}");
}

#[tokio::test]
async fn a_saved_run_can_be_reviewed_again_offline() {
    let dir = std::env::temp_dir().join(format!("zf-replay-{}", std::process::id()));
    let provider = Scripted::new(
        vec!["click 500 500\ncheckpoint \"shop_open\"\n", "press esc\n", "done \"shop opened and closed\"\n"],
        vec!["pass 1 #2,#3 \"shop dialog in #2, closed again in #3\"\n"],
    );
    let report = AgentRunner::new(Arc::new(MockPlatform::new()), provider.clone())
        .run(
            RunOptions {
                expectations: vec!["The shop opens, and closing it returns to the main screen".into()],
                trace_dir: Some(dir.clone()),
                ..opts("open and close the shop")
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
    assert!(report.passed, "{report:#?}");
    let live = provider.requests.lock().unwrap().iter().find(|r| is_review(r)).cloned().unwrap();

    let run_dir = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    let rebuilt = zeroframe_engine::rebuild_review(&run_dir, None, None, zeroframe_engine::ReviewMode::Standard).unwrap();
    assert_eq!(rebuilt.step, 3);
    // The same screenshots, labels and inputs the live review was shown.
    for line in rebuilt.shots.shot_lines() {
        let label = line.split(':').next().unwrap();
        assert!(live.user.contains(label), "`{label}` not in the live review: {}", live.user);
    }
    assert_eq!(rebuilt.shots.len(), 3);
    assert_eq!(rebuilt.shots.details[1], "steps 1-2 (checkpoint \"shop_open\")");
    assert_eq!(rebuilt.checks.len(), 1);
    assert_eq!(rebuilt.checks[0].text, "The shop opens, and closing it returns to the main screen");
    for input in &rebuilt.inputs {
        assert!(live.user.contains(input.as_str()), "`{input}` not in the live review: {}", live.user);
    }
    assert_eq!(rebuilt.inputs.len(), 2);

    // Reviewed again, here with a closer look.
    let again = Scripted::new(vec![], vec!["#1: lobby\n#2: shop\n#3: lobby\npass 1 #2,#3 \"shop, then lobby\"\n", "#2: shop\n#3: lobby\npass #2 \"shop\"\npass #3 \"lobby\"\n"]);
    let mut usage = zeroframe_core::TokenUsage::default();
    let out = zeroframe_engine::review(
        again.as_ref(),
        &zeroframe_engine::ReviewInput {
            task: &rebuilt.task,
            checks: &rebuilt.checks,
            shots: &rebuilt.shots,
            inputs: &rebuilt.inputs,
            facts: &rebuilt.facts,
            coords: rebuilt.coords,
            mode: zeroframe_engine::ReviewMode::CloseLook,
        },
        &mut usage,
    )
    .await;
    assert!(out.checks[0].passed(), "{:#?}", out.checks);
    assert_eq!(usage.llm_turns, 2);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A run whose one reply fills in the account and leaves the screen: the review it got.
async fn review_of(agent: Vec<&'static str>, mock: MockPlatform, trace_dir: Option<std::path::PathBuf>) -> VisionRequest {
    let provider = Scripted::new(agent, vec!["pass 1 #1 \"seen\"\n"]);
    AgentRunner::new(Arc::new(mock), provider.clone())
        .run(
            RunOptions {
                preconditions: vec!["Logged in with account test02".into()],
                trace_dir,
                max_steps: 3,
                // Every input changes the mock's whole screen.
                click_guard: false,
                ..opts("log in")
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
    provider.requests.lock().unwrap().iter().find(|r| is_review(r)).cloned().unwrap()
}

#[tokio::test]
async fn typed_text_is_shown_to_the_reviewer_before_the_next_click_leaves_the_screen() {
    let dir = std::env::temp_dir().join(format!("zf-typed-{}", uuid::Uuid::new_v4()));
    let agent = vec!["click 500 300\ntype \"test02\"\nclick 500 600\n", "done \"logged in\"\n"];
    let review = review_of(agent, MockPlatform::new(), Some(dir.clone())).await;
    assert!(review.user.contains("#1 step 1\n"), "{}", review.user);
    assert!(review.user.contains("#2 step 1, right after typing: "), "{}", review.user);
    assert!(review.user.contains("#3 now (same picture since step 2)"), "{}", review.user);

    // The saved run gives an offline review the same screenshots.
    let run_dir = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    let rebuilt = zeroframe_engine::rebuild_review(&run_dir, None, None, zeroframe_engine::ReviewMode::Standard).unwrap();
    assert_eq!(rebuilt.shots.labels, vec!["step 1", "step 1, right after typing", "now (same picture since step 2)"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn typing_gets_no_screenshot_of_its_own_when_it_showed_nothing_or_nothing_followed() {
    // The next step's screenshot already shows the text.
    let review = review_of(vec!["type \"test02\"\n", "done \"typed\"\n"], MockPlatform::new(), None).await;
    assert!(!review.user.contains("after typing"), "{}", review.user);
    // The window did not react: a screenshot would only show the old text as if it were the new.
    let frozen = MockPlatform::new();
    frozen.set_frozen(true);
    let review = review_of(vec!["type \"test02\"\nclick 500 600\n", "done \"logged in\"\n"], frozen, None).await;
    assert!(!review.user.contains("after typing"), "{}", review.user);
}

#[tokio::test]
async fn an_old_value_cited_as_a_failure_is_not_a_failure_when_the_closer_look_sees_the_new_one() {
    let provider = Scripted::new(
        vec!["click 500 300\ntype \"test02\"\nclick 500 600\n", "done \"logged in\"\n", "done \"logged in\"\n"],
        vec![
            "#1: login\n#2: login\n#3: lobby\nfail 1 #1 \"the field still says test01\"\npass 2 #3 \"lobby\"\n",
            "#1: login, test01\n#2: login, account test02\npass #2 \"test02\"\n",
            "#1: login\n#2: login\n#3: lobby\npass 1 #2 \"account test02\"\npass 2 #3 \"lobby\"\n",
            "#2: login, account test02\npass #2 \"test02\"\n",
            "#3: lobby\npass #3 \"the lobby\"\n",
        ],
    );
    let report = AgentRunner::new(Arc::new(MockPlatform::new()), provider.clone())
        .run(
            RunOptions {
                preconditions: vec!["Logged in with account test02".into()],
                expectations: vec!["The lobby is shown".into()],
                review_mode: zeroframe_engine::ReviewMode::CloseLook,
                click_guard: false,
                ..opts("log in")
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
    assert!(report.passed, "{report:#?}");
    let requests = provider.requests.lock().unwrap().clone();
    let reviews: Vec<&VisionRequest> = requests.iter().filter(|r| is_review(r)).collect();
    assert_eq!(reviews.len(), 5);
    assert!(!reviews[1].user.contains("test01"), "{}", reviews[1].user);
    // Unsure after the first review, never a pass made out of a failure.
    let retry = &requests.iter().rfind(|r| !is_review(r)).unwrap().user;
    assert!(retry.contains("did not confirm the failure: it found the check met"), "{retry}");
}

#[tokio::test]
async fn what_the_first_review_could_not_tell_stays_unsure() {
    let provider = Scripted::new(
        vec!["click 500 500\n", "done \"open\"\n", "fail \"end\"\n"],
        vec!["#1: lobby\n#2: a list\nunsure 1 #2 \"the entries are too small to count\"\n"],
    );
    let report = AgentRunner::new(Arc::new(MockPlatform::new()), provider.clone())
        .run(
            RunOptions {
                expectations: vec!["The list has five entries".into()],
                review_mode: zeroframe_engine::ReviewMode::CloseLook,
                ..opts("open the list")
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
    assert!(!report.passed, "{report:#?}");
    // Nothing a closer look finds could change it, so none is asked for: one review for `done`,
    // one for `fail`.
    assert_eq!(provider.reviews(), 2);
    let told = provider.agent_prompts().last().cloned().unwrap();
    assert!(told.contains("unsure: the entries are too small to count"), "{told}");
    // The reviewer knows what the positions of the inputs are.
    let requests = provider.requests.lock().unwrap().clone();
    let first = requests.iter().find(|r| is_review(r)).unwrap();
    assert!(first.user.contains("positions are in thousandths of the window's width and height"), "{}", first.user);
}

#[tokio::test]
async fn proving_one_part_of_a_check_does_not_pass_the_rest() {
    let provider = Scripted::new(
        vec!["click 500 500\n", "press esc\n", "click 300 300\n", "done \"played\"\n", "fail \"end\"\n"],
        vec![
            "#1: lobby\n#2: hero menu\n#3: lobby\n#4: hero menu\npass 1 #1,#2 \"the menu shows the hero, then the lobby\"\n",
            "#1: lobby\n#2: hero menu\n#3: lobby\n#4: hero menu\npass #2 \"the hero\"\nunsure \"no arena\"\npass #3 \"the lobby\"\n",
        ],
    );
    let report = AgentRunner::new(Arc::new(MockPlatform::new()), provider.clone())
        .run(
            RunOptions {
                expectations: vec!["The menu shows the hero; the arena is visible; at the end the lobby is back".into()],
                review_mode: zeroframe_engine::ReviewMode::CloseLook,
                ..opts("play a round")
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
    assert!(!report.passed, "{report:#?}");
    let requests = provider.requests.lock().unwrap().clone();
    let reviews: Vec<&VisionRequest> = requests.iter().filter(|r| is_review(r)).collect();
    // Two for `done`, one for `fail`.
    assert_eq!(reviews.len(), 3);
    let look = &reviews[1].user;
    // How it ended up is judged with the run's last screenshot in view, cited or not.
    assert!(look.contains("#4 now") && look.contains("The run's last screenshot is #4."), "{look}");
    let told = provider.agent_prompts().last().cloned().unwrap();
    assert!(told.contains("did not confirm it: no arena"), "{told}");
}

#[tokio::test]
async fn a_character_appearing_is_not_called_no_reaction() {
    // `741` becomes `741 +`: 3x4 cells.
    let mock = Arc::new(MockPlatform::new());
    mock.set_effect_area(Some(Rect::new(1000.0, 100.0, 15.0, 18.0)));
    let provider = Scripted::new(vec!["click 700 700\nwait 300\n", "fail \"end\"\n"], vec![]);
    let _ = AgentRunner::new(mock, provider.clone()).run(opts("press +"), Arc::new(AtomicBool::new(false))).await.unwrap();
    let second = &provider.agent_prompts()[1];
    assert!(second.contains("only a small part changed"), "{second}");
}

/// The `click` events of the run saved under `dir`.
fn click_events(dir: &std::path::Path) -> Vec<serde_json::Value> {
    let run_dir = std::fs::read_dir(dir).unwrap().next().unwrap().unwrap().path();
    let text = std::fs::read_to_string(run_dir.join("trace.jsonl")).unwrap();
    text.lines().map(|l| serde_json::from_str(l).unwrap()).filter(|e: &serde_json::Value| e["event"] == "click").collect()
}

fn were_sent(clicks: &[serde_json::Value]) -> Vec<bool> {
    clicks.iter().map(|c| c["sent"] == true).collect()
}

fn delivered_clicks(mock: &MockPlatform) -> usize {
    mock.recorded_events()
        .iter()
        .filter(|e| e.contains("Click {") || e.starts_with("click "))
        .count()
}

/// Run `provider`'s script with the click guard on or off: the `click` events it recorded.
async fn guarded(mock: &Arc<MockPlatform>, provider: &Arc<Scripted>, on: bool) -> Vec<serde_json::Value> {
    let dir = std::env::temp_dir().join(format!("zf-click-{}", uuid::Uuid::new_v4()));
    let _ = AgentRunner::new(mock.clone(), provider.clone())
        .run(
            RunOptions { click_guard: on, trace_dir: Some(dir.clone()), ..opts("open the map") },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
    let clicks = click_events(&dir);
    let _ = std::fs::remove_dir_all(&dir);
    clicks
}

#[tokio::test]
async fn a_click_planned_on_a_screen_that_changed_since_is_held_back() {
    // `press enter` changes the whole screen; the click after it was planned on the old screenshot.
    let script = vec!["press enter\nclick 500 500\n", "click 500 500\n", "fail \"end\"\n"];
    let (mock, provider) = (Arc::new(MockPlatform::new()), Scripted::new(script.clone(), vec![]));
    let clicks = guarded(&mock, &provider, true).await;
    assert_eq!(were_sent(&clicks), [false, true], "{clicks:#?}");
    assert_eq!(delivered_clicks(&mock), 1, "{:?}", mock.recorded_events());
    let second = &provider.agent_prompts()[1];
    assert!(second.contains("click 500 500 -> NOT SENT: the area around the target changed"), "{second}");
    assert!(clicks[0]["target_change"].as_f64().unwrap() > 0.9);
    assert!(clicks[1]["preclick_seq"].as_u64().unwrap() > clicks[1]["observed_seq"].as_u64().unwrap());

    // With the guard off it is sent, and only the trace tells.
    let (mock, provider) = (Arc::new(MockPlatform::new()), Scripted::new(script, vec![]));
    let clicks = guarded(&mock, &provider, false).await;
    assert_eq!(delivered_clicks(&mock), 2);
    assert!(clicks.iter().all(|c| c["sent"] == true && c["guard"] == false));
    assert!(clicks[0]["reason"].as_str().unwrap().starts_with("guard off; would not send"), "{clicks:#?}");
    assert!(provider.agent_prompts().iter().all(|p| !p.contains("NOT SENT")));
}

#[tokio::test]
async fn a_click_is_never_held_back_for_being_a_repeat_or_called_without_effect() {
    // A key pressed twice in one reply and again in the next ones, on a screen that shows nothing
    // of it, and on one that changes altogether with every press.
    for frozen in [true, false] {
        let mock = Arc::new(MockPlatform::new());
        mock.set_frozen(frozen);
        let provider = Scripted::new(
            vec!["click 500 500\nclick 500 500\n", "click 500 500\ndouble 500 500\n", "click 500 500\n", "fail \"end\"\n"],
            vec![],
        );
        let clicks = guarded(&mock, &provider, true).await;
        assert_eq!(were_sent(&clicks), [true; 5], "frozen {frozen}: {clicks:#?}");
        assert_eq!(delivered_clicks(&mock), 5, "{:?}", mock.recorded_events());
        for prompt in provider.agent_prompts() {
            assert!(!prompt.contains("NOT SENT") && !prompt.contains("NO VISIBLE EFFECT"), "{prompt}");
        }
    }
}

#[tokio::test]
async fn a_click_waits_for_what_the_click_before_it_opens() {
    // A click opens a list, drawn 120 ms later, that covers the second target.
    for (second, sent) in [("over the second target", false), ("elsewhere", true)] {
        let mock = Arc::new(MockPlatform::new());
        mock.set_effect_delay_ms(120);
        let list = if sent { Rect::new(100.0, 40.0, 200.0, 200.0) } else { Rect::new(900.0, 300.0, 250.0, 120.0) };
        mock.set_effect_area(Some(list));
        let provider = Scripted::new(vec!["click 778 369\nclick 778 488\n", "fail \"end\"\n"], vec![]);
        let clicks = guarded(&mock, &provider, true).await;
        assert_eq!(were_sent(&clicks), [true, sent], "list {second}: {clicks:#?}");
        assert_eq!(delivered_clicks(&mock), 1 + sent as usize);
    }
}

#[tokio::test]
async fn a_list_as_dark_as_the_target_it_covers_holds_the_click_back() {
    // The screen is plain and dark. The list opened by the first click is hardly brighter where the
    // second target lies, with an option's text in the row above and in the row below.
    let list = |x: f64| {
        let text = |y: f64| (Rect::new(x + 20.0, y, 160.0, 22.0), 200);
        vec![(Rect::new(x, 290.0, 330.0, 120.0), 45), text(300.0), text(384.0)]
    };
    for (x, covered) in [(900.0, true), (100.0, false)] {
        for on in [true, false] {
            let mock = Arc::new(MockPlatform::new());
            mock.set_effect_delay_ms(80);
            mock.set_layer(list(x));
            let provider = Scripted::new(vec!["click 778 300\nclick 778 488\n", "click 778 488\n", "fail \"end\"\n"], vec![]);
            let clicks = guarded(&mock, &provider, on).await;
            assert_eq!(were_sent(&clicks), [true, !(covered && on), true], "list at {x}, guard {on}: {clicks:#?}");
            // Less than a click on something that itself changed shows.
            assert!(clicks[1]["target_change"].as_f64().unwrap() < 0.25, "{clicks:#?}");
            if covered && on {
                assert!(clicks[1]["reason"].as_str().unwrap().contains("something new is drawn there"), "{clicks:#?}");
            }
        }
    }
}

#[tokio::test]
async fn after_a_resize_the_agent_is_shown_the_window_as_drawn_at_its_new_size() {
    // Just before the click the window gets its new size, but goes on showing the old picture for
    // another 200 ms.
    let mock = Arc::new(MockPlatform::new());
    let m = mock.clone();
    let provider = Scripted::thinking(
        vec!["click 300 300\n", "click 300 300\n", "fail \"end\"\n"],
        900,
        Some(Box::new(move |turn| {
            if turn == 0 {
                let m = m.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(850));
                    m.set_effect_delay_ms(200);
                    m.resize_window(1000.0, 720.0);
                    m.set_effect_delay_ms(0);
                });
            }
        })),
    );
    let clicks = guarded(&mock, &provider, true).await;
    assert_eq!(were_sent(&clicks), [false, true], "{clicks:#?}");
}

#[tokio::test]
async fn a_click_planned_before_the_window_was_resized_is_held_back_once() {
    let mock = Arc::new(MockPlatform::new());
    let m = mock.clone();
    let provider = Scripted::thinking(
        vec!["click 300 300\n", "click 300 300\n", "click 300 300\nwait 300\n", "fail \"end\"\n"],
        0,
        Some(Box::new(move |turn| {
            if turn == 1 {
                m.resize_window(1000.0, 720.0);
            }
        })),
    );
    let clicks = guarded(&mock, &provider, true).await;
    assert_eq!(were_sent(&clicks), [true, false, true], "{clicks:#?}");
    assert!(clicks[1]["reason"].as_str().unwrap().contains("changed size or scale"), "{clicks:#?}");
    // The new layout is not taken for the screen's own animation: the next reaction shows.
    let fourth = &provider.agent_prompts()[3];
    assert!(fourth.contains("Screen reacted to your last inputs: yes"), "{fourth}");
}

#[tokio::test]
async fn a_popup_that_appears_while_the_model_thinks_holds_the_click_back() {
    let mock = Arc::new(MockPlatform::new());
    let m = mock.clone();
    let provider = Scripted::thinking(
        vec!["click 500 500\n", "click 500 500\nwait 300\n", "fail \"end\"\n"],
        900,
        Some(Box::new(move |turn| {
            if turn == 0 {
                let m = m.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(300));
                    m.set_patch(Some((Rect::new(560.0, 300.0, 160.0, 120.0), 220)));
                });
            }
        })),
    );
    let clicks = guarded(&mock, &provider, true).await;
    assert_eq!(were_sent(&clicks), [false, true], "{clicks:#?}");
    assert!(clicks[0]["reason"].as_str().unwrap().contains("the area around the target changed"), "{clicks:#?}");
    let third = &provider.agent_prompts()[2];
    assert!(third.contains("Screen reacted to your last inputs: yes"), "{third}");
}

#[tokio::test]
async fn a_target_in_an_animated_area_is_not_held_back() {
    // The band across the top moves on every frame; the target lies in it. The model takes its
    // time, or answers before any frame was learned.
    for think_ms in [1200, 0] {
        let mock = Arc::new(MockPlatform::new());
        mock.set_animated(true);
        let provider = Scripted::thinking(vec!["click 500 100\n", "fail \"end\"\n"], think_ms, None);
        let clicks = guarded(&mock, &provider, true).await;
        assert_eq!(were_sent(&clicks), [true], "after {think_ms} ms: {clicks:#?}");
        assert!(clicks[0]["reason"].is_null(), "after {think_ms} ms: {clicks:#?}");
    }
}

#[tokio::test]
async fn another_model_can_decide_whether_a_case_passed() {
    let yaml = r#"
name: "two models"
window: "DemoGame"
cases:
  - name: "open the shop"
    kind: ai
    task: "Open the shop"
    max_steps: 2
"#;
    // The tester would pass its own run; the reviewer does not.
    let tester = Scripted::new(vec!["click 500 500\n", "done \"open\"\n"], vec!["pass 1 #2 \"shop\"\n"]);
    let reviewer = Scripted::new(vec![], vec!["fail 1 #2 \"still the lobby\"\n"]);
    let report = zeroframe_engine::SuiteRunner::new(Arc::new(MockPlatform::new()))
        .run(
            &zeroframe_engine::TestSuiteSpec::from_yaml_str(yaml).unwrap(),
            std::path::Path::new("."),
            zeroframe_engine::SuiteRunOptions {
                provider_override: Some(tester.clone()),
                reviewer_override: Some(reviewer.clone()),
                ..Default::default()
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
    assert!(!report.cases[0].report.passed, "{report:#?}");
    assert_eq!((tester.reviews(), reviewer.reviews()), (0, 1));
    assert!(reviewer.agent_prompts().is_empty(), "the reviewer must not play");
    // It gets ready while the tester plays.
    assert_eq!(*reviewer.prepared_at.lock().unwrap(), [0]);
    // Only the reviewer is given time to think.
    assert!(tester.requests.lock().unwrap().iter().all(|r| !r.thorough));
    assert!(reviewer.requests.lock().unwrap().iter().all(|r| r.thorough));
}

#[tokio::test]
async fn a_failure_stands_when_the_closer_look_does_not_find_the_check_met() {
    let provider = Scripted::new(
        vec!["click 500 500\n", "done \"open\"\n", "fail \"end\"\n"],
        vec![
            "#1: lobby\n#2: lobby\nfail 1 #2 \"still the lobby\"\n",
            "#2: lobby\nunsure \"no shop to be seen\"\n",
        ],
    );
    let report = AgentRunner::new(Arc::new(MockPlatform::new()), provider.clone())
        .run(
            RunOptions {
                expectations: vec!["The shop is open".into()],
                review_mode: zeroframe_engine::ReviewMode::CloseLook,
                ..opts("open the shop")
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
    assert!(!report.passed, "{report:#?}");
    let retry = provider.agent_prompts().last().cloned().unwrap();
    assert!(retry.contains("still the lobby"), "{retry}");
    assert!(!retry.contains("did not confirm the failure"), "{retry}");
}

#[tokio::test]
async fn a_slip_of_the_tester_is_handed_back_instead_of_failing_the_app() {
    let dir = std::env::temp_dir().join(format!("zf-slip-{}", uuid::Uuid::new_v4()));
    let provider = Scripted::new(
        vec!["click 500 500\n", "fail \"the app adds wrong\"\n", "click 300 300\n", "done \"741\"\n"],
        vec!["fail 1 #2 \"it shows 147\"\ncause tester \"pressed 1, 4, 7 instead of 7, 4, 1\"\n", "pass 1 #3 \"it shows 741\"\n"],
    );
    let run = RunOptions { trace_dir: Some(dir.clone()), ..opts("enter 741") };
    let report = AgentRunner::new(Arc::new(MockPlatform::new()), provider.clone())
        .run(run, Arc::new(AtomicBool::new(false)))
        .await
        .unwrap();
    assert!(report.passed && !report.inconclusive, "{report:#?}");
    let told = &provider.agent_prompts()[2];
    assert!(told.contains("NOT ACCEPTED") && told.contains("pressed 1, 4, 7 instead of 7, 4, 1"), "{told}");
    // The reviewer judges the run, not what the tester says about it.
    let requests = provider.requests.lock().unwrap().clone();
    assert!(requests.iter().filter(|r| is_review(r)).all(|r| !r.user.contains("adds wrong")));
    // What was reported and what became of it is in the trace.
    let run_dir = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    let trace = std::fs::read_to_string(run_dir.join("trace.jsonl")).unwrap();
    assert!(trace.contains("the app adds wrong") && trace.contains("NOT ACCEPTED"), "{trace}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_reported_failure_counts_once_the_reviewer_has_seen_it() {
    for (review, inconclusive) in [
        ("fail 1 #2 \"it shows 740\"\ncause app \"the last digit is wrong\"\n", false),
        ("unsure 1 #2 \"the total is covered\"\ncause unclear \"the total is covered\"\n", true),
    ] {
        let provider = Scripted::new(vec!["click 500 500\n", "fail \"wrong total\"\n"], vec![review]);
        let report = AgentRunner::new(Arc::new(MockPlatform::new()), provider.clone())
            .run(opts("enter 741"), Arc::new(AtomicBool::new(false)))
            .await
            .unwrap();
        assert!(!report.passed && report.inconclusive == inconclusive, "{report:#?}");
        assert_eq!((report.total_steps, provider.reviews()), (2, 1));
        assert_eq!(report.anomalies.is_empty(), inconclusive, "{report:#?}");
        assert!(report.summary.contains("wrong total"), "{}", report.summary);
    }
}

#[tokio::test]
async fn a_button_that_is_no_longer_lit_by_the_pointer_is_not_held_back() {
    // `=` is lit in the screenshot taken after it was pressed. The next reply presses another key
    // first, so the light is gone when `=` follows.
    let equals = Rect::new(560.0, 600.0, 160.0, 80.0);
    let script = vec!["click 500 890\n", "click 200 500\nclick 500 890\n", "fail \"end\"\n"];
    for (covered, sent) in [(false, vec![true, true, true]), (true, vec![true, true, false])] {
        let mock = Arc::new(MockPlatform::new());
        mock.set_effect_area(Some(Rect::new(100.0, 40.0, 200.0, 60.0)));
        mock.set_button(equals, 90, 160);
        let m = mock.clone();
        let provider = Scripted::thinking(
            script.clone(),
            0,
            Some(Box::new(move |turn| {
                if covered && turn == 1 {
                    // Something else lies there now: neither look fits.
                    m.set_patch(Some((equals, 230)));
                }
            })),
        );
        let dir = std::env::temp_dir().join(format!("zf-hover-{}", uuid::Uuid::new_v4()));
        AgentRunner::new(mock, provider)
            .run(RunOptions { trace_dir: Some(dir.clone()), ..opts("add up") }, Arc::new(AtomicBool::new(false)))
            .await
            .unwrap();
        let clicks = click_events(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(were_sent(&clicks), sent, "covered {covered}: {clicks:#?}");
        // Compared with the screenshot alone it had changed altogether.
        assert!(clicks[2]["target_change"].as_f64().unwrap() > 0.9, "{clicks:#?}");
    }
}

#[tokio::test]
async fn every_picture_the_reviewer_was_shown_is_kept() {
    let dir = std::env::temp_dir().join(format!("zf-pages-{}", uuid::Uuid::new_v4()));
    let provider = Scripted::new(
        vec!["click 500 500\n", "press esc\n", "click 300 300\n", "press esc\n", "click 700 700\n", "done \"played\"\n"],
        vec!["pass 1 #1,#2 \"seen\"\n"],
    );
    AgentRunner::new(Arc::new(MockPlatform::new()), provider.clone())
        .run(
            RunOptions {
                review_mode: zeroframe_engine::ReviewMode::Describe,
                trace_dir: Some(dir.clone()),
                ..opts("play")
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
    let shown = provider.requests.lock().unwrap().iter().find(|r| is_review(r)).unwrap().images.clone();
    assert!(shown.len() > 1);
    let run_dir = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    let mut kept: Vec<_> = rglob(&run_dir).into_iter().filter(|p| p.to_string_lossy().contains("_verify") && p.extension().is_some_and(|e| e == "jpg")).collect();
    kept.sort();
    assert_eq!(kept.len(), shown.len(), "{kept:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Every file below `dir`.
fn rglob(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let entries = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path());
    entries.flat_map(|p| if p.is_dir() { rglob(&p) } else { vec![p] }).collect()
}

#[tokio::test]
async fn a_fault_of_the_app_ends_the_run_even_if_the_tester_saw_none() {
    let provider = Scripted::new(
        vec!["click 500 500\n", "done \"55555\"\n", "click 500 500\n", "done \"55555\"\n"],
        // One more press would make up for the one the app lost.
        vec!["fail 1 #2 \"5555\"\ncause app \"five presses, four digits\"\n", "pass 1 #1,#3 \"55555\"\n"],
    );
    let report = AgentRunner::new(Arc::new(MockPlatform::new()), provider.clone())
        .run(opts("press 5 five times"), Arc::new(AtomicBool::new(false)))
        .await
        .unwrap();
    assert!(!report.passed && !report.inconclusive, "{report:#?}");
    assert_eq!((report.total_steps, provider.reviews()), (2, 1));
    assert!(report.summary.contains("five presses, four digits"), "{}", report.summary);
}

#[tokio::test]
async fn an_app_that_ignores_background_input_is_not_called_frozen() {
    let mock = Arc::new(MockPlatform::new());
    mock.set_frozen(true);
    let provider = Scripted::new(vec!["click 500 500\n"], vec![]);
    let report = AgentRunner::new(mock, provider.clone())
        .run(
            RunOptions {
                mode: ExecutionMode::Background,
                freeze_threshold_steps: 3,
                ..opts("press start")
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
    assert!(!report.passed && report.inconclusive, "{report:#?}");
    assert!(report.summary.contains("--foreground"), "{}", report.summary);
    assert!(!report.anomalies.iter().any(|a| a.contains("freeze")), "{report:#?}");
    // It ends there instead of trying to the last step.
    assert_eq!(provider.agent_prompts().len(), 3);
}

#[tokio::test]
async fn a_picture_that_drifts_by_itself_is_not_taken_for_a_reaction() {
    // The app ignores the click while a part of its picture slowly brightens, too slowly to be seen
    // moving from one look to the next.
    let mock = Arc::new(MockPlatform::new());
    let area = Rect::new(400.0, 200.0, 400.0, 300.0);
    mock.set_frozen(true);
    mock.set_patch(Some((area, 40)));
    let drifting = Arc::new(AtomicBool::new(true));
    let (m, on) = (mock.clone(), drifting.clone());
    let drift = std::thread::spawn(move || {
        let start = Instant::now();
        while on.load(Ordering::Relaxed) {
            // 80 levels a second.
            m.set_patch(Some((area, 40 + (start.elapsed().as_millis() / 12).min(200) as u8)));
            std::thread::sleep(Duration::from_millis(4));
        }
    });
    let platform: Arc<dyn DesktopPlatform> = mock.clone();
    let ctx = context(&platform, ExecutionMode::Background).await;
    let res = execute_batch(&platform, &ctx, &script("click 100 100"), &mut WaitBudget::zero(), &AtomicBool::new(false), 1, None).await;
    drifting.store(false, Ordering::Relaxed);
    drift.join().unwrap();
    assert_ne!(res.screen_changed, Some(true), "{res:#?}");
    assert!(res.hint.is_some(), "{res:#?}");

    // A click that does something still shows, at once.
    let mock = Arc::new(MockPlatform::new());
    let platform: Arc<dyn DesktopPlatform> = mock.clone();
    let ctx = context(&platform, ExecutionMode::Background).await;
    let res = execute_batch(&platform, &ctx, &script("click 100 100"), &mut WaitBudget::zero(), &AtomicBool::new(false), 1, None).await;
    assert_eq!((res.screen_changed, res.hint.is_none()), (Some(true), true), "{res:#?}");
}

#[tokio::test]
async fn on_a_screen_that_moves_all_over_no_reaction_is_neither_claimed_nor_denied() {
    // The camera never rests: brightness swings over the whole picture whatever is sent.
    let mock = Arc::new(MockPlatform::new());
    mock.set_frozen(true);
    let moving = Arc::new(AtomicBool::new(true));
    let (m, on) = (mock.clone(), moving.clone());
    let camera = std::thread::spawn(move || {
        let mut t = 0u32;
        while on.load(Ordering::Relaxed) {
            t += 1;
            m.set_patch(Some((Rect::new(0.0, 0.0, 1280.0, 720.0), 90 + (t % 8) as u8 * 6)));
            std::thread::sleep(Duration::from_millis(15));
        }
    });
    let provider = Scripted::with(vec!["press d\nwait_change 300\n", "press d\n"], vec![], 700, None);
    let report = AgentRunner::new(mock, provider.clone())
        .run(RunOptions { freeze_threshold_steps: 3, max_steps: 6, ..opts("fight") }, Arc::new(AtomicBool::new(false)))
        .await
        .unwrap();
    moving.store(false, Ordering::Relaxed);
    camera.join().unwrap();
    assert_eq!(report.total_steps, 6, "{report:#?}");
    assert!(!report.anomalies.iter().any(|a| a.contains("freeze") || a.contains("no reaction")), "{report:#?}");
    let prompts = provider.agent_prompts();
    assert!(prompts[1].contains("cannot be measured"), "{}", prompts[1]);
    assert!(prompts[1].contains("cannot tell whether the screen changed"), "{}", prompts[1]);
}

#[tokio::test]
async fn a_wait_for_what_has_already_come_is_short_and_says_so() {
    let provider = Scripted::new(vec!["click 500 500\n", "wait_change\n", "wait_change 300\n", "fail \"end\"\n"], vec![]);
    let _ = AgentRunner::new(Arc::new(MockPlatform::new()), provider.clone())
        .run(opts("open the list"), Arc::new(AtomicBool::new(false)))
        .await
        .unwrap();
    let third = &provider.agent_prompts()[2];
    assert!(third.contains("Your input before had already changed the screen"), "{third}");
    assert!(!third.contains("TIMED OUT"), "{third}");
    // Less than the usual 5 s, also on a busy computer.
    let waited = third.split("nothing more changed in ").nth(1).and_then(|t| t.split(' ').next()).unwrap();
    assert!((1900..4500).contains(&waited.parse::<u64>().unwrap()), "{third}");
}

#[tokio::test]
async fn a_long_wait_for_something_still_to_come_is_not_cut_short() {
    // The click shows at once that the search began; what it is for comes 4 s later.
    let mock = Arc::new(MockPlatform::new());
    mock.set_effect_area(Some(Rect::new(100.0, 40.0, 400.0, 200.0)));
    let m = mock.clone();
    let provider = Scripted::thinking(
        vec!["click 500 500\n", "wait_change 30000\n", "fail \"end\"\n"],
        0,
        Some(Box::new(move |turn| {
            if turn == 1 {
                let m = m.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(4000));
                    m.set_patch(Some((Rect::new(600.0, 300.0, 400.0, 300.0), 220)));
                });
            }
        })),
    );
    let _ = AgentRunner::new(mock, provider.clone())
        .run(opts("find a match"), Arc::new(AtomicBool::new(false)))
        .await
        .unwrap();
    let third = &provider.agent_prompts()[2];
    assert!(third.contains("wait_change 30000 -> screen changed after"), "{third}");
}

#[tokio::test]
async fn a_wait_for_what_came_while_the_model_was_thinking_ends_at_once() {
    // The new screen is there 400 ms after the screenshot, well before the reply.
    let mock = Arc::new(MockPlatform::new());
    let m = mock.clone();
    let provider = Scripted::thinking(
        vec!["wait_change 9000\n", "fail \"end\"\n"],
        1500,
        Some(Box::new(move |turn| {
            if turn == 0 {
                let m = m.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(400));
                    m.set_patch(Some((Rect::new(100.0, 100.0, 1000.0, 500.0), 220)));
                });
            }
        })),
    );
    let _ = AgentRunner::new(mock, provider.clone())
        .run(opts("wait for the loading screen"), Arc::new(AtomicBool::new(false)))
        .await
        .unwrap();
    let second = &provider.agent_prompts()[1];
    let waited = second.split("screen changed after ").nth(1).and_then(|t| t.split(' ').next()).expect(second);
    assert!(waited.parse::<u64>().unwrap() < 3000, "{second}");
}

#[tokio::test]
async fn permission_denied_stops_the_run_as_inconclusive() {
    let reason = "this game runs as administrator";
    for mode in [ExecutionMode::Foreground, ExecutionMode::Background] {
        let mock = Arc::new(MockPlatform::new());
        mock.set_permission_denied(Some(reason.into()));
        let platform: Arc<dyn DesktopPlatform> = mock.clone();
        let ctx = context(&platform, mode).await;
        let stop = AtomicBool::new(false);
        let mut credit = WaitBudget::zero();

        let batch = execute_batch(&platform, &ctx, &script("click 500 500\nwait_change 2000"), &mut credit, &stop, 1, None).await;
        assert_eq!(batch.outcomes.len(), 1, "must stop batch after permission denied: {batch:#?}");
        assert!(!batch.outcomes[0].ok && batch.outcomes[0].blocked, "{batch:#?}");
        assert!(batch.outcomes[0].error.as_deref().unwrap().contains(reason), "{batch:#?}");

        let provider = Scripted::new(vec!["click 500 500\n", "click 500 500\n"], vec![]);
        let report = AgentRunner::new(mock.clone(), provider)
            .run(
                RunOptions {
                    mode,
                    ..opts("press start")
                },
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .unwrap();
        assert!(!report.passed && report.inconclusive, "{report:#?}");
        assert_eq!(report.total_steps, 1, "must not spin on permission denied: {report:#?}");
        assert!(report.summary.contains(reason), "{}", report.summary);
        assert!(mock.recorded_events().is_empty(), "{:?}", mock.recorded_events());
    }

    // Even when another app is in front, foreground mode reports permission denied directly
    // instead of stealing focus or claiming the window could not be brought forward.
    let mock = Arc::new(MockPlatform::new());
    mock.set_front_pid(Some(999));
    mock.set_permission_denied(Some(reason.into()));
    let platform: Arc<dyn DesktopPlatform> = mock.clone();
    let ctx = context(&platform, ExecutionMode::Foreground).await;
    let batch = execute_batch(
        &platform,
        &ctx,
        &script("click 500 500"),
        &mut WaitBudget::zero(),
        &AtomicBool::new(false),
        1,
        None,
    )
    .await;
    assert!(!batch.outcomes[0].ok && batch.outcomes[0].blocked, "{batch:#?}");
    assert!(batch.outcomes[0].error.as_deref().unwrap().contains(reason), "{batch:#?}");
    assert_eq!(platform.foreground_pid(), Some(999), "must not steal focus");
    assert!(mock.recorded_events().is_empty(), "{:?}", mock.recorded_events());
}

#[tokio::test]
async fn foreground_focus_restore_returns_users_window_unless_they_switched() {
    let mock = Arc::new(MockPlatform::new());
    let user_win = MockPlatform::window(2002, 8888, "UserChat");
    let mut game_win = MockPlatform::window(1001, 4242, "DemoGame");
    game_win.is_focused = false;
    mock.set_windows(vec![game_win.clone(), user_win.clone()]);
    mock.set_front_pid(Some(8888));
    let platform: Arc<dyn DesktopPlatform> = mock.clone();

    // Captures UserChat before focusing DemoGame, then hands focus back once done.
    let prev = zeroframe_engine::capture_user_focus(&platform, Some(&game_win), ExecutionMode::Foreground);
    assert_eq!(prev, Some((2002, 8888)));
    zeroframe_engine::ensure_target_focused(&platform, Some(&game_win), ExecutionMode::Foreground).await;
    assert_eq!(platform.foreground_pid(), Some(4242));
    zeroframe_engine::restore_user_focus(&platform, prev, Some(4242)).await;
    assert_eq!(platform.foreground_pid(), Some(8888));

    // If the user switched to a third app (pid 7777) mid-batch, restore must not override them.
    mock.set_front_pid(Some(7777));
    zeroframe_engine::restore_user_focus(&platform, prev, Some(4242)).await;
    assert_eq!(platform.foreground_pid(), Some(7777));
}

#[tokio::test]
async fn foreground_human_pointer_movement_yields_mid_batch() {
    let mock = Arc::new(MockPlatform::new());
    let platform: Arc<dyn DesktopPlatform> = mock.clone();
    let ctx = context(&platform, ExecutionMode::Foreground).await;

    // Simulate the user physically moving their mouse across the screen during `wait 80`.
    let mover: Arc<dyn DesktopPlatform> = mock.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        let _ = mover
            .move_mouse(
                zeroframe_core::Point::new(900.0, 600.0),
                zeroframe_core::CursorSpeed::Fast,
            )
            .await;
    });

    let batch = execute_batch(
        &platform,
        &ctx,
        &script("wait 80\nclick 500 500"),
        &mut WaitBudget::zero(),
        &AtomicBool::new(false),
        1,
        None,
    )
    .await;

    assert!(batch.stopped, "{batch:#?}");
    assert_eq!(batch.outcomes.len(), 2, "{batch:#?}");
    assert!(batch.outcomes[0].ok);
    assert!(!batch.outcomes[1].ok && batch.outcomes[1].blocked, "{batch:#?}");
    assert!(
        batch.outcomes[1]
            .error
            .as_deref()
            .unwrap_or("")
            .contains("human input active"),
        "{batch:#?}"
    );
    assert!(
        !mock.recorded_events().iter().any(|e| e.starts_with("click ")),
        "must not click after user moved the mouse: {:?}",
        mock.recorded_events()
    );
}

#[tokio::test]
async fn auto_mode_stays_pure_background_when_window_reacts() {
    let mock = Arc::new(MockPlatform::new());
    let user_win = MockPlatform::window(2002, 8888, "UserChat");
    let mut game_win = MockPlatform::window(1001, 4242, "DemoGame");
    game_win.is_focused = false;
    mock.set_windows(vec![game_win, user_win]);
    mock.set_front_pid(Some(8888));
    let platform: Arc<dyn DesktopPlatform> = mock.clone();

    // 1. Batch execution in default Auto mode: never focuses or steals foreground.
    let ctx = context(&platform, ExecutionMode::Auto).await;
    let batch = execute_batch(
        &platform,
        &ctx,
        &script("click 500 500"),
        &mut WaitBudget::zero(),
        &AtomicBool::new(false),
        1,
        None,
    )
    .await;
    assert_eq!(batch.screen_changed, Some(true), "{batch:#?}");
    assert!(!batch.degraded_to_foreground, "{batch:#?}");
    assert_eq!(batch.effective_mode, Some(ExecutionMode::Background));
    assert_eq!(platform.foreground_pid(), Some(8888));
    assert!(
        mock.recorded_events().iter().all(|e| e.starts_with("bg ")),
        "must stay 100% background: {:?}",
        mock.recorded_events()
    );

    // 2. Full AgentRunner in default Auto mode: stays pure background and passes.
    let provider = Scripted::new(
        vec!["click 500 500\n", "done \"started\"\n"],
        vec!["pass 1 #2 \"started\"\n"],
    );
    let report = AgentRunner::new(mock.clone(), provider)
        .run(opts("start the game"), Arc::new(AtomicBool::new(false)))
        .await
        .unwrap();
    assert!(report.passed, "{report:#?}");
    assert_eq!(platform.foreground_pid(), Some(8888));
    assert!(
        mock.recorded_events().iter().all(|e| e.starts_with("bg ")),
        "runner must never focus or send foreground input when background works: {:?}",
        mock.recorded_events()
    );
}

#[tokio::test]
async fn auto_mode_degrades_to_brief_foreground_burst_only_when_background_ignored() {
    let mock = Arc::new(MockPlatform::new());
    let user_win = MockPlatform::window(2002, 8888, "UserChat");
    let mut game_win = MockPlatform::window(1001, 4242, "DemoGame");
    game_win.is_focused = false;
    mock.set_windows(vec![game_win, user_win]);
    mock.set_front_pid(Some(8888));
    mock.set_ignore_background(true);
    let platform: Arc<dyn DesktopPlatform> = mock.clone();

    // 1. Batch execution: tries background first, sees no reaction, degrades to foreground burst,
    //    and hands focus straight back to UserChat (8888).
    let ctx = context(&platform, ExecutionMode::Auto).await;
    let batch = execute_batch(
        &platform,
        &ctx,
        &script("click 500 500"),
        &mut WaitBudget::zero(),
        &AtomicBool::new(false),
        1,
        None,
    )
    .await;
    assert!(batch.degraded_to_foreground, "{batch:#?}");
    assert_eq!(batch.effective_mode, Some(ExecutionMode::Foreground));
    assert_eq!(batch.screen_changed, Some(true), "{batch:#?}");
    assert_eq!(
        platform.foreground_pid(),
        Some(8888),
        "user focus must be restored immediately after fallback burst"
    );
    let evs = mock.recorded_events();
    assert!(evs.iter().any(|e| e.starts_with("bg ")), "must probe background first: {evs:?}");
    assert!(evs.iter().any(|e| e.starts_with("click ")), "must degrade to foreground click: {evs:?}");

    // 2. Full AgentRunner in default Auto mode against a RawInput game:
    //    probes background for 2 turns, degrades automatically on turn 3, passes, and restores focus.
    let mock2 = Arc::new(MockPlatform::new());
    let user_win2 = MockPlatform::window(2002, 8888, "UserChat");
    let mut game_win2 = MockPlatform::window(1001, 4242, "DemoGame");
    game_win2.is_focused = false;
    mock2.set_windows(vec![game_win2, user_win2]);
    mock2.set_front_pid(Some(8888));
    mock2.set_ignore_background(true);
    let provider = Scripted::new(
        vec![
            "click 500 500\n",
            "click 500 500\n",
            "click 500 500\n",
            "done \"entered battle\"\n",
        ],
        vec!["pass 1 #2 \"battle started\"\n"],
    );
    let report = AgentRunner::new(mock2.clone(), provider)
        .run(opts("enter battle"), Arc::new(AtomicBool::new(false)))
        .await
        .unwrap();
    assert!(report.passed, "{report:#?}");
    assert_eq!(
        mock2.foreground_pid(),
        Some(8888),
        "runner must restore user focus between turns and at run end"
    );
    let evs2 = mock2.recorded_events();
    assert_eq!(
        evs2.iter().filter(|e| e.starts_with("bg ")).count(),
        2,
        "must try background for 2 turns before degrading: {evs2:?}"
    );
    assert!(
        evs2.iter().any(|e| e.starts_with("click ")),
        "must deliver foreground click after degrading: {evs2:?}"
    );
}

#[tokio::test]
async fn agent_runner_yields_when_human_moves_mouse_mid_burst() {
    let mock = Arc::new(MockPlatform::new());
    let user_win = MockPlatform::window(2002, 8888, "UserChat");
    let mut game_win = MockPlatform::window(1001, 4242, "DemoGame");
    game_win.is_focused = false;
    mock.set_windows(vec![game_win, user_win]);
    mock.set_front_pid(Some(8888));

    let mover: Arc<dyn DesktopPlatform> = mock.clone();
    let provider = Scripted::thinking(
        vec!["wait 80\nclick 500 500\n"],
        0,
        Some(Box::new(move |_| {
            let mover = mover.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                let _ = mover
                    .move_mouse(
                        zeroframe_core::Point::new(1000.0, 650.0),
                        zeroframe_core::CursorSpeed::Fast,
                    )
                    .await;
            });
        })),
    );
    let report = AgentRunner::new(mock.clone(), provider)
        .run(
            RunOptions {
                mode: ExecutionMode::Foreground,
                ..opts("click start")
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
    assert!(!report.passed && report.inconclusive, "{report:#?}");
    assert!(
        report.summary.contains("human input active"),
        "expected human-yield stop: {}",
        report.summary
    );
    assert!(
        !mock.recorded_events().iter().any(|e| e.starts_with("click ")),
        "must not click after human moved mouse: {:?}",
        mock.recorded_events()
    );
    assert_eq!(mock.foreground_pid(), Some(8888));
}

#[tokio::test]
async fn live_session_reuses_session_id_steers_on_scene_jump_and_barges_in_mid_reply() {
    use futures_util::stream;
    use tokio::sync::mpsc;

    struct LiveMockProvider {
        requests: Mutex<Vec<VisionRequest>>,
        steers: Mutex<Vec<(String, usize)>>,
        ended: Mutex<Vec<String>>,
        barge_mode: bool,
    }

    #[async_trait::async_trait]
    impl VisionProvider for LiveMockProvider {
        fn id(&self) -> &str {
            "codex-cli"
        }
        fn model(&self) -> &str {
            "gpt-5.6-terra"
        }
        fn coord_space(&self) -> CoordSpace {
            CoordSpace::Norm1000
        }
        fn auth_mode(&self) -> AuthMode {
            AuthMode::SubscriptionCli
        }
        fn supports_live_session(&self) -> bool {
            true
        }
        async fn stream(&self, req: VisionRequest) -> zeroframe_providers::Result<TextStream> {
            let is_rev = is_review(&req);
            let turn_idx = {
                let mut log = self.requests.lock().unwrap();
                log.push(req);
                log.iter().filter(|r| !is_review(r)).count()
            };
            if is_rev {
                return Ok(Box::pin(stream::iter(vec![Ok(
                    "pass 1 #2 \"verified\"\n".to_string(),
                )])));
            }
            let (tx, rx) = mpsc::channel::<zeroframe_providers::Result<String>>(8);
            let barge_mode = self.barge_mode;
            tokio::spawn(async move {
                if barge_mode {
                    if turn_idx == 1 {
                        let _ = tx.send(Ok("click 500 500\n".to_string())).await;
                        tokio::time::sleep(Duration::from_millis(450)).await;
                        let _ = tx.send(Ok("click 100 100\n".to_string())).await;
                    } else {
                        let _ = tx.send(Ok("done \"barged in cleanly\"\n".to_string())).await;
                    }
                } else if turn_idx == 1 {
                    tokio::time::sleep(Duration::from_millis(320)).await;
                    let _ = tx.send(Ok("click 500 500\n".to_string())).await;
                } else {
                    let _ = tx.send(Ok("done \"steered and done\"\n".to_string())).await;
                }
            });
            let out = stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            });
            Ok(Box::pin(out))
        }
        async fn steer_session(
            &self,
            session_id: &str,
            images: &[Vec<u8>],
            _note: &str,
        ) -> zeroframe_providers::Result<bool> {
            self.steers
                .lock()
                .unwrap()
                .push((session_id.to_string(), images.len()));
            Ok(true)
        }
        async fn end_session(&self, session_id: &str) {
            self.ended.lock().unwrap().push(session_id.to_string());
        }
    }

    // 1. Mid-think scene jump triggers `steer_session`, agent turns share `session_id`,
    //    reviewer gets `session_id: None`, and `end_session` runs at completion.
    let mock = Arc::new(MockPlatform::new());
    let bumper = mock.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(120)).await;
        bumper.bump_scene(235);
    });
    let prov = Arc::new(LiveMockProvider {
        requests: Mutex::default(),
        steers: Mutex::default(),
        ended: Mutex::default(),
        barge_mode: false,
    });
    let report = AgentRunner::new(mock, prov.clone())
        .run(opts("handle popup and finish"), Arc::new(AtomicBool::new(false)))
        .await
        .unwrap();
    assert!(report.passed, "{report:#?}");
    let reqs = prov.requests.lock().unwrap().clone();
    let agent_sids: Vec<_> = reqs
        .iter()
        .filter(|r| !is_review(r))
        .map(|r| r.session_id.clone())
        .collect();
    assert!(agent_sids.len() >= 2);
    assert!(agent_sids.iter().all(|s| s.as_deref() == Some(report.run_id.as_str())), "{agent_sids:?}");
    let rev_sids: Vec<_> = reqs
        .iter()
        .filter(|r| is_review(r))
        .map(|r| r.session_id.clone())
        .collect();
    assert_eq!(rev_sids, vec![None], "reviewer must stay strictly isolated from tester session");
    let steers = prov.steers.lock().unwrap().clone();
    assert_eq!(steers, vec![(report.run_id.clone(), 1)], "expected mid-think steer_session with fresh JPEG");
    assert_eq!(*prov.ended.lock().unwrap(), vec![report.run_id.clone()]);

    // 2. Mid-reply scene jump after first input interrupts stale follow-up action (`click 100 100`).
    let mock2 = Arc::new(MockPlatform::new());
    let prov2 = Arc::new(LiveMockProvider {
        requests: Mutex::default(),
        steers: Mutex::default(),
        ended: Mutex::default(),
        barge_mode: true,
    });
    let report2 = AgentRunner::new(mock2.clone(), prov2.clone())
        .run(opts("click once and enter new scene"), Arc::new(AtomicBool::new(false)))
        .await
        .unwrap();
    assert!(report2.passed, "{report2:#?}");
    assert_eq!(
        delivered_clicks(&mock2),
        1,
        "stale second click must be dropped by mid-reply barge-in: {:?}",
        mock2.recorded_events()
    );
    assert_eq!(*prov2.ended.lock().unwrap(), vec![report2.run_id.clone()]);
}

/// `DemoGame` in the background while the user works in another window, and one batch in `auto` mode.
async fn auto_batches(mock: &Arc<MockPlatform>, scripts: &[&str]) -> Vec<zeroframe_engine::BatchOutcome> {
    let mut game = MockPlatform::window(1001, 4242, "DemoGame");
    game.is_focused = false;
    mock.set_windows(vec![game, MockPlatform::window(2002, 8888, "UserChat")]);
    mock.set_front_pid(Some(8888));
    let platform: Arc<dyn DesktopPlatform> = mock.clone();
    let ctx = context(&platform, ExecutionMode::Auto).await;
    let mut results = Vec::new();
    for s in scripts {
        let stop = AtomicBool::new(false);
        results.push(execute_batch(&platform, &ctx, &script(s), &mut WaitBudget::zero(), &stop, 1, None).await);
    }
    results
}

fn clicks(mock: &MockPlatform) -> usize {
    mock.recorded_events().iter().filter(|e| e.contains("Click {") || e.starts_with("click ")).count()
}

fn stole_focus(mock: &MockPlatform) -> bool {
    mock.recorded_events().iter().any(|e| e.starts_with("focus "))
}

#[tokio::test]
async fn auto_mode_never_repeats_input_that_a_window_is_slow_to_answer() {
    for delay in [400, 1400] {
        let mock = Arc::new(MockPlatform::new());
        mock.set_effect_delay_ms(delay);
        let batch = &auto_batches(&mock, &["click 500 500"]).await[0];
        assert_eq!(clicks(&mock), 1, "a shop would have sold it twice: {:?}", mock.recorded_events());
        assert!(!stole_focus(&mock) && !batch.degraded_to_foreground, "{batch:#?}");
        assert_eq!(batch.screen_changed, Some(true), "{batch:#?}");
    }
}

#[tokio::test]
async fn auto_mode_never_repeats_input_that_changed_only_a_little() {
    let mock = Arc::new(MockPlatform::new());
    mock.set_effect_area(Some(Rect::new(600.0, 300.0, 20.0, 20.0)));
    let batch = &auto_batches(&mock, &["click 500 500"]).await[0];
    assert_eq!(clicks(&mock), 1, "{:?}", mock.recorded_events());
    assert!(!stole_focus(&mock), "{batch:#?}");
    assert_eq!(batch.screen_changed, None, "{batch:#?}");
    assert!(batch.hint.as_deref().unwrap().contains("small part"), "{batch:#?}");
}

#[tokio::test]
async fn auto_mode_takes_silence_for_deafness_only_where_it_can_be() {
    // Moving the pointer often changes nothing.
    let mock = Arc::new(MockPlatform::new());
    auto_batches(&mock, &["move 500 500"]).await;
    assert!(!stole_focus(&mock), "{:?}", mock.recorded_events());

    // A window that took a click before did take this one too, whatever it shows.
    let mock = Arc::new(MockPlatform::new());
    auto_batches(&mock, &["click 500 500"]).await;
    mock.set_frozen(true);
    let platform: Arc<dyn DesktopPlatform> = mock.clone();
    let ctx = context(&platform, ExecutionMode::Auto).await;
    let mut seen = Vec::new();
    for frozen in [false, true] {
        mock.set_frozen(frozen);
        let stop = AtomicBool::new(false);
        seen.push(execute_batch(&platform, &ctx, &script("click 500 500"), &mut WaitBudget::zero(), &stop, 1, None).await);
    }
    assert_eq!(clicks(&mock), 3, "{:?}", mock.recorded_events());
    assert!(!stole_focus(&mock), "{:?}", mock.recorded_events());
    // The first batch's effect is not taken for the second one's.
    assert_eq!((seen[0].screen_changed, seen[1].screen_changed), (Some(true), Some(false)), "{seen:#?}");
    assert!(seen[1].hint.as_deref().unwrap().contains("not repeated"), "{seen:#?}");
}
