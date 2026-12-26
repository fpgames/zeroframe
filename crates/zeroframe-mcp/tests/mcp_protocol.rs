use std::net::SocketAddr;
use std::sync::Arc;

use serde_json::{Value, json};
use zeroframe_mcp::{McpState, handle_rpc, serve_http, serve_lines};
use zeroframe_platform::DesktopPlatform;
use zeroframe_platform::mock::MockPlatform;
use zeroframe_providers::ZeroFrameConfig;

#[tokio::test]
async fn mcp_zero_key_observe_act_inspect_and_suite_flow() {
    let platform = Arc::new(MockPlatform::new());
    let state = McpState::new(platform.clone(), ZeroFrameConfig::default());

    let init = handle_rpc(
        &state,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
    )
    .await
    .unwrap();
    assert_eq!(init["result"]["serverInfo"]["name"], "zeroframe");
    // Every agent is told how to use the tools, whatever it knows of them.
    let told = init["result"]["instructions"].as_str().unwrap();
    assert!(told.contains("desktop_windows") && told.contains("desktop_act") && told.contains("ask first"), "{told}");
    // It speaks the client's version of the protocol if it can.
    for (asked, answered) in [("2024-11-05", "2024-11-05"), ("2025-03-26", "2025-03-26"), ("2099-01-01", "2025-06-18")] {
        let req = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": asked}});
        assert_eq!(handle_rpc(&state, req).await.unwrap()["result"]["protocolVersion"], answered);
    }

    let list = handle_rpc(
        &state,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    )
    .await
    .unwrap();
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 12);

    let obs = handle_rpc(
        &state,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "desktop_observe",
                "arguments": { "window_title": "DemoGame" }
            }
        }),
    )
    .await
    .unwrap();
    let content = obs["result"]["content"].as_array().unwrap();
    assert_eq!(content[0]["type"], "image");
    assert_eq!(content[0]["mimeType"], "image/jpeg");

    // Background mode is the default: without a window it must refuse, not grab the real mouse.
    let unbound = call(&state, "desktop_act", json!({ "actions": "click 500 500" })).await;
    let text = unbound["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("none is selected"), "{text}");
    assert!(platform.recorded_events().is_empty());

    let bind = call(&state, "desktop_set_mode", json!({ "window_title": "DemoGame" })).await;
    assert!(bind.get("isError").is_none(), "{bind}");
    let act = call(
        &state,
        "desktop_act",
        json!({ "actions": "click 500 500\nhold w 40\naim 50 0 2" }),
    )
    .await;
    assert!(act.get("isError").is_none());
    let batch: Value = serde_json::from_str(act["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(batch["screen_changed"], true);
    let events = platform.recorded_events();
    assert_eq!(events.len(), 3);
    assert!(events.iter().all(|e| e.starts_with("bg win=1001 ")), "{events:?}");

    // Inspect UI elements via MCP
    let insp = handle_rpc(
        &state,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "desktop_inspect", "arguments": {} }
        }),
    )
    .await
    .unwrap();
    assert!(insp["result"].get("isError").is_none());
    let elems: Vec<Value> =
        serde_json::from_str(insp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(elems.len(), 1);
    assert_eq!(elems[0]["label"], "Start Game");

    // Run YAML suite via MCP `desktop_suite`
    let tmp = std::env::temp_dir().join(format!("zf-mcp-suite-{}", uuid::Uuid::new_v4()));
    let suite_file = tmp.join("suite.yaml");
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::write(
        &suite_file,
        r#"
name: "MCP Suite Smoke"
window: "DemoGame"
cases:
  - name: "Click and checkpoint"
    script: |
      click 500 500
      checkpoint "mcp_cp"
      done "ok"
    expect:
      require_change: true
      checkpoints: ["mcp_cp"]
"#,
    )
    .unwrap();

    let suite_resp = handle_rpc(
        &state,
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "desktop_suite",
                "arguments": {
                    "suite_path": suite_file.to_string_lossy(),
                    "trace_dir": tmp.join("out").to_string_lossy()
                }
            }
        }),
    )
    .await
    .unwrap();
    assert!(suite_resp["result"].get("isError").is_none());
    let suite_json: Value =
        serde_json::from_str(suite_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(suite_json["passed"], true);
    assert!(std::path::Path::new(suite_json["html_report"].as_str().unwrap()).exists());
    assert!(std::path::Path::new(suite_json["junit_xml"].as_str().unwrap()).exists());

    // Run inline Markdown/plain-text black-box cases via MCP `desktop_suite(text_cases=...)`
    let md_resp = handle_rpc(
        &state,
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "desktop_suite",
                "arguments": {
                    "text_cases": "# Inline MD Suite\n窗口: DemoGame\n## 用例1：快捷菜单检查\n```dsl\nclick 500 500\ncheckpoint \"inline_md_ok\"\ndone \"ok\"\n```",
                    "trace_dir": tmp.join("md-out").to_string_lossy()
                }
            }
        }),
    )
    .await
    .unwrap();
    assert!(md_resp["result"].get("isError").is_none());
    let md_json: Value =
        serde_json::from_str(md_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(md_json["passed"], true);
    assert_eq!(md_json["name"], "Inline MD Suite");

    let _ = std::fs::remove_dir_all(&tmp);
}

