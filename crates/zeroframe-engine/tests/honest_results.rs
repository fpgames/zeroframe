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
use zeroframe_platform::mock::{MockPlatform, Twitch};
use zeroframe_providers::{AuthMode, TextStream, VisionProvider, VisionRequest};

/// Replies to the agent and to the reviewer from separate scripts, and keeps every request.
struct Scripted {
    agent: Vec<&'static str>,
    reviewer: Vec<&'static str>,
    turns: Mutex<(usize, usize)>,
    requests: Mutex<Vec<VisionRequest>>,
    /// How long the agent thinks before each reply; the runner watches the screen meanwhile.
    think: Duration,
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
    r.system.contains("strict QA reviewer")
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
    mock.set_frozen(true);
    let provider = Scripted::new(vec!["click 500 500\n"], vec![]);
    let runner = AgentRunner::new(mock.clone(), provider.clone());
    let report = runner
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
    assert!(!report.passed);
    assert!(report.anomalies.iter().any(|a| a.contains("freeze")), "{report:#?}");
    assert!(provider.agent_prompts()[1].contains("reacted to your last inputs: NO"));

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
    let junit = zeroframe_core::render_run_junit_xml(&report);
    assert!(junit.contains("<failure") && junit.contains("Volume slider is at 0"), "{junit}");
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
    let sheet = image::load_from_memory(review.jpeg.as_deref().unwrap()).unwrap();
    assert!(sheet.width() > 1280 && sheet.width() <= 1568, "a contact sheet, not one frame: {}", sheet.width());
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
            "#2: settings page with a volume slider\nreject \"it is the settings page, not the shop\"\n",
            "#1: lobby\n#2: shop dialog\npass 1 #2 \"shop dialog with items\"\n",
            "#2: shop dialog listing items and prices\nconfirm\n",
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
    assert!(reviews[1].system.contains("closer look"));
    assert!(reviews[1].user.contains("The first review passed it. Evidence named: \"shop dialog\""), "{}", reviews[1].user);
    assert!(reviews[1].user.contains("#2 now"), "{}", reviews[1].user);
    // The rejected closer look sent the tester back to work with the reason.
    let retry = provider.agent_prompts().last().cloned().unwrap();
    assert!(retry.contains("did not confirm it: it is the settings page"), "{retry}");
    // Every review's prompts and replies are kept next to the trace.
    let run_dir = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    let transcripts: Vec<String> = std::fs::read_dir(&run_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with("_verify.txt"))
        .map(|e| std::fs::read_to_string(e.path()).unwrap())
        .collect();
    assert_eq!(transcripts.len(), 2);
    assert!(transcripts.iter().any(|t| t.contains("== closer look: The shop is open (#2) ==") && t.contains("reject")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_closer_look_turns_a_misread_failure_into_unsure() {
    let provider = Scripted::new(
        vec!["click 500 500\n", "done \"room open\"\n", "done \"room open\"\n"],
        vec![
            "#1: lobby\n#2: room\nfail 1 #2 \"a login button on the 2P seat\"\n",
            "#2: room, 1P seated, a yellow play-with-bot button on the 2P seat\nreject \"it is the play-with-bot button, there is no login button\"\n",
            "#1: lobby\n#2: room\npass 1 #2 \"room with 1P seated\"\n",
            "#2: room, 1P seated\nconfirm\n",
        ],
    );
    let report = AgentRunner::new(Arc::new(MockPlatform::new()), provider.clone())
        .run(
            RunOptions {
                expectations: vec!["The room is open with 1P seated".into()],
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
    assert!(reviews[1].user.contains("The first review failed it."), "{}", reviews[1].user);
    // The tester is told the failure was not confirmed, not that the run failed.
    let retry = provider.agent_prompts().last().cloned().unwrap();
    assert!(retry.contains("did not confirm the failure: it is the play-with-bot button"), "{retry}");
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
    let rebuilt = zeroframe_engine::rebuild_review(&run_dir, None, None).unwrap();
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
    let again = Scripted::new(vec![], vec!["#1: lobby\n#2: shop\n#3: lobby\npass 1 #2,#3 \"shop, then lobby\"\n", "#2: shop\n#3: lobby\nconfirm\n"]);
    let mut usage = zeroframe_core::TokenUsage::default();
    let out = zeroframe_engine::review(
        again.as_ref(),
        &zeroframe_engine::ReviewInput {
            task: &rebuilt.task,
            checks: &rebuilt.checks,
            shots: &rebuilt.shots,
            inputs: &rebuilt.inputs,
            facts: &rebuilt.facts,
            mode: zeroframe_engine::ReviewMode::CloseLook,
        },
        &mut usage,
    )
    .await;
    assert!(out.checks[0].passed(), "{:#?}", out.checks);
    assert_eq!(usage.llm_turns, 2);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The `click` and `click_effect` events of the run saved under `dir`.
fn click_events(dir: &std::path::Path) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
    let run_dir = std::fs::read_dir(dir).unwrap().next().unwrap().unwrap().path();
    let text = std::fs::read_to_string(run_dir.join("trace.jsonl")).unwrap();
    let events: Vec<serde_json::Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let of = |kind: &str| events.iter().filter(|e| e["event"] == kind).cloned().collect::<Vec<_>>();
    (of("click"), of("click_effect"))
}

fn delivered_clicks(mock: &MockPlatform) -> usize {
    mock.recorded_events().iter().filter(|e| e.contains("Click {")).count()
}

fn guarded(task: &str, dir: &std::path::Path, on: bool) -> RunOptions {
    RunOptions { click_guard: on, trace_dir: Some(dir.to_path_buf()), ..opts(task) }
}

#[tokio::test]
async fn a_click_planned_on_a_screen_that_changed_since_is_held_back() {
    let dir = std::env::temp_dir().join(format!("zf-click-stale-{}", std::process::id()));
    let mock = Arc::new(MockPlatform::new());
    // `press enter` changes the whole screen; the click after it was planned on the old screenshot.
    let provider = Scripted::new(vec!["press enter\nclick 500 500\n", "click 500 500\n", "fail \"end\"\n"], vec![]);
    let _ = AgentRunner::new(mock.clone(), provider.clone())
        .run(guarded("open the map", &dir, true), Arc::new(AtomicBool::new(false)))
        .await
        .unwrap();
    assert_eq!(delivered_clicks(&mock), 1, "{:?}", mock.recorded_events());
    let second = &provider.agent_prompts()[1];
    assert!(second.contains("click 500 500 -> NOT SENT: the area around the target changed"), "{second}");
    let (clicks, _) = click_events(&dir);
    assert_eq!(clicks.len(), 2, "{clicks:#?}");
    assert_eq!(clicks[0]["sent"], false);
    assert!(clicks[0]["target_change"].as_f64().unwrap() > 0.9);
    assert_eq!(clicks[1]["sent"], true);
    assert!(clicks[1]["preclick_seq"].as_u64().unwrap() > clicks[1]["observed_seq"].as_u64().unwrap());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn with_the_guard_off_every_click_is_sent_and_the_checks_are_recorded() {
    let dir = std::env::temp_dir().join(format!("zf-click-off-{}", std::process::id()));
    let mock = Arc::new(MockPlatform::new());
    mock.set_frozen(true);
    let provider = Scripted::new(
        vec!["click 500 500\nwait 2200\nclick 500 500\n", "click 500 500\nwait 2200\n", "click 500 500\n", "fail \"end\"\n"],
        vec![],
    );
    let _ = AgentRunner::new(mock.clone(), provider.clone())
        .run(guarded("open the map", &dir, false), Arc::new(AtomicBool::new(false)))
        .await
        .unwrap();
    assert_eq!(delivered_clicks(&mock), 4);
    for prompt in provider.agent_prompts() {
        assert!(!prompt.contains("NOT SENT") && !prompt.contains("effect of `"), "{prompt}");
    }
    let (clicks, effects) = click_events(&dir);
    assert_eq!(clicks.len(), 4);
    assert!(clicks.iter().all(|c| c["sent"] == true && c["guard"] == false));
    assert!(clicks[1]["reason"].as_str().unwrap().starts_with("guard off; would not send"), "{clicks:#?}");
    assert!(clicks[3]["reason"].as_str().unwrap().contains("a further click is refused"), "{clicks:#?}");
    assert_eq!(effects.len(), 4);
    assert!(effects.iter().all(|e| e["effect"] != "seen"), "{effects:#?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_click_without_effect_is_not_repeated_blindly() {
    let dir = std::env::temp_dir().join(format!("zf-click-dead-{}", std::process::id()));
    let mock = Arc::new(MockPlatform::new());
    mock.set_frozen(true);
    let provider = Scripted::new(
        vec![
            // Repeated in the same reply after it did nothing: held.
            "click 500 500\nwait 2200\nclick 500 500\n",
            // After a new look, a second try.
            "click 500 500\nwait 2200\n",
            // A third on the same unchanged screen: refused.
            "click 500 500\n",
            // Another target, repeated before its effect is known: held.
            "click 200 200\nclick 200 200\n",
            "fail \"stuck\"\n",
        ],
        vec![],
    );
    let _ = AgentRunner::new(mock.clone(), provider.clone())
        .run(guarded("open the map", &dir, true), Arc::new(AtomicBool::new(false)))
        .await
        .unwrap();
    assert_eq!(delivered_clicks(&mock), 3, "{:?}", mock.recorded_events());
    let prompts = provider.agent_prompts();
    assert!(prompts[1].contains("in this same reply, showed no effect"), "{}", prompts[1]);
    assert!(prompts[1].contains("effect of `click 500 500` (step 1): NO VISIBLE EFFECT"), "{}", prompts[1]);
    assert!(prompts[3].contains("2 clicks on this target on the same unchanged screen showed no effect"), "{}", prompts[3]);
    assert!(prompts[3].contains("a further click is refused"), "{}", prompts[3]);
    assert!(prompts[4].contains("has not shown an effect yet"), "{}", prompts[4]);
    let (clicks, effects) = click_events(&dir);
    let sent: Vec<bool> = clicks.iter().map(|c| c["sent"] == true).collect();
    assert_eq!(sent, [true, false, true, false, true, false]);
    assert_eq!(clicks[2]["attempt"], 2);
    assert_eq!(clicks[3]["earlier_no_effect"], 2);
    assert!(effects.iter().all(|e| e["effect"] != "seen"), "{effects:#?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_target_that_reacts_can_be_clicked_again_at_once() {
    let dir = std::env::temp_dir().join(format!("zf-click-again-{}", std::process::id()));
    let mock = Arc::new(MockPlatform::new());
    let provider = Scripted::new(
        vec!["click 500 500\ndouble 500 500\nclick 500 500\n", "fail \"end\"\n"],
        vec![],
    );
    let _ = AgentRunner::new(mock.clone(), provider.clone())
        .run(guarded("add three", &dir, true), Arc::new(AtomicBool::new(false)))
        .await
        .unwrap();
    assert_eq!(delivered_clicks(&mock), 3, "{:?}", mock.recorded_events());
    assert!(mock.recorded_events().iter().any(|e| e.contains("Click {") && e.contains("count: 2")), "{:?}", mock.recorded_events());
    let second = &provider.agent_prompts()[1];
    assert!(!second.contains("NOT SENT"), "{second}");
    assert!(second.contains("the screen reacted after"), "{second}");
    let (clicks, effects) = click_events(&dir);
    assert!(clicks.iter().all(|c| c["sent"] == true));
    assert!(effects.iter().all(|e| e["effect"] == "seen" || e["effect"] == "unknown"), "{effects:#?}");
    assert!(effects.iter().any(|e| e["effect"] == "seen"), "{effects:#?}");
    // Each click found the screen changed by the one before: a new state, a first attempt.
    assert!(clicks.iter().all(|c| c["attempt"] == 1), "{clicks:#?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// What the run under `dir` recorded as the effect of click `id`.
fn effect_of(effects: &[serde_json::Value], id: &serde_json::Value) -> serde_json::Value {
    effects.iter().find(|e| &e["id"] == id).map(|e| e["effect"].clone()).unwrap_or_default()
}

#[tokio::test]
async fn a_late_reaction_to_one_click_is_not_credited_to_the_next() {
    for on in [true, false] {
        let dir = std::env::temp_dir().join(format!("zf-click-late-{on}-{}", std::process::id()));
        let mock = Arc::new(MockPlatform::new());
        // Like a calculator: a key shows in the display 60 ms after the click; the second target
        // is a blank spot.
        mock.set_effect_delay_ms(60);
        mock.set_effect_area(Some(Rect::new(100.0, 40.0, 1080.0, 100.0)));
        mock.set_dead_area(Some(Rect::new(560.0, 180.0, 160.0, 120.0)));
        let provider = Scripted::new(
            vec![
                "click 137 645\nclick 500 330\nwait 2200\n",
                "click 500 330\nwait 2200\n",
                "click 500 330\n",
                "fail \"end\"\n",
            ],
            vec![],
        );
        let _ = AgentRunner::new(mock.clone(), provider.clone())
            .run(guarded("press 7", &dir, on), Arc::new(AtomicBool::new(false)))
            .await
            .unwrap();
        let (clicks, effects) = click_events(&dir);
        // The blank spot's change, if any, came from the click before it.
        assert_ne!(effect_of(&effects, &clicks[1]["id"]), "seen", "{effects:#?}");
        if on {
            // The first click's effect was waited for, so each click gets its own.
            assert_eq!(effect_of(&effects, &clicks[0]["id"]), "seen", "{effects:#?}");
            assert_eq!(effect_of(&effects, &clicks[1]["id"]), "none", "{effects:#?}");
            // The blank spot is clicked twice, then refused, as when it is clicked alone.
            let sent: Vec<bool> = clicks.iter().map(|c| c["sent"] == true).collect();
            assert_eq!(sent, [true, true, true, false], "{clicks:#?}");
            assert_eq!(delivered_clicks(&mock), 3, "{:?}", mock.recorded_events());
            let second = &provider.agent_prompts()[1];
            assert!(second.contains("effect of `click 137 645` (step 1): the screen reacted"), "{second}");
            assert!(second.contains("effect of `click 500 330` (step 1): NO VISIBLE EFFECT"), "{second}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[tokio::test]
async fn a_click_held_back_for_a_resized_window_leaves_the_next_effect_visible() {
    let dir = std::env::temp_dir().join(format!("zf-click-resize-{}", std::process::id()));
    let mock = Arc::new(MockPlatform::new());
    let m = mock.clone();
    let provider = Scripted::thinking(
        vec![
            "click 300 300\nwait 2200\n",
            // Planned on the screenshot from before the window was made narrower.
            "click 300 300\n",
            "click 300 300\nwait 2200\n",
            "fail \"end\"\n",
        ],
        0,
        Some(Box::new(move |turn| {
            if turn == 1 {
                m.resize_window(1000.0, 720.0);
            }
        })),
    );
    let _ = AgentRunner::new(mock.clone(), provider.clone())
        .run(guarded("press 5", &dir, true), Arc::new(AtomicBool::new(false)))
        .await
        .unwrap();
    let (clicks, effects) = click_events(&dir);
    let sent: Vec<bool> = clicks.iter().map(|c| c["sent"] == true).collect();
    assert_eq!(sent, [true, false, true], "{clicks:#?}");
    assert!(clicks[1]["reason"].as_str().unwrap().contains("changed size or scale"), "{clicks:#?}");
    // The new layout is not taken for the screen's own animation.
    assert_eq!(effect_of(&effects, &clicks[2]["id"]), "seen", "{effects:#?}");
    let fourth = &provider.agent_prompts()[3];
    assert!(fourth.contains("effect of `click 300 300` (step 3): the screen reacted"), "{fourth}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_popup_that_appears_while_the_model_thinks_holds_the_click_back() {
    let dir = std::env::temp_dir().join(format!("zf-click-popup-{}", std::process::id()));
    let mock = Arc::new(MockPlatform::new());
    let m = mock.clone();
    let provider = Scripted::thinking(
        vec!["click 500 500\n", "click 500 500\nwait 2200\n", "fail \"end\"\n"],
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
    let _ = AgentRunner::new(mock.clone(), provider.clone())
        .run(guarded("open the map", &dir, true), Arc::new(AtomicBool::new(false)))
        .await
        .unwrap();
    let (clicks, effects) = click_events(&dir);
    let sent: Vec<bool> = clicks.iter().map(|c| c["sent"] == true).collect();
    assert_eq!(sent, [false, true], "{clicks:#?}");
    assert!(clicks[0]["reason"].as_str().unwrap().contains("the area around the target changed"), "{clicks:#?}");
    assert_eq!(effect_of(&effects, &clicks[1]["id"]), "seen", "{effects:#?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_target_in_an_animated_area_is_not_held_back() {
    let dir = std::env::temp_dir().join(format!("zf-click-anim-{}", std::process::id()));
    let mock = Arc::new(MockPlatform::new());
    // The band across the top moves on every frame; the target lies in it.
    mock.set_animated(true);
    let provider = Scripted::thinking(vec!["click 500 100\nwait 2200\n", "fail \"end\"\n"], 1200, None);
    let _ = AgentRunner::new(mock.clone(), provider.clone())
        .run(guarded("open the map", &dir, true), Arc::new(AtomicBool::new(false)))
        .await
        .unwrap();
    let (clicks, effects) = click_events(&dir);
    assert_eq!(clicks.len(), 1, "{clicks:#?}");
    assert_eq!(clicks[0]["sent"], true, "{clicks:#?}");
    assert!(clicks[0]["reason"].is_null(), "{clicks:#?}");
    assert_eq!(effect_of(&effects, &clicks[0]["id"]), "seen", "{effects:#?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_instant_reply_does_not_mistake_the_animation_for_a_change_or_an_effect() {
    // The model answers before any frame was learned. The band across the top keeps moving; the
    // clicks themselves do nothing.
    for (y, name) in [(700, "outside it"), (100, "in the band")] {
        let dir = std::env::temp_dir().join(format!("zf-click-instant-{y}-{}", std::process::id()));
        let mock = Arc::new(MockPlatform::new());
        mock.set_animated(true);
        mock.set_frozen(true);
        let first: &'static str = if y == 100 { "click 500 100\nwait 2200\n" } else { "click 500 700\nwait 2200\n" };
        let provider = Scripted::new(vec![first, "fail \"end\"\n"], vec![]);
        let _ = AgentRunner::new(mock.clone(), provider.clone())
            .run(guarded("open the map", &dir, true), Arc::new(AtomicBool::new(false)))
            .await
            .unwrap();
        let (clicks, effects) = click_events(&dir);
        assert_eq!(clicks.len(), 1, "{name}: {clicks:#?}");
        assert_eq!(clicks[0]["sent"], true, "{name}: {clicks:#?}");
        assert_eq!(effect_of(&effects, &clicks[0]["id"]), "none", "{name}: {effects:#?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// A menu whose background twitches now and then, away from the target: an outlined tab, two
/// glints, a drifting spark. Each lights up 30-90 cells for 0.1-0.5 s every 2-4 s.
fn twitching_menu() -> Vec<Twitch> {
    let t = |x: f64, y: f64, w: f64, h: f64, start_ms: u64, period_ms: u64, on_ms: u64| Twitch {
        area: Rect::new(x, y, w, h),
        start_ms,
        period_ms,
        on_ms,
    };
    vec![
        t(780.0, 60.0, 90.0, 18.0, 300, 2300, 300),
        t(700.0, 380.0, 70.0, 18.0, 900, 3100, 450),
        t(1200.0, 300.0, 40.0, 14.0, 1500, 3700, 200),
        t(900.0, 600.0, 10.0, 9.0, 0, 700, 350),
    ]
}

#[tokio::test]
async fn a_twitching_background_does_not_pass_for_the_effect_of_a_dead_click() {
    for on in [true, false] {
        let dir = std::env::temp_dir().join(format!("zf-click-twitch-{on}-{}", std::process::id()));
        let mock = Arc::new(MockPlatform::new());
        mock.set_frozen(true); // the target is dead
        mock.set_twitches(twitching_menu());
        let mut replies = vec!["click 460 190\n"; 6];
        replies.push("fail \"stuck\"\n");
        let provider = Scripted::thinking(replies, 1800, None);
        let _ = AgentRunner::new(mock.clone(), provider.clone())
            .run(guarded("open the settings", &dir, on), Arc::new(AtomicBool::new(false)))
            .await
            .unwrap();
        let (clicks, effects) = click_events(&dir);
        assert!(effects.iter().all(|e| e["effect"] != "seen"), "guard {on}: {effects:#?}");
        let held = clicks.iter().filter(|c| c["reason"].as_str().is_some_and(|r| r.contains("a further click is refused"))).count();
        if on {
            // Two tries, then refused each time.
            assert_eq!(delivered_clicks(&mock), 2, "{clicks:#?} {effects:#?}");
            assert_eq!(held, 4, "{clicks:#?}");
        } else {
            assert_eq!(delivered_clicks(&mock), 6);
            assert!(held >= 2, "{clicks:#?} {effects:#?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[tokio::test]
async fn a_small_lasting_change_away_from_the_target_is_an_effect() {
    for twitching in [false, true] {
        let dir = std::env::temp_dir().join(format!("zf-click-small-{twitching}-{}", std::process::id()));
        let mock = Arc::new(MockPlatform::new());
        // One digit of a calculator's display changes, far from the keys.
        if twitching {
            mock.set_twitches(twitching_menu());
        }
        mock.set_effect_delay_ms(60);
        mock.set_effect_area(Some(Rect::new(1100.0, 80.0, 50.0, 45.0)));
        mock.set_dead_area(Some(Rect::new(560.0, 180.0, 160.0, 120.0)));
        let provider = Scripted::thinking(
            vec![
                "click 137 645\nclick 500 330\nwait 2200\n",
                // A working key pressed again and again is never held back.
                "click 137 645\n",
                "click 137 645\n",
                "click 137 645\nwait 2200\n",
                "fail \"end\"\n",
            ],
            900,
            None,
        );
        let _ = AgentRunner::new(mock.clone(), provider.clone())
            .run(guarded("press 7", &dir, true), Arc::new(AtomicBool::new(false)))
            .await
            .unwrap();
        let (clicks, effects) = click_events(&dir);
        assert_eq!(delivered_clicks(&mock), 5, "twitching {twitching}: {clicks:#?}");
        let seen: Vec<_> = clicks.iter().map(|c| effect_of(&effects, &c["id"])).collect();
        // The second click hits a blank spot; the background may twitch right after a click.
        assert_ne!(seen[1], "seen", "twitching {twitching}: {effects:#?}");
        if !twitching {
            // Never taken for dead. An unoptimised build may look too seldom to be sure.
            assert!(seen.iter().enumerate().all(|(i, e)| i == 1 || e != "none"), "{effects:#?}");
            if !cfg!(debug_assertions) {
                assert!(seen.iter().enumerate().all(|(i, e)| i == 1 || e == "seen"), "{effects:#?}");
                let first = effects.iter().find(|e| e["id"] == clicks[0]["id"]).unwrap();
                assert!(first["after_ms"].as_u64().unwrap() < 400, "when it changed, not when it was sure: {first:#?}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
