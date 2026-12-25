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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_duplex_pump_streams_dirty_frames_concurrently_without_spamming_static_screen() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let platform = Arc::new(MockPlatform::new());
    let scene_driver = platform.clone();

    let dirty_frames_during_t1 = Arc::new(AtomicUsize::new(0));
    let static_frames_during_t2 = Arc::new(AtomicUsize::new(0));
    let dirty_c = dirty_frames_during_t1.clone();
    let static_c = static_frames_during_t2.clone();

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();

        // Setup handshake
        let _ = ws.next().await.unwrap().unwrap();
        ws.send(Message::Text(json!({ "setupComplete": {} }).to_string().into()))
            .await
            .unwrap();

        let mut turn = 0u32;
        while let Some(Ok(msg)) = ws.next().await {
            if !msg.is_text() {
                continue;
            }
            let v: Value = serde_json::from_str(&msg.into_text().unwrap()).unwrap();
            if v.get("clientContent").is_none() {
                continue;
            }
            turn += 1;

            if turn == 1 {
                // While the server "thinks", mutate the game scene twice (driving the second
                // mutation right after the first pushed frame arrives so slow CI VMs never race)
                // and drain incoming background realtimeInput frames arriving concurrently!
                scene_driver.bump_scene(200);
                let deadline = tokio::time::Instant::now() + Duration::from_millis(3000);
                while let Ok(Some(Ok(bg))) =
                    tokio::time::timeout_at(deadline, ws.next()).await
                {
                    if let Ok(txt) = bg.into_text()
                        && let Ok(bv) = serde_json::from_str::<Value>(&txt)
                        && bv.get("realtimeInput").is_some()
                    {
                        let count = dirty_c.fetch_add(1, Ordering::Relaxed) + 1;
                        if count == 1 {
                            scene_driver.bump_scene(40);
                        } else if count >= 2 {
                            break;
                        }
                    }
                }
                ws.send(Message::Text(
                    json!({
                        "serverContent": {
                            "modelTurn": { "parts": [{ "text": "click 500 500\n" }] }
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
                ws.send(Message::Text(
                    json!({ "serverContent": { "turnComplete": true } })
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            } else if turn == 2 {
                // Static screen window: hold 350 ms with ZERO scene changes and verify the pump
                // does not spam duplicate frames.
                let deadline = tokio::time::Instant::now() + Duration::from_millis(350);
                while let Ok(Some(Ok(bg))) =
                    tokio::time::timeout_at(deadline, ws.next()).await
                {
                    if let Ok(txt) = bg.into_text()
                        && let Ok(bv) = serde_json::from_str::<Value>(&txt)
                        && bv.get("realtimeInput").is_some()
                    {
                        static_c.fetch_add(1, Ordering::Relaxed);
                    }
                }
                ws.send(Message::Text(
                    json!({
                        "serverContent": {
                            "modelTurn": { "parts": [{ "text": "done \"Stream verified\"\n" }] }
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
                ws.send(Message::Text(
                    json!({ "serverContent": { "turnComplete": true } })
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            } else {
                // Reviewer turn
                ws.send(Message::Text(
                    json!({
                        "serverContent": {
                            "modelTurn": { "parts": [{ "text": "pass 1 #1 \"verified\"\n" }] }
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
                ws.send(Message::Text(
                    json!({ "serverContent": { "turnComplete": true } })
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            }
        }
    });

    let runner = RealtimeAgentRunner::new(platform);
    let report = runner
        .run_ws(
            RealtimeRunOptions {
                provider: RealtimeProviderKind::GeminiLive,
                ws_url: Some(format!("ws://{addr}/v1/realtime")),
                api_key: Some("test-key".into()),
                task: "Verify full-duplex dirty frame streaming".into(),
                target: CaptureTarget::WindowTitle("DemoGame".into()),
                max_image_width: 320,
                max_turns: 4,
                settle_timeout_ms: 120,
                full_duplex: true,
                stream_fps: 10.0,
                barge_in_on_scene_change: false,
                ..Default::default()
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect("full-duplex streaming run");

    assert!(report.passed, "report: {report:#?}");
    assert!(
        dirty_frames_during_t1.load(Ordering::Relaxed) >= 2,
        "expected >= 2 dirty frames pushed concurrently during turn 1, got {}",
        dirty_frames_during_t1.load(Ordering::Relaxed)
    );
    assert_eq!(
        static_frames_during_t2.load(Ordering::Relaxed),
        0,
        "static screen should not push duplicate frames"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_duplex_barge_in_cancels_stale_actions_on_major_scene_change() {
    use std::sync::atomic::{AtomicBool as StdBool, Ordering};
    use std::time::Duration;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let platform = Arc::new(MockPlatform::new());
    let scene_driver = platform.clone();
    let saw_cancel = Arc::new(StdBool::new(false));
    let saw_cancel_srv = saw_cancel.clone();

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();

        let _ = ws.next().await.unwrap().unwrap();
        ws.send(Message::Text(
            json!({ "type": "session.updated" }).to_string().into(),
        ))
        .await
        .unwrap();

        let mut turn = 0u32;
        while let Some(Ok(msg)) = ws.next().await {
            if !msg.is_text() {
                continue;
            }
            let v: Value = serde_json::from_str(&msg.into_text().unwrap()).unwrap();
            if v.get("type").and_then(Value::as_str) == Some("response.cancel") {
                saw_cancel_srv.store(true, Ordering::Relaxed);
                let _ = ws
                    .send(Message::Text(
                        json!({ "type": "response.cancelled" }).to_string().into(),
                    ))
                    .await;
                continue;
            }
            if v.get("type").and_then(Value::as_str) != Some("response.create") {
                continue;
            }
            turn += 1;

            if turn == 1 {
                // First action executes immediately; then the scene jumps dramatically before the
                // model emits a stale second click.
                ws.send(Message::Text(
                    json!({ "type": "response.text.delta", "delta": "click 500 500\n" })
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();

                let sd = scene_driver.clone();
                tokio::spawn(async move {
                    // Wait until the first click actually executes (even on slow CI VMs where
                    // initial animation learning takes longer), then jump the scene dramatically.
                    let wait_end = tokio::time::Instant::now() + Duration::from_millis(2500);
                    while tokio::time::Instant::now() < wait_end {
                        if sd.recorded_events().iter().any(|e| e.contains("Click {")) {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(15)).await;
                    }
                    sd.bump_scene(235);
                });

                // Wait for barge-in cancel (up to 3500 ms; exits immediately once received).
                let mut cancelled = false;
                let deadline = tokio::time::Instant::now() + Duration::from_millis(3500);
                while let Ok(Some(Ok(in_msg))) =
                    tokio::time::timeout_at(deadline, ws.next()).await
                {
                    if let Ok(txt) = in_msg.into_text()
                        && let Ok(iv) = serde_json::from_str::<Value>(&txt)
                        && iv.get("type").and_then(Value::as_str) == Some("response.cancel")
                    {
                        saw_cancel_srv.store(true, Ordering::Relaxed);
                        cancelled = true;
                        let _ = ws
                            .send(Message::Text(
                                json!({ "type": "response.cancelled" }).to_string().into(),
                            ))
                            .await;
                        break;
                    }
                }
                if !cancelled {
                    let _ = ws
                        .send(Message::Text(
                            json!({ "type": "response.text.delta", "delta": "click 100 100\n" })
                                .to_string()
                                .into(),
                        ))
                        .await;
                    let _ = ws
                        .send(Message::Text(
                            json!({ "type": "response.done" }).to_string().into(),
                        ))
                        .await;
                }
            } else if turn == 2 {
                ws.send(Message::Text(
                    json!({ "type": "response.text.delta", "delta": "done \"Recovered after barge-in\"\n" })
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
                ws.send(Message::Text(
                    json!({ "type": "response.done" }).to_string().into(),
                ))
                .await
                .unwrap();
            } else {
                ws.send(Message::Text(
                    json!({ "type": "response.text.delta", "delta": "pass 1 #1 \"scene transition confirmed\"\n" })
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
                ws.send(Message::Text(
                    json!({ "type": "response.done" }).to_string().into(),
                ))
                .await
                .unwrap();
            }
        }
    });

    let runner = RealtimeAgentRunner::new(platform.clone());
    let report = runner
        .run_ws(
            RealtimeRunOptions {
                provider: RealtimeProviderKind::OpenAiRealtime,
                ws_url: Some(format!("ws://{addr}/v1/realtime")),
                api_key: Some("test-key".into()),
                task: "Verify barge-in cancels stale actions".into(),
                target: CaptureTarget::WindowTitle("DemoGame".into()),
                max_image_width: 320,
                max_turns: 4,
                settle_timeout_ms: 120,
                full_duplex: true,
                stream_fps: 10.0,
                barge_in_on_scene_change: true,
                barge_in_threshold: 0.30,
                ..Default::default()
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect("barge-in run");

    assert!(report.passed, "report: {report:#?}");
    assert!(
        saw_cancel.load(Ordering::Relaxed),
        "expected response.cancel to be sent on major mid-reply scene change"
    );
    let clicks: Vec<_> = platform
        .recorded_events()
        .into_iter()
        .filter(|e| e.contains("Click {"))
        .collect();
    assert_eq!(clicks.len(), 1, "stale second click must be dropped: {clicks:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn realtime_auto_mode_degrades_on_ignored_background_and_restores_focus() {
    use zeroframe_platform::DesktopPlatform;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let platform = Arc::new(MockPlatform::new());
    let user_win = MockPlatform::window(2002, 8888, "UserChat");
    let mut game_win = MockPlatform::window(1001, 4242, "DemoGame");
    game_win.is_focused = false;
    platform.set_windows(vec![game_win, user_win]);
    platform.set_front_pid(Some(8888));
    platform.set_ignore_background(true);

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();

        let _ = ws.next().await.unwrap().unwrap();
        ws.send(Message::Text(
            json!({ "type": "session.updated" }).to_string().into(),
        ))
        .await
        .unwrap();

        let mut turn = 0u32;
        while let Some(Ok(msg)) = ws.next().await {
            if !msg.is_text() {
                continue;
            }
            let v: Value = serde_json::from_str(&msg.into_text().unwrap()).unwrap();
            if v.get("type").and_then(Value::as_str) != Some("response.create") {
                continue;
            }
            turn += 1;
            let reply = match turn {
                1..=3 => "click 500 500\n",
                4 => "done \"entered battle after fallback\"\n",
                _ => "pass 1 #2 \"screen changed after foreground fallback\"\n",
            };
            ws.send(Message::Text(
                json!({ "type": "response.text.delta", "delta": reply })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({ "type": "response.done" }).to_string().into(),
            ))
            .await
            .unwrap();
        }
    });

    let runner = RealtimeAgentRunner::new(platform.clone());
    let report = runner
        .run_ws(
            RealtimeRunOptions {
                provider: RealtimeProviderKind::OpenAiRealtime,
                ws_url: Some(format!("ws://{addr}/v1/realtime")),
                api_key: Some("test-key".into()),
                task: "Click start button".into(),
                target: CaptureTarget::WindowTitle("DemoGame".into()),
                max_image_width: 320,
                max_turns: 6,
                settle_timeout_ms: 100,
                full_duplex: true,
                stream_fps: 5.0,
                barge_in_on_scene_change: false,
                ..Default::default()
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect("realtime auto fallback run");

    assert!(report.passed, "report: {report:#?}");
    assert_eq!(
        platform.foreground_pid(),
        Some(8888),
        "user focus must be restored between turns and at run end"
    );
    let evs = platform.recorded_events();
    assert_eq!(
        evs.iter().filter(|e| e.starts_with("bg ")).count(),
        2,
        "must try background for 2 turns first: {evs:?}"
    );
    assert!(
        evs.iter().any(|e| e.starts_with("click ")),
        "must degrade to foreground click on turn 3: {evs:?}"
    );
}

struct MockReviewer {
    replies: std::sync::Mutex<std::collections::VecDeque<String>>,
    prepared: std::sync::atomic::AtomicBool,
    calls: std::sync::atomic::AtomicU32,
    saw_thorough: std::sync::atomic::AtomicBool,
    saw_describe_prompt: std::sync::atomic::AtomicBool,
}

impl MockReviewer {
    fn new(replies: Vec<&str>) -> Arc<Self> {
        Arc::new(Self {
            replies: std::sync::Mutex::new(replies.into_iter().map(str::to_string).collect()),
            prepared: std::sync::atomic::AtomicBool::new(false),
            calls: std::sync::atomic::AtomicU32::new(0),
            saw_thorough: std::sync::atomic::AtomicBool::new(false),
            saw_describe_prompt: std::sync::atomic::AtomicBool::new(false),
        })
    }
}

#[async_trait::async_trait]
impl zeroframe_providers::VisionProvider for MockReviewer {
    fn id(&self) -> &str {
        "mock-reviewer"
    }
    fn model(&self) -> &str {
        "judge-v1"
    }
    fn coord_space(&self) -> zeroframe_core::CoordSpace {
        zeroframe_core::CoordSpace::Norm1000
    }
    fn auth_mode(&self) -> zeroframe_providers::AuthMode {
        zeroframe_providers::AuthMode::Local
    }
    async fn prepare(&self) {
        self.prepared.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    async fn stream(
        &self,
        req: zeroframe_providers::VisionRequest,
    ) -> zeroframe_providers::Result<zeroframe_providers::TextStream> {
        use std::sync::atomic::Ordering;
        self.calls.fetch_add(1, Ordering::Relaxed);
        if req.thorough {
            self.saw_thorough.store(true, Ordering::Relaxed);
        }
        if req.user.contains("describe") || req.system.contains("describe") {
            self.saw_describe_prompt.store(true, Ordering::Relaxed);
        }
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| "unsure 1 \"no scripted reply\"\n".into());
        Ok(Box::pin(futures_util::stream::iter(vec![Ok(reply)])))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn independent_reviewer_grades_realtime_run_without_self_judging() {
    use std::sync::atomic::{AtomicU32, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let ws_turns = Arc::new(AtomicU32::new(0));
    let ws_turns_srv = ws_turns.clone();

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();

        let _ = ws.next().await.unwrap().unwrap();
        ws.send(Message::Text(
            json!({ "type": "session.updated" }).to_string().into(),
        ))
        .await
        .unwrap();

        while let Some(Ok(msg)) = ws.next().await {
            if !msg.is_text() {
                continue;
            }
            let v: Value = serde_json::from_str(&msg.into_text().unwrap()).unwrap();
            if v.get("type").and_then(Value::as_str) != Some("response.create") {
                continue;
            }
            let turn = ws_turns_srv.fetch_add(1, Ordering::Relaxed) + 1;
            let reply = match turn {
                1 => "click 500 500\n",
                2 => "done \"opened shop\"\n",
                _ => "fail \"shop did not open\"\n",
            };
            ws.send(Message::Text(
                json!({ "type": "response.text.delta", "delta": reply })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({ "type": "response.done" }).to_string().into(),
            ))
            .await
            .unwrap();
        }
    });

    let trace_dir = std::env::temp_dir().join(format!(
        "zf-rt-rev-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let reviewer = MockReviewer::new(vec![
        "#1: lobby\n#2: still lobby\nfail 1 #2 \"still showing lobby, shop never opened\"\n",
        "#1: lobby\n#2: still lobby\nfail 1 #2 \"confirmed still lobby\"\n",
    ]);
    let runner = RealtimeAgentRunner::new(Arc::new(MockPlatform::new()))
        .with_reviewer(reviewer.clone());

    let report = runner
        .run_ws(
            RealtimeRunOptions {
                provider: RealtimeProviderKind::OpenAiRealtime,
                ws_url: Some(format!("ws://{addr}/v1/realtime")),
                api_key: Some("test-key".into()),
                task: "Open the shop".into(),
                expectations: vec!["The shop screen is shown".into()],
                review_mode: zeroframe_engine::ReviewMode::Describe,
                target: CaptureTarget::WindowTitle("DemoGame".into()),
                max_image_width: 320,
                max_turns: 4,
                settle_timeout_ms: 80,
                full_duplex: true,
                stream_fps: 4.0,
                barge_in_on_scene_change: false,
                trace_dir: Some(trace_dir.clone()),
                ..Default::default()
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect("realtime with independent reviewer");

    assert!(!report.passed, "independent reviewer rejected false done: {report:#?}");
    assert!(!report.inconclusive, "confirmed app failure must not be inconclusive");
    assert!(reviewer.prepared.load(Ordering::Relaxed), "reviewer must warm up");
    assert!(reviewer.saw_thorough.load(Ordering::Relaxed), "reviewer must receive thorough=true");
    // Turn 2 (`done`) was rejected and handed back; turn 3 (`fail`) was confirmed on the second review.
    assert_eq!(reviewer.calls.load(Ordering::Relaxed), 2, "independent reviewer must grade both claims");
    assert_eq!(ws_turns.load(Ordering::Relaxed), 3, "realtime socket must only run agent turns, never in-session reviews");
    if let Some(dir) = report.trace_dir.as_deref() {
        let verify2 = std::path::Path::new(dir).join("step002_verify.txt");
        let verify3 = std::path::Path::new(dir).join("step003_verify.txt");
        assert!(verify2.exists(), "expected {} to be written", verify2.display());
        assert!(verify3.exists(), "expected {} to be written", verify3.display());
    }
    let _ = std::fs::remove_dir_all(&trace_dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn click_guard_holds_stale_click_in_realtime_runner() {
    use std::time::Duration;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let platform = Arc::new(MockPlatform::new());
    let scene_bumper = platform.clone();

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();

        let _ = ws.next().await.unwrap().unwrap();
        ws.send(Message::Text(
            json!({ "type": "session.updated" }).to_string().into(),
        ))
        .await
        .unwrap();

        let mut turn = 0u32;
        while let Some(Ok(msg)) = ws.next().await {
            if !msg.is_text() {
                continue;
            }
            let v: Value = serde_json::from_str(&msg.into_text().unwrap()).unwrap();
            if v.get("type").and_then(Value::as_str) != Some("response.create") {
                continue;
            }
            turn += 1;
            if turn == 1 {
                // Scene mutates drastically AFTER the turn screenshot was taken and BEFORE the
                // click arrives: ClickGuard must hold back the stale click!
                scene_bumper.bump_scene(235);
                tokio::time::sleep(Duration::from_millis(30)).await;
                ws.send(Message::Text(
                    json!({ "type": "response.text.delta", "delta": "click 500 500\n" })
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
                ws.send(Message::Text(
                    json!({ "type": "response.done" }).to_string().into(),
                ))
                .await
                .unwrap();
            } else if turn == 2 {
                // Now the model sees the new frame and clicks safely.
                ws.send(Message::Text(
                    json!({ "type": "response.text.delta", "delta": "click 500 500\n" })
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
                ws.send(Message::Text(
                    json!({ "type": "response.done" }).to_string().into(),
                ))
                .await
                .unwrap();
            } else if turn == 3 {
                ws.send(Message::Text(
                    json!({ "type": "response.text.delta", "delta": "done \"clicked after re-observe\"\n" })
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
                ws.send(Message::Text(
                    json!({ "type": "response.done" }).to_string().into(),
                ))
                .await
                .unwrap();
            }
        }
    });

    let reviewer = MockReviewer::new(vec![
        "#1: old\n#2: new\n#3: clicked\npass 1 #3 \"button clicked on new screen\"\n",
    ]);
    let runner = RealtimeAgentRunner::new(platform.clone()).with_reviewer(reviewer);
    let report = runner
        .run_ws(
            RealtimeRunOptions {
                provider: RealtimeProviderKind::OpenAiRealtime,
                ws_url: Some(format!("ws://{addr}/v1/realtime")),
                api_key: Some("test-key".into()),
                task: "Click the updated button".into(),
                target: CaptureTarget::WindowTitle("DemoGame".into()),
                max_image_width: 320,
                max_turns: 4,
                settle_timeout_ms: 80,
                click_guard: true,
                full_duplex: false,
                barge_in_on_scene_change: false,
                ..Default::default()
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect("click_guard realtime run");

    assert!(report.passed, "report: {report:#?}");
    let click_count = platform
        .recorded_events()
        .iter()
        .filter(|e| e.contains("Click {") || e.starts_with("bg click") || e.starts_with("click "))
        .count();
    assert_eq!(
        click_count, 1,
        "stale turn-1 click must be held by ClickGuard so only turn-2 click runs: {:?}",
        platform.recorded_events()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplex_ai_executor_runs_suite_case_over_ws_and_falls_back_on_connect_error() {
    use zeroframe_engine::{AiCaseExecutor, RunOptions, SuiteRunOptions, SuiteRunner, TestSuiteSpec};
    use zeroframe_providers::{DuplexConfig, DuplexMode, ZeroFrameConfig};
    use zeroframe_realtime::DuplexAiExecutor;

    // 1. Live loopback WS server handles an AI suite case end-to-end via DuplexAiExecutor.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let _ = ws.next().await.unwrap().unwrap();
        ws.send(Message::Text(
            json!({ "type": "session.updated" }).to_string().into(),
        ))
        .await
        .unwrap();

        let mut turn = 0u32;
        while let Some(Ok(msg)) = ws.next().await {
            if !msg.is_text() {
                continue;
            }
            let v: Value = serde_json::from_str(&msg.into_text().unwrap()).unwrap();
            if v.get("type").and_then(Value::as_str) != Some("response.create") {
                continue;
            }
            turn += 1;
            let reply = match turn {
                1 => "click 500 500\n",
                2 => "done \"suite case done\"\n",
                _ => "pass 1 #2 \"verified in suite\"\n",
            };
            ws.send(Message::Text(
                json!({ "type": "response.text.delta", "delta": reply })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({ "type": "response.done" }).to_string().into(),
            ))
            .await
            .unwrap();
        }
    });

    let yaml = r#"
name: "duplex-suite"
window: "DemoGame"
cases:
  - name: "start match"
    kind: ai
    task: "Start a match"
    max_steps: 4
"#;
    let spec = TestSuiteSpec::from_yaml_str(yaml).unwrap();
    let cfg = ZeroFrameConfig {
        // Unconfigured standard model -> reviewer falls back to in-session review cleanly.
        model: "unconfigured-provider:none".into(),
        duplex: DuplexConfig {
            enabled: DuplexMode::Auto,
            provider: Some("custom-realtime".into()),
            ws_url: Some(format!("ws://{addr}/v1/realtime")),
            stream_fps: 4.0,
            barge_in: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let report = SuiteRunner::new(Arc::new(MockPlatform::new()))
        .run(
            &spec,
            std::path::Path::new("."),
            SuiteRunOptions {
                config: cfg,
                ai_executor: Some(Arc::new(DuplexAiExecutor::new(None))),
                ..Default::default()
            },
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect("suite via duplex");
    assert!(report.passed, "duplex suite report: {report:#?}");

    // 2. Unreachable port in `auto` mode returns Ok(None) so SuiteRunner falls back cleanly.
    let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = dead_listener.local_addr().unwrap();
    drop(dead_listener);
    let dead_cfg = ZeroFrameConfig {
        duplex: DuplexConfig {
            enabled: DuplexMode::Auto,
            provider: Some("custom-realtime".into()),
            ws_url: Some(format!("ws://{dead_addr}/v1/realtime")),
            ..Default::default()
        },
        ..Default::default()
    };
    let fallback = DuplexAiExecutor::new(None)
        .run_ai_case(
            Arc::new(MockPlatform::new()),
            RunOptions {
                task: "test".into(),
                target: CaptureTarget::WindowTitle("DemoGame".into()),
                ..Default::default()
            },
            None,
            None,
            &dead_cfg,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect("auto mode must return Ok(None) on connect failure");
    assert!(fallback.is_none(), "expected graceful fallback to AgentRunner");
}