async fn call(state: &McpState, tool: &str, args: Value) -> Value {
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": args }
    });
    handle_rpc(state, req).await.unwrap()["result"].clone()
}

#[tokio::test]
async fn same_named_windows_are_reported_and_the_bound_one_stays_bound() {
    let platform = Arc::new(MockPlatform::new());
    platform.set_windows(vec![
        MockPlatform::window(1, 10, "MyGame"),
        MockPlatform::window(2, 20, "MyGame"),
    ]);
    let state = McpState::new(platform.clone(), ZeroFrameConfig::default());

    // The title alone is not enough: the agent gets both candidates and nothing is clicked.
    let err = call(
        &state,
        "desktop_act",
        json!({ "window_title": "MyGame", "actions": "click 500 500" }),
    )
    .await;
    assert_eq!(err["isError"], true);
    let msg = err["content"][0]["text"].as_str().unwrap();
    assert!(msg.contains("window_id=1") && msg.contains("window_id=2"), "{msg}");
    assert!(platform.recorded_events().is_empty());

    call(&state, "desktop_set_mode", json!({ "window_id": 2 })).await;
    // A third window with the same title opens in front of the bound one.
    platform.set_windows(vec![
        MockPlatform::window(3, 30, "MyGame"),
        MockPlatform::window(1, 10, "MyGame"),
        MockPlatform::window(2, 20, "MyGame"),
    ]);
    call(&state, "desktop_act", json!({ "actions": "press esc" })).await;
    let events = platform.recorded_events();
    assert_eq!(events.len(), 1);
    assert!(events[0].starts_with("bg win=2 "), "{events:?}");

    // The bound game closes. Its namesakes must not inherit the session.
    platform.set_windows(vec![
        MockPlatform::window(3, 30, "MyGame"),
        MockPlatform::window(1, 10, "MyGame"),
    ]);
    let gone = call(&state, "desktop_act", json!({ "actions": "press esc" })).await;
    assert_eq!(gone["isError"], true);
    assert_eq!(platform.recorded_events().len(), 1);
}

#[tokio::test]
async fn binding_a_minimized_window_restores_it_without_focusing() {
    let platform = Arc::new(MockPlatform::new());
    let mut hidden = MockPlatform::window(7, 70, "HiddenGame");
    hidden.is_minimized = true;
    platform.set_minimized_windows(vec![hidden]);
    let state = McpState::new(platform.clone(), ZeroFrameConfig::default());

    let res = call(&state, "desktop_set_mode", json!({ "window_title": "HiddenGame" })).await;
    assert!(res.get("isError").is_none(), "{res}");
    assert_eq!(platform.recorded_events(), vec!["restore win=7"]);
}

