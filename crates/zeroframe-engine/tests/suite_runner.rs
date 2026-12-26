use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use async_trait::async_trait;
use futures_util::stream;
use zeroframe_core::{CoordSpace, ExecutionMode};
use zeroframe_engine::{SuiteRunOptions, SuiteRunner, TestSuiteSpec};
use zeroframe_platform::DesktopPlatform;
use zeroframe_platform::mock::MockPlatform;
use zeroframe_providers::{AuthMode, TextStream, VisionProvider, VisionRequest};

struct FlakyAiProvider {
    calls: AtomicU32,
}

#[async_trait]
impl VisionProvider for FlakyAiProvider {
    fn id(&self) -> &str {
        "flaky-mock"
    }
    fn model(&self) -> &str {
        "flaky-v1"
    }
    fn coord_space(&self) -> CoordSpace {
        CoordSpace::Norm1000
    }
    fn auth_mode(&self) -> AuthMode {
        AuthMode::Local
    }
    async fn stream(&self, req: VisionRequest) -> zeroframe_providers::Result<TextStream> {
        let text = if req.system.contains("experienced QA reviewer") {
            match self.calls.load(Ordering::SeqCst) {
                1 => "fail 1 #1 \"still loading\"\ncause app \"the loading never ends\"\n",
                _ => "pass 1 #1 \"shop dialog with items visible\"\n",
            }
        } else {
            match self.calls.fetch_add(1, Ordering::SeqCst) {
                0 => "fail \"transient loading glitch\"\n",
                1 => "click 500 400\ncheckpoint \"ai_shop_open\"\n",
                _ => "done \"Shop dialog opened\"\n",
            }
        };
        Ok(Box::pin(stream::iter(vec![Ok(text.to_string())])))
    }
}

