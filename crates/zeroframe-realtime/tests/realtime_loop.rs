use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;
use zeroframe_core::CaptureTarget;
use zeroframe_platform::mock::MockPlatform;
use zeroframe_realtime::{
    RealtimeAgentRunner, RealtimeProviderKind, RealtimeRunOptions,
};

async fn spawn_mock_realtime_server(kind: RealtimeProviderKind) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();

        // Expect setup message first
        let setup_raw = ws.next().await.unwrap().unwrap().into_text().unwrap();
        let setup_json: Value = serde_json::from_str(&setup_raw).unwrap();
        match kind {
            RealtimeProviderKind::GeminiLive => {
                assert!(setup_json.get("setup").is_some());
                ws.send(Message::Text(json!({ "setupComplete": {} }).to_string().into()))
                    .await
                    .unwrap();
            }
            _ => {
                assert_eq!(setup_json["type"], "session.update");
                ws.send(Message::Text(
                    json!({ "type": "session.updated" }).to_string().into(),
                ))
                .await
                .unwrap();
            }
        }

        // Handle turns until client disconnects
        let mut turn = 0u32;
        while let Some(Ok(msg)) = ws.next().await {
            if !msg.is_text() {
                continue;
            }
            let v: Value = serde_json::from_str(&msg.into_text().unwrap()).unwrap();
            let is_trigger = match kind {
                RealtimeProviderKind::GeminiLive => v.get("clientContent").is_some(),
                _ => v.get("type").and_then(Value::as_str) == Some("response.create"),
            };
            if !is_trigger {
                continue;
            }
            turn += 1;
            let deltas: Vec<&str> = match turn {
                1 => vec!["click 500 ", "620\nhold w+shift 20\ncheckpoint \"rt_step1\"\n"],
                // `done` next to input is refused: its effect has not been seen yet.
                2 => vec!["aim 100 -10 2\ndone \"too early\"\nclick 1 1\n"],
                3 => vec!["done \"Realtime QA passed\"\n"],
                // The reviewer turn.
                _ => vec!["pass 1 #1 \"gameplay loop visible\"\n"],
            };
            for d in deltas {
                let payload = match kind {
                    RealtimeProviderKind::GeminiLive => json!({
                        "serverContent": {
                            "modelTurn": { "parts": [{ "text": d }] }
                        }
                    }),
                    RealtimeProviderKind::QwenOmniRealtime => json!({
                        "type": "response.audio_transcript.delta",
                        "delta": d
                    }),
                    _ => json!({
                        "type": "response.text.delta",
                        "delta": d
                    }),
                };
                ws.send(Message::Text(payload.to_string().into()))
                    .await
                    .unwrap();
            }
            let done_payload = match kind {
                RealtimeProviderKind::GeminiLive => json!({
                    "serverContent": { "turnComplete": true }
                }),
                _ => json!({ "type": "response.done" }),
            };
            ws.send(Message::Text(done_payload.to_string().into()))
                .await
                .unwrap();
        }
    });

    format!("ws://{addr}/v1/realtime")
}

#[tokio::test]
async fn realtime_ws_loop_executes_streaming_dsl_across_all_vendor_codecs() {
    for kind in [
        RealtimeProviderKind::OpenAiRealtime,
        RealtimeProviderKind::GeminiLive,
        RealtimeProviderKind::DoubaoRealtime,
        RealtimeProviderKind::QwenOmniRealtime,
    ] {
        let ws_url = spawn_mock_realtime_server(kind).await;
        let platform = Arc::new(MockPlatform::new());
        let runner = RealtimeAgentRunner::new(platform.clone());
        let tmp = std::env::temp_dir().join(format!("zf-rt-test-{}", uuid::Uuid::new_v4()));

        let report = runner
            .run_ws(
                RealtimeRunOptions {
                    provider: kind,
                    ws_url: Some(ws_url),
                    api_key: Some("test-key".into()),
                    task: format!("Verify realtime gameplay loop for {kind:?}"),
                    target: CaptureTarget::WindowTitle("DemoGame".into()),
                    max_turns: 4,
                    settle_timeout_ms: 150,
                    trace_dir: Some(tmp.clone()),
                    ..Default::default()
                },
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .expect("realtime ws run");

        assert!(report.passed, "failed for {kind:?}: {report:#?}");
        assert_eq!(report.total_steps, 3);
        assert_eq!(report.verification.len(), 1);
        assert!(report.verification[0].passed());
        assert!(report.checkpoints.contains(&"rt_step1".to_string()));
        assert_eq!(report.summary, "Realtime QA passed");

        let events = platform.recorded_events();
        assert!(events.iter().all(|e| e.starts_with("bg win=1001 ")), "{events:?}");
        assert!(events.iter().any(|e| e.contains("Click {") && e.contains("Left, count: 1")));
        assert!(events.iter().any(|e| e.contains(r#"["w", "shift"], hold_ms: 20"#)));
        assert!(events.iter().any(|e| e.contains("dx: 100.0, dy: -10.0")));
        // Nothing after the refused `done` ran.
        assert_eq!(events.iter().filter(|e| e.contains("Click {")).count(), 1, "{events:?}");

        // Verify HTML timeline and JUnit XML were automatically generated.
        let trace_dir = std::path::PathBuf::from(report.trace_dir.unwrap());
        assert!(trace_dir.join("report.html").exists());
        assert!(trace_dir.join("junit.xml").exists());

        let _ = std::fs::remove_dir_all(&tmp);
    }
}

#[tokio::test]
async fn realtime_ws_loop_detects_game_process_crash_between_turns() {
    let ws_url = spawn_mock_realtime_server(RealtimeProviderKind::OpenAiRealtime).await;
    let platform = Arc::new(MockPlatform::new());
    let killer = platform.clone();

    // Simulate the game crashing after turn 1 actions begin.
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        killer.set_alive(false);
    });

    let runner = RealtimeAgentRunner::new(platform);
    let report = runner
        .run_ws(
            RealtimeRunOptions {
                provider: RealtimeProviderKind::OpenAiRealtime,
                ws_url: Some(ws_url),
                api_key: Some("test-key".into()),
                task: "Crash detection realtime test".into(),
                target: CaptureTarget::WindowTitle("DemoGame".into()),
                max_turns: 4,
                settle_timeout_ms: 150,
                ..Default::default()
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect("realtime crash run");

    assert!(!report.passed);
    assert!(
        report
            .anomalies
            .iter()
            .any(|a| a.contains("exited unexpectedly"))
    );
}