#[tokio::test]
async fn foreground_mode_focuses_the_bound_window_on_every_batch() {
    let platform = Arc::new(MockPlatform::new());
    let mut win = MockPlatform::window(9, 90, "RawInputGame");
    win.is_focused = false;
    platform.set_windows(vec![win]);
    let state = McpState::new(platform.clone(), ZeroFrameConfig::default());
    call(
        &state,
        "desktop_set_mode",
        json!({ "mode": "foreground", "window_id": 9 }),
    )
    .await;

    // Observing first caches the coordinate mapping; the act must still bring the window forward.
    call(&state, "desktop_observe", json!({})).await;
    call(&state, "desktop_act", json!({ "actions": "press esc" })).await;
    let events = platform.recorded_events();
    assert_eq!(events[0], "focus win=9 pid=90");
    assert!(events[1].starts_with("press esc"), "{events:?}");
}

#[tokio::test]
async fn mcp_streamable_http_enforces_bearer_auth() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    drop(listener);

    let state = McpState::new(Arc::new(MockPlatform::new()), ZeroFrameConfig::default());
    let server = tokio::spawn(serve_http(state, addr, Some("secret-zf-token".into())));
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;

    let client = reqwest::Client::new();
    let url = format!("http://{addr}/mcp");
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});

    // Missing token -> 401
    let unauth = client.post(&url).json(&body).send().await.unwrap();
    assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Wrong token -> 401
    let bad = client
        .post(&url)
        .bearer_auth("wrong-token")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Valid Bearer token -> 200 with 12 tools
    let ok = client
        .post(&url)
        .bearer_auth("secret-zf-token")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), reqwest::StatusCode::OK);
    let payload: Value = ok.json().await.unwrap();
    assert_eq!(payload["result"]["tools"].as_array().unwrap().len(), 12);

    server.abort();
}

