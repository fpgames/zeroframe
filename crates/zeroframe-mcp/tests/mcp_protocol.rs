use std::sync::Arc;

use zeroframe_mcp::{McpState, handle_rpc};
use zeroframe_platform::mock::MockPlatform;
use zeroframe_providers::ZeroFrameConfig;
use serde_json::json;

#[tokio::test]
async fn mcp_zero_key_observe_and_act_flow() {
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
    assert_eq!(tools.len(), 11);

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
}
