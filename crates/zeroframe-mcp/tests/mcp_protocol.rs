use std::net::SocketAddr;
use std::sync::Arc;

use serde_json::{Value, json};
use zeroframe_mcp::{McpState, handle_rpc, serve_http};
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

    let act = handle_rpc(
        &state,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "desktop_act",
                "arguments": {
                    "actions": "click 500 500\nhold w 40\naim 50 0 2"
                }
            }
        }),
    )
    .await
    .unwrap();
    assert!(act["result"].get("isError").is_none());
    assert_eq!(platform.recorded_events().len(), 3);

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