#[tokio::test]
async fn yaml_suite_runs_before_each_dsl_ai_retries_and_exports_html_and_junit() {
    let yaml = r#"
name: "Phase3B Black-Box QA Suite"
window: "DemoGame"
retries: 1
freeze_threshold_steps: 4
before_each:
  - checkpoint "before_case"
cases:
  - name: "DSL smoke flow"
    kind: dsl
    script: |
      click 500 620
      hold w+shift 20
      aim 60 -10 2
      checkpoint "lobby_ok"
      done "DSL smoke passed"
    expect:
      require_change: true
      no_crash: true
      no_freeze: true
      checkpoints:
        - before_case
        - lobby_ok
      min_actions: 3
  - name: "AI autonomous shop test with retry"
    kind: ai
    task: "Open the shop and verify items"
    max_steps: 4
    expect:
      checkpoints:
        - ai_shop_open
"#;

    let spec = TestSuiteSpec::from_yaml_str(yaml).expect("parse suite yaml");
    let platform = Arc::new(MockPlatform::new());
    let runner = SuiteRunner::new(platform.clone());
    let tmp = std::env::temp_dir().join(format!("zf-suite-ok-{}", uuid::Uuid::new_v4()));
    let provider = Arc::new(FlakyAiProvider {
        calls: AtomicU32::new(0),
    });

    let report = runner
        .run(
            &spec,
            Path::new("."),
            SuiteRunOptions {
                output_dir: Some(tmp.clone()),
                provider_override: Some(provider),
                ..Default::default()
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect("suite run");

    assert!(report.passed, "expected suite pass: {report:#?}");
    assert_eq!(report.total_cases, 2);
    assert_eq!(report.passed_cases, 2);
    assert_eq!(report.failed_cases, 0);
    assert_eq!(report.cases[0].attempts, 1);
    assert_eq!(report.cases[1].attempts, 2, "flaky AI case should pass on retry 2");

    let html_path = report.html_report.as_deref().expect("html report path");
    let html = std::fs::read_to_string(html_path).expect("read html");
    assert!(html.contains("Phase3B Black-Box QA Suite"));
    assert!(html.contains("data:image/jpeg;base64,"));
    assert!(html.contains("lobby_ok"));
    assert!(html.contains("ai_shop_open"));

    let junit_path = report.junit_xml.as_deref().expect("junit xml path");
    let junit = std::fs::read_to_string(junit_path).expect("read junit");
    assert!(junit.contains(r#"tests="2" failures="0""#));
    assert!(junit.contains("DSL smoke flow"));
    assert!(junit.contains("AI autonomous shop test with retry"));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn yaml_suite_auto_fails_on_game_freeze_and_process_crash() {
    let yaml_freeze = r#"
name: "Anomaly Detection Suite"
window: "DemoGame"
retries: 0
freeze_threshold_steps: 2
cases:
  - name: "Frozen frame case"
    kind: dsl
    script: |
      click 500 500
      click 520 500
      click 540 500
    expect:
      no_freeze: true
"#;

    let spec = TestSuiteSpec::from_yaml_str(yaml_freeze).unwrap();
    let platform = Arc::new(MockPlatform::new());
    platform.set_frozen(true);
    let runner = SuiteRunner::new(platform.clone());
    let tmp = std::env::temp_dir().join(format!("zf-suite-anom-{}", uuid::Uuid::new_v4()));

    let freeze_report = runner
        .run(
            &spec,
            Path::new("."),
            SuiteRunOptions {
                output_dir: Some(tmp.clone()),
                mode_override: Some(ExecutionMode::Foreground),
                ..Default::default()
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();

    assert!(!freeze_report.passed);
    assert_eq!(freeze_report.inconclusive_cases(), 0);
    assert!(
        freeze_report.cases[0]
            .report
            .anomalies
            .iter()
            .any(|a| a.contains("freeze"))
    );

    // In strict background mode it may as well be an app that takes only real input.
    let ignored = runner
        .run(
            &spec,
            Path::new("."),
            SuiteRunOptions {
                mode_override: Some(ExecutionMode::Background),
                ..Default::default()
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
    assert!(!ignored.passed);
    assert_eq!(ignored.inconclusive_cases(), 1, "{ignored:#?}");
    assert!(ignored.cases[0].report.summary.contains("--foreground"));

    // In default Auto mode, a RawInput game that ignores background degrades cleanly and passes,
    // restoring the user's foreground window afterwards.
    let raw_plat = Arc::new(MockPlatform::new());
    let user_win = MockPlatform::window(2002, 8888, "UserChat");
    let mut game_win = MockPlatform::window(1001, 4242, "DemoGame");
    game_win.is_focused = false;
    raw_plat.set_windows(vec![game_win, user_win]);
    raw_plat.set_front_pid(Some(8888));
    raw_plat.set_ignore_background(true);
    let raw_report = SuiteRunner::new(raw_plat.clone())
        .run(&spec, Path::new("."), SuiteRunOptions::default(), Arc::new(AtomicBool::new(false)))
        .await
        .unwrap();
    assert!(raw_report.passed, "{raw_report:#?}");
    assert_eq!(raw_plat.foreground_pid(), Some(8888));

    // Now test process crash auto-fail.
    let yaml_crash = r#"
name: "Crash Detection Suite"
window: "DemoGame"
retries: 0
cases:
  - name: "Crashed process case"
    kind: dsl
    script: |
      click 500 500
      done "Should never pass if process crashed"
    expect:
      no_crash: true
"#;
    let crash_spec = TestSuiteSpec::from_yaml_str(yaml_crash).unwrap();
    let crash_plat = Arc::new(MockPlatform::new());
    crash_plat.set_alive(false);
    let crash_runner = SuiteRunner::new(crash_plat);
    let crash_report = crash_runner
        .run(
            &crash_spec,
            Path::new("."),
            SuiteRunOptions {
                output_dir: Some(tmp.clone()),
                ..Default::default()
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();

    assert!(!crash_report.passed);
    assert!(
        crash_report.cases[0]
            .report
            .anomalies
            .iter()
            .any(|a| a.contains("exited unexpectedly"))
    );
    let junit = std::fs::read_to_string(crash_report.junit_xml.unwrap()).unwrap();
    assert!(junit.contains(r#"failures="1""#));
    assert!(junit.contains("<failure"));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn plain_text_markdown_blackbox_cases_drive_ai_and_report_token_usage() {
    let md = r#"
# 游戏黑盒纯文本测试用例
窗口: DemoGame
最大步数: 5

## 用例1：主界面点击开始并校验大厅
1. 点击画面中央的「开始游戏」按钮
2. 等待加载动画结束
预期：大厅界面成功渲染

## 用例2：疾跑与镜头旋转
1. 按住 W+Shift 疾跑
2. 向右旋转视角并跳跃
预期：画面流畅无卡死
"#;
    let spec = TestSuiteSpec::from_text_cases(md, "Fallback").expect("parse markdown cases");
    assert_eq!(spec.cases.len(), 2);

    struct PromptCheckingProvider;
    #[async_trait]
    impl VisionProvider for PromptCheckingProvider {
        fn id(&self) -> &str { "mock-text-qa" }
        fn model(&self) -> &str { "mock-vlm" }
        fn coord_space(&self) -> CoordSpace { CoordSpace::Norm1000 }
        fn auth_mode(&self) -> AuthMode { AuthMode::Local }
        async fn stream(&self, req: VisionRequest) -> zeroframe_providers::Result<TextStream> {
            // Confirm natural-language Chinese steps and expectations reached the model prompt.
            assert!(
                req.user.contains("开始游戏") || req.user.contains("W+Shift"),
                "unexpected prompt: {}",
                req.user
            );
            let out = if req.system.contains("experienced QA reviewer") {
                // The case's expectation is what gets checked; the tester's instructions are not repeated.
                assert!(
                    req.user.contains("1. [expected] 大厅界面成功渲染") || req.user.contains("1. [expected] 画面流畅无卡死"),
                    "{}",
                    req.user
                );
                assert!(!req.user.contains("Rules:"), "{}", req.user);
                "pass 1 #1 \"seen on the screenshot\"\n"
            } else if req.user.contains("Recent actions") {
                assert!(req.user.contains("Expected outcomes"));
                "done \"Black-box case verified\"\n"
            } else {
                assert!(req.user.contains("Expected outcomes"));
                "click 500 500\nhold w+shift 20\n"
            };
            Ok(Box::pin(stream::iter(vec![Ok(out.to_string())])))
        }
    }

    let platform = Arc::new(MockPlatform::new());
    let runner = SuiteRunner::new(platform);
    let tmp = std::env::temp_dir().join(format!("zf-md-suite-{}", uuid::Uuid::new_v4()));

    let report = runner
        .run(
            &spec,
            Path::new("."),
            SuiteRunOptions {
                output_dir: Some(tmp.clone()),
                provider_override: Some(Arc::new(PromptCheckingProvider)),
                ..Default::default()
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect("run markdown suite");

    assert!(report.passed, "expected pass: {report:#?}");
    assert_eq!(report.passed_cases, 2);
    // Per case: act, then `done` on the new screen, then the reviewer's check.
    assert_eq!(report.token_usage.llm_turns, 6);
    assert!(report.token_usage.input_image_tokens > 0);
    assert!(report.token_usage.input_text_tokens > 0);
    assert!(report.token_usage.output_tokens > 0);
    assert_eq!(
        report.token_usage.total_tokens,
        report.token_usage.input_text_tokens
            + report.token_usage.input_image_tokens
            + report.token_usage.output_tokens
    );

    let html = std::fs::read_to_string(report.html_report.as_deref().unwrap()).unwrap();
    assert!(html.contains("Total Tokens"));
    assert!(html.contains("游戏黑盒纯文本测试用例"));

    let _ = std::fs::remove_dir_all(&tmp);
}

/// Runs one DSL case in the default mode; with `stop_after_click`, the stop switch is pressed a
/// moment after the first click arrived.
async fn run_script(
    platform: &Arc<MockPlatform>,
    script: &str,
    stop_after_click: bool,
) -> zeroframe_core::SuiteReport {
    let mut spec = TestSuiteSpec::from_yaml_str("name: s\nwindow: DemoGame\ncases:\n  - name: c\n    script: x\n").unwrap();
    spec.cases[0].script = Some(script.into());
    let stop = Arc::new(AtomicBool::new(false));
    if stop_after_click {
        let (stop, platform) = (stop.clone(), platform.clone());
        tokio::spawn(async move {
            while platform.recorded_events().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            stop.store(true, Ordering::SeqCst);
        });
    }
    SuiteRunner::new(platform.clone())
        .run(&spec, Path::new("."), SuiteRunOptions::default(), stop)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_script_step_is_not_repeated_when_the_app_only_needs_a_moment() {
    let platform = Arc::new(MockPlatform::new());
    platform.set_effect_delay_ms(700);
    let report = run_script(&platform, "click 500 500\ndone \"bought\"", false).await;
    assert!(report.passed, "{report:#?}");
    let events = platform.recorded_events();
    assert_eq!(events.iter().filter(|e| e.contains("Click {") || e.starts_with("click ")).count(), 1, "{events:?}");
    assert!(!events.iter().any(|e| e.starts_with("focus ")), "{events:?}");
}

#[tokio::test]
async fn a_case_stopped_halfway_is_no_pass() {
    let platform = Arc::new(MockPlatform::new());
    let report = run_script(&platform, "click 500 500\nwait 8000\nclick 100 100", true).await;
    assert!(!report.passed && report.total_ms < 7000, "{report:#?}");
    let case = &report.cases[0].report;
    assert!(case.inconclusive && case.summary.contains("Stopped"), "{case:#?}");
    assert_eq!(platform.recorded_events().iter().filter(|e| e.contains("Click {")).count(), 1);
}
