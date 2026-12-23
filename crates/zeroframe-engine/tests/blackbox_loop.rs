use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use zeroframe_core::{CaptureTarget, CoordSpace, ExecutionMode};
use zeroframe_engine::{AgentRunner, RunOptions};
use zeroframe_platform::mock::MockPlatform;
use zeroframe_providers::{AuthMode, TextStream, VisionProvider, VisionRequest};
use futures_util::stream;

struct ScriptedStreamingProvider {
    turns: Vec<Vec<&'static str>>,
    idx: AtomicUsize,
}

#[async_trait]
impl VisionProvider for ScriptedStreamingProvider {
    fn id(&self) -> &str {
        "scripted-mock"
    }
    fn model(&self) -> &str {
        "fast-vlm"
    }
    fn coord_space(&self) -> CoordSpace {
        CoordSpace::Norm1000
    }
    fn auth_mode(&self) -> AuthMode {
        AuthMode::Local
    }

    async fn stream(&self, _req: VisionRequest) -> zeroframe_providers::Result<TextStream> {
        let i = self.idx.fetch_add(1, Ordering::SeqCst);
        let chunks = self
            .turns
            .get(i)
            .cloned()
            .unwrap_or_else(|| vec!["done \"finished\"\n"]);
        let iter = chunks.into_iter().map(|s| Ok(s.to_string()));
        Ok(Box::pin(stream::iter(iter)))
    }
}

#[tokio::test]
async fn streaming_game_smoke_test_executes_and_writes_trace() {
    let platform = Arc::new(MockPlatform::new());
    let provider = Arc::new(ScriptedStreamingProvider {
        turns: vec![
            vec![
                "click 500 ",
                "620\nhold w+sh",
                "ift 50\naim 100 -20 4\ncheckpoint \"lobby_entered\"\n",
            ],
            vec!["assert \"Player moved forward\"\ndone \"Black-box smoke test passed\"\n"],
            // The reviewer, looking at a fresh screenshot.
            vec!["pass 1 #1 \"lobby visible, player further forward\"\n"],
        ],
        idx: AtomicUsize::new(0),
    });

    let tmp_dir = std::env::temp_dir().join(format!("zeroframe-int-{}", uuid::Uuid::new_v4()));
    let runner = AgentRunner::new(platform.clone(), provider);
    let report = runner
        .run(
            RunOptions {
                task: "Enter game lobby and sprint forward".into(),
                target: CaptureTarget::WindowTitle("DemoGame".into()),
                mode: ExecutionMode::Foreground,
                max_steps: 5,
                settle_timeout_ms: 120,
                trace_dir: Some(tmp_dir.clone()),
                ..Default::default()
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect("runner should succeed");

    assert!(report.passed, "{report:#?}");
    assert_eq!(report.total_steps, 2);
    assert_eq!(report.checkpoints, vec!["lobby_entered"]);
    assert!(report.anomalies.is_empty());
    assert_eq!(report.verification.len(), 1);
    assert!(report.verification[0].passed());
    assert_eq!(report.unverified_claims, vec!["Player moved forward"]);

    let events = platform.recorded_events();
    assert!(events.iter().any(|e| e.contains("click Leftx1 640 446")));
    assert!(events.iter().any(|e| e.contains("press w+shift hold=50ms")));
    assert!(events.iter().any(|e| e.contains("move_rel 100 -20 steps=4")));

    // Verify trace.jsonl and report.json were written.
    let run_dir = std::path::PathBuf::from(report.trace_dir.expect("trace_dir"));
    assert!(run_dir.join("trace.jsonl").is_file());
    assert!(run_dir.join("report.json").is_file());
    // The agent's own assert is kept, but never shown as a pass.
    let trace = std::fs::read_to_string(run_dir.join("trace.jsonl")).unwrap();
    assert!(trace.contains(r#""expectation":"Player moved forward","passed":false,"verified":false"#), "{trace}");
    let html = std::fs::read_to_string(run_dir.join("report.html")).unwrap();
    assert!(html.contains("UNVERIFIED CLAIM"));
    let junit = std::fs::read_to_string(run_dir.join("junit.xml")).unwrap();
    assert!(junit.contains("not verified") && junit.contains("Player moved forward"), "{junit}");
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn detects_game_process_crash_between_turns() {
    let platform = Arc::new(MockPlatform::new());
    let provider = Arc::new(ScriptedStreamingProvider {
        turns: vec![vec!["click 500 500\n"]],
        idx: AtomicUsize::new(0),
    });

    // Simulate crash on step 2 by marking PID dead right after step 1 starts.
    let p_crash = platform.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        p_crash.set_alive(false);
    });

    let runner = AgentRunner::new(platform, provider);
    let report = runner
        .run(
            RunOptions {
                task: "Click play and check stability".into(),
                target: CaptureTarget::WindowTitle("DemoGame".into()),
                max_steps: 5,
                settle_timeout_ms: 150,
                ..Default::default()
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();

    assert!(!report.passed);
    assert!(report.anomalies.iter().any(|a| a.contains("exited unexpectedly")));
}