#[tokio::test]
async fn auto_mode_probes_background_then_remembers_degraded_window_and_restores_focus() {
    let platform = Arc::new(MockPlatform::new());
    let user_win = MockPlatform::window(2002, 8888, "UserChat");
    let mut raw_game = MockPlatform::window(9, 90, "RawInputGame");
    raw_game.is_focused = false;
    platform.set_windows(vec![raw_game, user_win]);
    platform.set_front_pid(Some(8888));
    platform.set_ignore_background(true);

    let state = McpState::new(platform.clone(), ZeroFrameConfig::default());
    call(&state, "desktop_set_mode", json!({ "window_id": 9 })).await;

    // First call: probes background first, sees no reaction, degrades to brief foreground burst,
    // and restores UserChat focus immediately.
    let first = call(&state, "desktop_act", json!({ "actions": "click 500 500" })).await;
    assert!(first.get("isError").is_none(), "{first}");
    let first_json: Value = serde_json::from_str(first["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(first_json["degraded_to_foreground"], true);
    assert_eq!(first_json["screen_changed"], true);
    assert_eq!(platform.foreground_pid(), Some(8888));
    let bg_count_after_first = platform
        .recorded_events()
        .iter()
        .filter(|e| e.starts_with("bg "))
        .count();
    assert_eq!(bg_count_after_first, 1);

    // Second call on the same window: skips dead background probe, still restores user focus.
    let second = call(&state, "desktop_act", json!({ "actions": "click 500 500" })).await;
    assert!(second.get("isError").is_none(), "{second}");
    let second_json: Value = serde_json::from_str(second["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(second_json["degraded_to_foreground"], true);
    assert_eq!(platform.foreground_pid(), Some(8888));
    let bg_count_after_second = platform
        .recorded_events()
        .iter()
        .filter(|e| e.starts_with("bg "))
        .count();
    assert_eq!(bg_count_after_second, 1);
}

#[tokio::test]
async fn mcp_run_task_exposes_duplex_and_review_mode_and_validates_config() {
    use zeroframe_providers::{DuplexConfig, DuplexMode};

    let platform = Arc::new(MockPlatform::new());
    let cfg = ZeroFrameConfig {
        model: "unconfigured-provider:none".into(),
        duplex: DuplexConfig {
            enabled: DuplexMode::Auto,
            provider: Some("custom-realtime".into()),
            ws_url: Some("ws://127.0.0.1:9/v1/realtime".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let state = McpState::new(platform, cfg);

    // Schema exposes duplex, review_mode and click_guard.
    let list = handle_rpc(
        &state,
        json!({"jsonrpc": "2.0", "id": 10, "method": "tools/list"}),
    )
    .await
    .unwrap();
    let run_tool = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "desktop_run_task")
        .expect("desktop_run_task tool");
    let props = run_tool["inputSchema"]["properties"].as_object().unwrap();
    assert!(props.contains_key("duplex"));
    assert!(props.contains_key("review_mode"));
    assert!(props.contains_key("click_guard"));

    // Invalid review_mode fails eagerly.
    let bad = handle_rpc(
        &state,
        json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "desktop_run_task",
                "arguments": {
                    "task": "Open shop",
                    "window_title": "DemoGame",
                    "review_mode": "invalid_mode"
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(bad["result"]["isError"], true, "{bad}");

    // With custom-realtime configured, desktop_run_task selects the duplex channel.
    let started = handle_rpc(
        &state,
        json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {
                "name": "desktop_run_task",
                "arguments": {
                    "task": "Open shop",
                    "window_title": "DemoGame",
                    "review_mode": "close_look",
                    "duplex": true
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_ne!(started["result"]["isError"], true, "{started}");
    let body: Value =
        serde_json::from_str(started["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body["status"], "running");
    assert_eq!(body["channel"], "duplex");
}

/// A client talking to the server line by line, as an assistant does over stdio.
struct Client {
    to: tokio::io::DuplexStream,
    from: tokio::io::Lines<tokio::io::BufReader<tokio::io::DuplexStream>>,
}

impl Client {
    fn connect(platform: &Arc<MockPlatform>) -> Self {
        use tokio::io::AsyncBufReadExt;
        let state = McpState::new(platform.clone(), ZeroFrameConfig::default());
        let (to, reads) = tokio::io::duplex(1 << 20);
        let (writes, from) = tokio::io::duplex(1 << 20);
        tokio::spawn(serve_lines(state, tokio::io::BufReader::new(reads), writes));
        Self { to, from: tokio::io::BufReader::new(from).lines() }
    }

    async fn say(&mut self, message: Value) {
        use tokio::io::AsyncWriteExt;
        self.to.write_all(format!("{message}\n").as_bytes()).await.unwrap();
    }

    async fn ask(&mut self, id: u32, tool: &str, args: Value) {
        self.say(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": tool, "arguments": args}}))
            .await;
    }

    async fn answer(&mut self) -> (u64, Value) {
        let line = self.from.next_line().await.unwrap().expect("an answer");
        let v: Value = serde_json::from_str(&line).unwrap();
        let text = v["result"]["content"][0]["text"].as_str().unwrap_or("{}");
        (v["id"].as_u64().unwrap(), serde_json::from_str(text).unwrap_or(Value::Null))
    }
}

fn background_clicks(platform: &MockPlatform) -> usize {
    platform.recorded_events().iter().filter(|e| e.contains("Click {")).count()
}

#[tokio::test]
async fn stop_reaches_what_is_running_and_what_waits_but_nothing_that_comes_later() {
    let platform = Arc::new(MockPlatform::new());
    let mut client = Client::connect(&platform);
    let act = |actions: &str| json!({ "window_title": "DemoGame", "actions": actions });
    let started = std::time::Instant::now();

    client.ask(1, "desktop_act", act("wait 20000\nclick 100 100")).await;
    client.ask(2, "desktop_act", act("click 200 200")).await;
    // Neither a ping nor a stop waits for its turn.
    client.say(json!({"jsonrpc": "2.0", "id": 3, "method": "ping"})).await;
    assert_eq!(client.answer().await.0, 3);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    client.ask(4, "desktop_stop", json!({})).await;
    client.ask(5, "desktop_act", act("click 500 500")).await;

    let (id, stopped) = client.answer().await;
    assert_eq!((id, &stopped["stopped"]), (4, &json!(true)));
    for id in [1, 2] {
        let (got, batch) = client.answer().await;
        assert_eq!((got, &batch["stopped"]), (id, &json!(true)), "{batch}");
    }
    let (id, batch) = client.answer().await;
    assert_eq!((id, &batch["stopped"]), (5, &json!(false)), "{batch}");
    let events = platform.recorded_events();
    assert_eq!(background_clicks(&platform), 1, "{events:?}");
    assert!(events.iter().any(|e| e.contains("x: 0.5, y: 0.5")), "{events:?}");
    assert!(started.elapsed() < std::time::Duration::from_secs(8), "took {:?}", started.elapsed());
}

#[tokio::test]
async fn a_cancelled_call_stops_alone() {
    let platform = Arc::new(MockPlatform::new());
    let mut client = Client::connect(&platform);
    client.ask(1, "desktop_act", json!({ "window_title": "DemoGame", "actions": "wait 20000\nclick 100 100" })).await;
    client.ask(2, "desktop_act", json!({ "window_title": "DemoGame", "actions": "click 500 500" })).await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    client.say(json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 1}})).await;
    assert_eq!(client.answer().await.1["stopped"], true);
    assert_eq!(client.answer().await.1["stopped"], false);
    assert_eq!(background_clicks(&platform), 1, "{:?}", platform.recorded_events());
}

#[tokio::test]
async fn requests_piped_in_at_once_are_all_answered_in_order_before_it_ends() {
    let state = McpState::new(Arc::new(MockPlatform::new()), ZeroFrameConfig::default());
    let call = |id: u32, tool: &str, args: Value| {
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": tool, "arguments": args}}).to_string()
    };
    let input = [
        call(1, "desktop_set_mode", json!({ "window_title": "DemoGame" })),
        call(2, "desktop_act", json!({ "actions": "wait 200" })),
        call(3, "desktop_status", json!({})),
    ]
    .join("\n");
    let (writes, mut reads) = tokio::io::duplex(1 << 20);
    serve_lines(state, tokio::io::BufReader::new(input.as_bytes()), writes).await.unwrap();
    let mut out = String::new();
    tokio::io::AsyncReadExt::read_to_string(&mut reads, &mut out).await.unwrap();
    let ids: Vec<u64> = out.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()["id"].as_u64().unwrap()).collect();
    assert_eq!(ids, [1, 2, 3]);
}

#[tokio::test]
async fn http_without_a_token_serves_this_computer_only() {
    let state = McpState::new(Arc::new(MockPlatform::new()), ZeroFrameConfig::default());
    for token in [None, Some("  ".to_string())] {
        let everyone: SocketAddr = "0.0.0.0:0".parse().unwrap();
        let refused = serve_http(state.clone(), everyone, token).await.unwrap_err().to_string();
        assert!(refused.contains("ZEROFRAME_MCP_TOKEN"), "{refused}");
    }

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let server = tokio::spawn(serve_http(state, addr, None));
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    let status = async |header: Option<(&str, &str)>| {
        let mut req = reqwest::Client::new()
            .post(format!("http://{addr}/mcp"))
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));
        if let Some((name, value)) = header {
            req = req.header(name, value);
        }
        req.send().await.unwrap().status().as_u16()
    };
    assert_eq!(status(None).await, 200);
    assert_eq!(status(Some(("origin", "http://localhost:3000"))).await, 200);
    // A web page, and a web page under a name of its own that points to this computer.
    assert_eq!(status(Some(("origin", "https://example.com"))).await, 403);
    assert_eq!(status(Some(("host", "rebound.example.com:8766"))).await, 403);
    server.abort();
}
