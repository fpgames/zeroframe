//! MCP Server exposing ZeroFrame as a pluggable high-speed desktop & game black-box testing tool.
//! Supports both `stdio` (zero-config for Claude Code / Codex / Cursor / Windsurf / OpenClaw) and
//! `Streamable HTTP` (Bearer token; optional only on loopback).
//!
//! Zero-API-key by default: atomic/batch tools (`desktop_observe`, `desktop_act`, `desktop_windows`,
//! `desktop_wait_change`, `desktop_checkpoint`) require NO model API key — the host agent uses its
//! own brain & subscription!

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use base64::Engine;
use zeroframe_core::{
    CaptureTarget, CoordSpace, ExecutionMode, WaitBudget, TestReport, TestTraceRecorder,
};
use zeroframe_dsl::parse_script;
use zeroframe_engine::{
    ExecutionContext, ReviewMode, RunOptions, ScreenWatch, SuiteRunOptions, SuiteRunner,
    TestSuiteSpec, capture_user_focus, ensure_target_focused, execute_batch,
    executor::{wait_for_screen_change, wait_for_screen_stable},
    restore_user_focus,
};
use zeroframe_platform::{DesktopPlatform, pin_target, resolve_target_window};
use zeroframe_providers::{ZeroFrameConfig, detect_available_providers};
use zeroframe_realtime::{DuplexAiExecutor, run_with_config};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinSet;
use uuid::Uuid;

/// Versions of the protocol spoken here, the newest first.
const PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

/// What every agent is told when it connects.
const INSTRUCTIONS: &str = "ZeroFrame sees and operates one desktop or game window at a time, and tests it like a user would. \
By default (`auto`) it always starts in the background: the window may be covered, and the user keeps the mouse, the keyboard and the window in front. Only if the bound window demonstrably ignores background input does it automatically degrade to a brief foreground burst (restoring the user's focus and cursor right after each burst, and yielding immediately if the user moves the mouse).\n\
Choose the fast path for the task:\n\
- For 1-2 static clicks or a quick look (zero extra model cost): call desktop_windows -> desktop_set_mode {window_id} -> desktop_observe -> desktop_act {actions, observe_after: true}. \
Batch certain lines together (click 500 620, type \"text\", press enter, scroll down at 500 500, hold w+shift 1500, wait_change 5000, wait_stable 3000) so the engine waits on frame diffs instead of extra round-trips. Positions are thousandths of the window's width and height.\n\
- For multi-step flows, real-time games, or written test cases: delegate once to desktop_run_task or desktop_suite instead of stepping frame-by-frame in the main chat. ZeroFrame runs the closed loop locally (automatically using configured `[duplex]` full-duplex video streaming with ClickGuard when available, falling back to `model` otherwise) and verifies keyframes with an independent reviewer (`describe` / `close_look`).\n\
Judge by the new screenshot, not by \"sent\". Send together only what is certain on the screen you see; look again after anything that opens a menu, a page or a loading screen. \
Use `background` mode if you never want foreground fallback; switching directly to `foreground` mode borrows the user's mouse and keyboard from step 1, so ask first. Do not minimize the window.\n\
Every test case ends as passed, failed (the app is at fault) or not confirmed (a person has to look). Report the three separately.";

#[derive(Clone)]
pub struct McpState {
    pub platform: Arc<dyn DesktopPlatform>,
    pub config: ZeroFrameConfig,
    pub inner: Arc<Mutex<SessionState>>,
    /// The stop switch of every request that is waiting or being worked on, and of every task
    /// still running. Each has its own, so a stop can neither be missed by one that is about to
    /// start nor be taken back by the next one.
    switches: Arc<std::sync::Mutex<Vec<Weak<AtomicBool>>>>,
}

pub struct SessionState {
    pub mode: ExecutionMode,
    pub target: CaptureTarget,
    /// Windows already looked up by title / id, so repeated calls keep hitting the same window.
    pub pins: HashMap<String, CaptureTarget>,
    pub last_target: Option<CaptureTarget>,
    pub last_mapping: Option<zeroframe_core::CaptureMapping>,
    pub trace_dir: Option<PathBuf>,
    pub tasks: HashMap<String, TaskRecord>,
    /// Screen before the latest input and its own animation, for the target it was seen on, so a
    /// `desktop_wait_change` after `desktop_act` compares against the screen from before the input.
    watch: Option<(CaptureTarget, ScreenWatch)>,
    /// Targets that already demonstrably ignored background input in `Auto` mode during this
    /// session, so follow-up calls go straight to brief focus-restoring foreground bursts.
    fallback_targets: Vec<CaptureTarget>,
}

impl SessionState {
    fn watch_for(&mut self, target: &CaptureTarget) -> ScreenWatch {
        match &self.watch {
            Some((t, w)) if t == target => w.clone(),
            _ => {
                let w = ScreenWatch::default();
                self.watch = Some((target.clone(), w.clone()));
                w
            }
        }
    }
}

#[derive(Clone)]
pub struct TaskRecord {
    pub task_id: String,
    pub task: String,
    pub status: String, // "running" | "done" | "failed" | "not_confirmed" | "stopped"
    pub report: Option<TestReport>,
    pub error: Option<String>,
}

impl McpState {
    pub fn new(platform: Arc<dyn DesktopPlatform>, config: ZeroFrameConfig) -> Self {
        let mode = config.mode;
        let trace_dir = config.trace_dir.as_ref().map(PathBuf::from);
        Self {
            platform,
            config,
            inner: Arc::new(Mutex::new(SessionState {
                mode,
                target: CaptureTarget::PrimaryDisplay,
                pins: HashMap::new(),
                last_target: None,
                last_mapping: None,
                trace_dir,
                tasks: HashMap::new(),
                watch: None,
                fallback_targets: Vec::new(),
            })),
            switches: Arc::default(),
        }
    }

    /// The stop switch for a request that has just arrived.
    fn new_switch(&self) -> Arc<AtomicBool> {
        let switch = Arc::new(AtomicBool::new(false));
        let mut all = self.switches.lock().unwrap_or_else(|e| e.into_inner());
        all.retain(|s| s.strong_count() > 0);
        all.push(Arc::downgrade(&switch));
        switch
    }

    /// Stop everything that arrived before now.
    pub fn stop_all(&self) {
        let all = std::mem::take(&mut *self.switches.lock().unwrap_or_else(|e| e.into_inner()));
        for switch in all.iter().filter_map(Weak::upgrade) {
            switch.store(true, Ordering::Relaxed);
        }
    }
}

pub fn tool_definitions() -> Value {
    json!([
        {
            "name": "desktop_status",
            "description": "Check ZeroFrame permissions, hot-stream status, active mode/window target, and auto-detected model/subscription providers without capturing a frame.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "desktop_windows",
            "description": "List open windows (window_id, pid, app_name, title, bounds, is_minimized). Several windows can share a title; window_id is always unique, so bind with it.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "desktop_observe",
            "description": "Grab the latest frame from the persistent hot stream (<5ms warm) as a JPEG image plus coordinate mapping, dirty rect diff, and optional on-demand UI inspection.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window_id": { "type": "integer", "description": "Exact window from desktop_windows. Preferred: never ambiguous." },
                    "window_title": { "type": "string", "description": "Window title or app name. Fails with a candidate list if several windows match." },
                    "max_width": { "type": "integer", "default": 1280 },
                    "quality": { "type": "integer", "default": 75 },
                    "inspect_ui": { "type": "boolean", "default": false, "description": "Opt-in on-demand AX/UIA probe (skip for GPU games)." }
                }
            }
        },
        {
            "name": "desktop_act",
            "description": "Execute one or multiple plain-text DSL action lines in a single batch. In `auto` mode (default) input always goes to the bound window in the background first so the user's mouse, keyboard focus and foreground app stay untouched; only if the window demonstrably ignores background input does it degrade to a brief foreground burst (immediately restoring user focus and cursor). Reports `screen_changed` and `degraded_to_foreground`. Supports desktop & game primitives: click, double, right, move, drag, aim/move_rel (3D camera), scroll, type, press, key_down, key_up, hold <key> <ms>, wait, wait_change, wait_stable, checkpoint.",
            "inputSchema": {
                "type": "object",
                "required": ["actions"],
                "properties": {
                    "actions": { "type": "string", "description": "Newline-separated DSL commands, e.g. `click 500 620\\nwait_change 3000\\nhold w+shift 1200`." },
                    "coord_space": { "type": "string", "enum": ["norm1000", "image_pixels", "logical_points"], "default": "norm1000" },
                    "window_id": { "type": "integer", "description": "Exact window from desktop_windows (not needed after desktop_set_mode bound one)." },
                    "window_title": { "type": "string", "description": "Window title or app name. Fails with a candidate list if several windows match." },
                    "observe_after": { "type": "boolean", "default": false, "description": "If true, wait briefly for screen settle and return the updated screenshot." }
                }
            }
        },
        {
            "name": "desktop_wait_change",
            "description": "Wait efficiently using 256x160 luma diff until the game/app screen changes (e.g. loading screen finishes) or settles, returning the fresh screenshot.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mode": { "type": "string", "enum": ["change", "stable"], "default": "change" },
                    "timeout_ms": { "type": "integer", "default": 5000 }
                }
            }
        },
        {
            "name": "desktop_inspect",
            "description": "On-demand Accessibility / UI Automation inspection (zero overhead on normal frames).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "x": { "type": "number" },
                    "y": { "type": "number" }
                }
            }
        },
        {
            "name": "desktop_checkpoint",
            "description": "Save a labeled black-box QA screenshot checkpoint into the active trace directory.",
            "inputSchema": {
                "type": "object",
                "required": ["label"],
                "properties": {
                    "label": { "type": "string" }
                }
            }
        },
        {
            "name": "desktop_set_mode",
            "description": "Bind one window for all later calls and/or switch execution mode. `auto` (default) always starts in background without taking the mouse or focus, degrading to brief focus-restoring foreground bursts only if the window ignores background input. `background` is strict background-only. `foreground` uses foreground bursts from step 1; ask the user first.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mode": { "type": "string", "enum": ["auto", "background", "foreground", "dry_run", "guide"] },
                    "window_id": { "type": "integer", "description": "Exact window from desktop_windows. Stays bound even if other windows with the same title open later." },
                    "window_title": { "type": "string", "description": "Alternative to window_id. Fails with a candidate list if several windows match. Empty string unbinds." },
                    "trace_dir": { "type": "string", "description": "Optional folder for JSONL test traces and checkpoint screenshots." }
                }
            }
        },
        {
            "name": "desktop_run_task",
            "description": "Delegate an autonomous black-box game test or multi-step desktop task to ZeroFrame's local closed loop. Automatically uses configured `[duplex]` full-duplex video streaming with ClickGuard and independent review when ready, falling back seamlessly to `model` or a zero-key subscription CLI.",
            "inputSchema": {
                "type": "object",
                "required": ["task"],
                "properties": {
                    "task": { "type": "string" },
                    "model": { "type": "string", "description": "Optional provider:model override (e.g. gemini:gemini-3.8-flash, codex-cli:default, claude-cli:sonnet, qwen:qwen3.8-flash, ollama:qwen3-vl:8b)." },
                    "review_model": { "type": "string", "description": "Optional independent provider:model that decides whether the run passed (e.g. codex-cli:default)." },
                    "review_mode": { "type": "string", "enum": ["describe", "close_look", "standard"], "description": "Optional review depth override (defaults to config review_mode or `describe`)." },
                    "duplex": { "type": "boolean", "description": "Optional override for full-duplex video streaming: true forces duplex, false disables it, omitted follows config `[duplex].enabled` (default `auto`)." },
                    "click_guard": { "type": "boolean", "default": true, "description": "Hold back a click when its target changed since the screenshot it was planned on." },
                    "window_id": { "type": "integer" },
                    "window_title": { "type": "string" },
                    "max_steps": { "type": "integer", "default": 20 },
                    "trace_dir": { "type": "string" }
                }
            }
        },
        {
            "name": "desktop_task_status",
            "description": "Read status, report, checkpoints, and detected anomalies of an autonomous task (running, done, failed, stopped, or not_confirmed: not passed, but nothing shows the app at fault). Optionally wait up to `wait_seconds` for completion.",
            "inputSchema": {
                "type": "object",
                "required": ["task_id"],
                "properties": {
                    "task_id": { "type": "string" },
                    "wait_seconds": { "type": "integer", "default": 0 }
                }
            }
        },
        {
            "name": "desktop_suite",
            "description": "Run a multi-case YAML (.yaml), Markdown (.md), or plain-text (.txt / inline `text_cases`) black-box QA test suite on a game/app window (auto-using `[duplex]` video streaming for AI cases when configured) and generate standalone HTML visual timeline, JUnit XML, and TokenUsage metrics.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "suite_path": { "type": "string", "description": "Path to a ZeroFrame YAML (.yaml/.yml), Markdown (.md), or plain-text (.txt) test suite file." },
                    "text_cases": { "type": "string", "description": "Inline plain-text or Markdown natural-language black-box test cases (alternative to `suite_path`)." },
                    "window_id": { "type": "integer", "description": "Exact window from desktop_windows; use it when titles repeat." },
                    "window_title": { "type": "string", "description": "Target window title, for cases that do not name one." },
                    "model": { "type": "string", "description": "Optional vision provider:model override for natural-language AI cases." },
                    "review_model": { "type": "string", "description": "Optional other provider:model that decides whether AI cases passed (e.g. codex-cli:default)." },
                    "review_mode": { "type": "string", "enum": ["describe", "close_look", "standard"], "description": "Optional review depth override for every AI case." },
                    "duplex": { "type": "boolean", "description": "Optional override for full-duplex video streaming on AI cases (omitted follows config `[duplex].enabled`)." },
                    "trace_dir": { "type": "string", "description": "Optional output directory for trace, suite-report.html, and junit.xml." },
                    "dry_run": { "type": "boolean", "default": false },
                    "fail_fast": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "desktop_stop",
            "description": "Emergency kill-switch: immediately stop the running action batch, suite or autonomous test task and everything still waiting its turn. Does not wait for them.",
            "inputSchema": { "type": "object", "properties": {} }
        }
    ])
}

/// Handle a single JSON-RPC 2.0 MCP message. Returns `None` for notifications without `id`.
pub async fn handle_rpc(state: &McpState, req: Value) -> Option<Value> {
    handle_with_switch(state, req, state.new_switch()).await
}

async fn handle_with_switch(state: &McpState, req: Value, stop: Arc<AtomicBool>) -> Option<Value> {
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(Value::Null);

    let result = match method {
        "initialize" => Ok(json!({
            // The client's version if we speak it, else our newest.
            "protocolVersion": params["protocolVersion"]
                .as_str()
                .filter(|v| PROTOCOL_VERSIONS.contains(v))
                .unwrap_or(PROTOCOL_VERSIONS[0]),
            "capabilities": { "tools": {} },
            "instructions": INSTRUCTIONS,
            "serverInfo": {
                "name": "zeroframe",
                "version": env!("CARGO_PKG_VERSION")
            }
        })),
        "notifications/initialized" | "ping" => {
            if id.is_none() {
                return None;
            }
            Ok(json!({}))
        }
        "tools/list" => Ok(json!({ "tools": tool_definitions() })),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            Ok(call_tool(state, name, args, &stop).await)
        }
        other => Err((-32601, format!("method not found: {other}"))),
    };

    let id = id?;
    Some(match result {
        Ok(res) => json!({ "jsonrpc": "2.0", "id": id, "result": res }),
        Err((code, message)) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message }
        }),
    })
}

async fn call_tool(state: &McpState, name: &str, args: Value, stop: &Arc<AtomicBool>) -> Value {
    match dispatch_tool(state, name, args, stop).await {
        Ok(val) => val,
        Err(err) => json!({
            "isError": true,
            "content": [{ "type": "text", "text": err }]
        }),
    }
}

async fn dispatch_tool(
    state: &McpState,
    name: &str,
    args: Value,
    stop: &Arc<AtomicBool>,
) -> Result<Value, String> {
    match name {
        "desktop_status" => {
            let caps = state.platform.capabilities();
            let displays = state.platform.list_displays().unwrap_or_default();
            let detected = detect_available_providers(&state.config);
            let ready: Vec<_> = detected.into_iter().filter(|d| d.ready).collect();
            let st = state.inner.lock().await;
            let body = json!({
                "mode": st.mode,
                "target": st.target,
                "configured_model": state.config.model,
                "capabilities": caps,
                "displays": displays,
                "ready_providers": ready
            });
            Ok(text_result(serde_json::to_string_pretty(&body).unwrap()))
        }
        "desktop_windows" => {
            let mut wins = state.platform.list_windows().map_err(|e| e.to_string())?;
            wins.extend(state.platform.list_minimized_windows().unwrap_or_default());
            Ok(text_result(serde_json::to_string_pretty(&wins).unwrap()))
        }
        "desktop_observe" => {
            let target = target_from_args(state, &args).await?;
            let max_w = args
                .get("max_width")
                .and_then(Value::as_u64)
                .unwrap_or(state.config.max_image_width as u64) as u32;
            let quality = args
                .get("quality")
                .and_then(Value::as_u64)
                .unwrap_or(state.config.jpeg_quality as u64) as u8;
            let inspect = args
                .get("inspect_ui")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let started = Instant::now();
            let frame = state
                .platform
                .capture(&target, max_w, quality)
                .await
                .map_err(|e| e.to_string())?;
            let capture_ms = started.elapsed().as_millis() as u64;
            {
                let mut st = state.inner.lock().await;
                st.last_target = Some(target.clone());
                st.last_mapping = Some(frame.mapping);
                // Nothing was sent since this frame: what moves from here on is the screen itself.
                st.watch_for(&target).begin(&frame.luma);
            }

            let ui = if inspect {
                state.platform.inspect_ui(&target, None).await.ok()
            } else {
                None
            };

            let b64 = base64::engine::general_purpose::STANDARD.encode(&frame.jpeg);
            let meta = json!({
                "seq": frame.seq,
                "capture_ms": capture_ms,
                "width": frame.width,
                "height": frame.height,
                "dirty_rect": frame.dirty_rect,
                "mapping": frame.mapping,
                "window": frame.window,
                "ui_elements": ui
            });

            Ok(json!({
                "content": [
                    { "type": "image", "data": b64, "mimeType": "image/jpeg" },
                    { "type": "text", "text": serde_json::to_string_pretty(&meta).unwrap() }
                ]
            }))
        }
        "desktop_act" => {
            let script = args
                .get("actions")
                .and_then(Value::as_str)
                .ok_or("missing `actions` string")?;
            let actions = parse_script(script)
                .map_err(|(line, err)| format!("DSL parse error at line {line}: {err}"))?;
            let coord_space = match args.get("coord_space").and_then(Value::as_str) {
                Some("image_pixels") => CoordSpace::ImagePixels,
                Some("logical_points") => CoordSpace::LogicalPoints,
                _ => CoordSpace::Norm1000,
            };
            let target = target_from_args(state, &args).await?;

            let window = resolve_target_window(state.platform.as_ref(), &target)
                .map_err(|e| e.to_string())?;
            let (session_mode, known_fallback, mut cached_mapping, watch) = {
                let mut st = state.inner.lock().await;
                let matched = st.last_target.as_ref() == Some(&target);
                let watch = st.watch_for(&target);
                let known_fallback =
                    st.mode == ExecutionMode::Auto && st.fallback_targets.contains(&target);
                (
                    st.mode,
                    known_fallback,
                    if matched { st.last_mapping } else { None },
                    watch,
                )
            };
            let mode = if known_fallback {
                ExecutionMode::Foreground
            } else {
                session_mode
            };
            // The window may have moved since the last screenshot.
            if let (Some(m), Some(w)) = (cached_mapping.as_mut(), window.as_ref()) {
                m.target_rect = w.bounds;
            }
            let prev_focus = capture_user_focus(&state.platform, window.as_ref(), mode);
            ensure_target_focused(&state.platform, window.as_ref(), mode).await;
            let mapping = match cached_mapping {
                Some(m) => m,
                None => {
                    let f = state
                        .platform
                        .capture(&target, state.config.max_image_width, state.config.jpeg_quality)
                        .await
                        .map_err(|e| e.to_string())?;
                    let mut st = state.inner.lock().await;
                    st.last_target = Some(target.clone());
                    st.last_mapping = Some(f.mapping);
                    f.mapping
                }
            };
            let ctx = ExecutionContext {
                mode,
                coord_space,
                cursor_speed: state.config.cursor_speed,
                typing_interval_us: state.config.typing_interval_us,
                target: target.clone(),
                max_image_width: state.config.max_image_width,
                jpeg_quality: state.config.jpeg_quality,
                mapping,
                watch,
            };

            let mut credit = WaitBudget::zero();
            let mut batch = execute_batch(
                &state.platform,
                &ctx,
                &actions,
                &mut credit,
                stop,
                1,
                None,
            )
            .await;
            if known_fallback {
                batch.degraded_to_foreground = true;
                batch.effective_mode = Some(ExecutionMode::Foreground);
            } else if session_mode == ExecutionMode::Auto
                && batch.degraded_to_foreground
                && batch.screen_changed == Some(true)
            {
                // It took in the foreground what it had ignored in the background.
                let mut st = state.inner.lock().await;
                if !st.fallback_targets.contains(&target) {
                    st.fallback_targets.push(target.clone());
                }
            }

            let observe_after = args
                .get("observe_after")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let settled_frame = if observe_after {
                wait_for_screen_stable(&state.platform, &ctx, Duration::from_millis(900), stop)
                    .await
                    .ok()
            } else {
                None
            };
            restore_user_focus(&state.platform, prev_focus, window.as_ref().map(|w| w.pid)).await;
            if let Some(frame) = settled_frame {
                let b64 = base64::engine::general_purpose::STANDARD.encode(&frame.jpeg);
                return Ok(json!({
                    "content": [
                        { "type": "text", "text": serde_json::to_string_pretty(&batch).unwrap() },
                        { "type": "image", "data": b64, "mimeType": "image/jpeg" }
                    ]
                }));
            }

            Ok(text_result(serde_json::to_string_pretty(&batch).unwrap()))
        }
        "desktop_wait_change" => {
            let mode_s = args
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("change");
            let timeout_ms = args
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .unwrap_or(5_000);
            let target = target_from_args(state, &args).await?;
            let f0 = state
                .platform
                .capture(&target, state.config.max_image_width, state.config.jpeg_quality)
                .await
                .map_err(|e| e.to_string())?;
            let (mode, watch) = {
                let mut st = state.inner.lock().await;
                (st.mode, st.watch_for(&target))
            };
            let ctx = ExecutionContext {
                mode,
                coord_space: CoordSpace::Norm1000,
                cursor_speed: state.config.cursor_speed,
                typing_interval_us: state.config.typing_interval_us,
                target: target.clone(),
                max_image_width: state.config.max_image_width,
                jpeg_quality: state.config.jpeg_quality,
                mapping: f0.mapping,
                watch,
            };

            let (changed, frame) = if mode_s == "stable" {
                let f = wait_for_screen_stable(
                    &state.platform,
                    &ctx,
                    Duration::from_millis(timeout_ms),
                    stop,
                )
                .await?;
                (true, f)
            } else {
                let changed = wait_for_screen_change(
                    &state.platform,
                    &ctx,
                    Duration::from_millis(timeout_ms),
                    stop,
                )
                .await?;
                let f = state
                    .platform
                    .capture(&target, state.config.max_image_width, state.config.jpeg_quality)
                    .await
                    .map_err(|e| e.to_string())?;
                (changed, f)
            };

            let b64 = base64::engine::general_purpose::STANDARD.encode(&frame.jpeg);
            Ok(json!({
                "content": [
                    { "type": "image", "data": b64, "mimeType": "image/jpeg" },
                    { "type": "text", "text": serde_json::to_string_pretty(&json!({
                        "changed": changed,
                        "seq": frame.seq,
                        "dirty_rect": frame.dirty_rect
                    })).unwrap() }
                ]
            }))
        }
        "desktop_inspect" => {
            let target = target_from_args(state, &args).await?;
            let pt = match (
                args.get("x").and_then(Value::as_f64),
                args.get("y").and_then(Value::as_f64),
            ) {
                (Some(x), Some(y)) => Some(zeroframe_core::Point::new(x, y)),
                _ => None,
            };
            let elems = state
                .platform
                .inspect_ui(&target, pt)
                .await
                .map_err(|e| e.to_string())?;
            Ok(text_result(serde_json::to_string_pretty(&elems).unwrap()))
        }
        "desktop_checkpoint" => {
            let label = args
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("checkpoint");
            let target = target_from_args(state, &args).await?;
            let frame = state
                .platform
                .capture(&target, state.config.max_image_width, state.config.jpeg_quality)
                .await
                .map_err(|e| e.to_string())?;
            let dir = state
                .inner
                .lock()
                .await
                .trace_dir
                .clone()
                .unwrap_or_else(|| PathBuf::from("runs"));
            let rec = TestTraceRecorder::create(&dir, "mcp-checkpoints")
                .map_err(|e| e.to_string())?;
            let path = rec
                .save_screenshot(label, &frame.jpeg)
                .map_err(|e| e.to_string())?;
            Ok(text_result(
                json!({ "label": label, "saved_path": path.display().to_string(), "seq": frame.seq })
                    .to_string(),
            ))
        }
        "desktop_set_mode" => {
            let mode = match args.get("mode").and_then(Value::as_str) {
                Some("dry_run") => Some(ExecutionMode::DryRun),
                Some("guide") => Some(ExecutionMode::Guide),
                Some("auto") => Some(ExecutionMode::Auto),
                Some("background") => Some(ExecutionMode::Background),
                Some("foreground") => Some(ExecutionMode::Foreground),
                Some(other) => return Err(format!("unknown mode `{other}`")),
                None => None,
            };
            let unbind = args
                .get("window_title")
                .and_then(Value::as_str)
                .is_some_and(|t| t.trim().is_empty());
            // Binding is an explicit request, so look the window up afresh.
            let bound = match requested_window(&args) {
                Some((key, wanted)) => {
                    let pinned = pin_target(state.platform.as_ref(), &wanted)
                        .await
                        .map_err(|e| e.to_string())?;
                    Some((key, pinned))
                }
                None if unbind => Some((String::new(), CaptureTarget::PrimaryDisplay)),
                None => None,
            };
            let mut st = state.inner.lock().await;
            if let Some(m) = mode {
                st.mode = m;
                st.fallback_targets.clear();
            }
            if let Some((key, target)) = bound {
                if !key.is_empty() {
                    st.pins.insert(key, target.clone());
                }
                st.target = target;
                st.last_target = None;
                st.last_mapping = None;
            }
            if let Some(dir) = args.get("trace_dir").and_then(Value::as_str) {
                st.trace_dir = Some(PathBuf::from(dir));
            }
            let window = resolve_target_window(state.platform.as_ref(), &st.target)
                .ok()
                .flatten();
            Ok(text_result(
                json!({ "mode": st.mode, "target": st.target, "window": window }).to_string(),
            ))
        }
        "desktop_run_task" => {
            let task = args
                .get("task")
                .and_then(Value::as_str)
                .ok_or("missing `task`")?
                .to_string();
            let model_override = args.get("model").and_then(Value::as_str).map(str::to_string);
            let review_model = args
                .get("review_model")
                .and_then(Value::as_str)
                .map(str::to_string);
            let duplex_override = args.get("duplex").and_then(Value::as_bool);
            let click_guard = args
                .get("click_guard")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let review_mode = match state
                .config
                .resolve_review_mode_str(args.get("review_mode").and_then(Value::as_str))
            {
                Some(raw) => ReviewMode::parse(&raw).ok_or_else(|| {
                    format!("unknown review_mode `{raw}` (expected standard | describe | close_look)")
                })?,
                None => ReviewMode::default_for(true),
            };
            // Validate credentials/config eagerly before returning `running` so misconfigured
            // requests fail immediately with a clear error.
            let duplex_plan = zeroframe_realtime::resolve_duplex(
                &state.config,
                model_override.as_deref(),
                duplex_override,
            )
            .map_err(|e| e.to_string())?;
            if duplex_plan.is_none() {
                state
                    .config
                    .resolve_provider(model_override.as_deref())
                    .map_err(|e| e.to_string())?;
            }
            let _ = state
                .config
                .resolve_reviewer(review_model.as_deref())
                .map_err(|e| e.to_string())?;
            let channel = if duplex_plan.is_some() {
                "duplex"
            } else {
                "standard"
            };

            let target = target_from_args(state, &args).await?;
            let max_steps = args
                .get("max_steps")
                .and_then(Value::as_u64)
                .unwrap_or(20) as u32;
            let trace_dir = args
                .get("trace_dir")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .or_else(|| state.config.trace_dir.as_ref().map(PathBuf::from));

            let task_id = format!("task-{}", &Uuid::new_v4().to_string()[..8]);
            let mode = state.inner.lock().await.mode;
            state.inner.lock().await.tasks.insert(
                task_id.clone(),
                TaskRecord {
                    task_id: task_id.clone(),
                    task: task.clone(),
                    status: "running".into(),
                    report: None,
                    error: None,
                },
            );

            let opts = RunOptions {
                task,
                review_mode,
                target,
                mode,
                cursor_speed: state.config.cursor_speed,
                typing_interval_us: state.config.typing_interval_us,
                max_image_width: state.config.max_image_width,
                jpeg_quality: state.config.jpeg_quality,
                max_steps,
                trace_dir,
                click_guard,
                ..Default::default()
            };
            let platform_clone = state.platform.clone();
            let cfg_clone = state.config.clone();
            let st_clone = state.inner.clone();
            let stop_clone = Arc::clone(stop);
            let tid_clone = task_id.clone();
            tokio::spawn(async move {
                let res = run_with_config(
                    platform_clone,
                    &cfg_clone,
                    opts,
                    model_override.as_deref(),
                    review_model.as_deref(),
                    duplex_override,
                    Arc::clone(&stop_clone),
                )
                .await;
                let mut guard = st_clone.lock().await;
                if let Some(rec) = guard.tasks.get_mut(&tid_clone) {
                    match res {
                        Ok(dispatched) => {
                            let rep = dispatched.report;
                            rec.status = match (rep.passed, rep.inconclusive) {
                                (true, _) => "done",
                                (_, true) if stop_clone.load(Ordering::Relaxed) => "stopped",
                                (_, true) => "not_confirmed",
                                _ => "failed",
                            }
                            .into();
                            rec.report = Some(rep);
                        }
                        Err(e) => {
                            rec.status = "failed".into();
                            rec.error = Some(e.to_string());
                        }
                    }
                }
            });

            Ok(text_result(
                json!({ "task_id": task_id, "status": "running", "channel": channel }).to_string(),
            ))
        }
        "desktop_task_status" => {
            let task_id = args
                .get("task_id")
                .and_then(Value::as_str)
                .ok_or("missing `task_id`")?;
            let wait_s = args
                .get("wait_seconds")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .min(120);
            let deadline = Instant::now() + Duration::from_secs(wait_s);
            loop {
                let snap = state.inner.lock().await.tasks.get(task_id).cloned();
                let Some(rec) = snap else {
                    return Err(format!("unknown task_id `{task_id}`"));
                };
                if rec.status != "running" || Instant::now() >= deadline {
                    return Ok(text_result(
                        serde_json::to_string_pretty(&json!({
                            "task_id": rec.task_id,
                            "task": rec.task,
                            "status": rec.status,
                            "report": rec.report,
                            "error": rec.error
                        }))
                        .unwrap(),
                    ));
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
        "desktop_suite" => {
            let (spec, base_dir) = if let Some(text) = args.get("text_cases").and_then(Value::as_str)
                && !text.trim().is_empty()
            {
                (
                    TestSuiteSpec::from_text_cases(text, "MCP Text QA Suite")
                        .map_err(|e| e.to_string())?,
                    PathBuf::from("."),
                )
            } else if let Some(suite_path) = args.get("suite_path").and_then(Value::as_str) {
                let path = PathBuf::from(suite_path);
                let s = TestSuiteSpec::from_file_auto(&path).map_err(|e| e.to_string())?;
                let dir = path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("."));
                (s, dir)
            } else {
                return Err("missing `suite_path` or `text_cases`".into());
            };
            // Window from this call, else the one bound to the session, else whatever the file names.
            let window_override = match target_from_args(state, &args).await? {
                CaptureTarget::Pinned { window_id, .. } => Some(format!("id:{window_id}")),
                _ => None,
            };
            let model_override = args
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string);
            let dry_run = args
                .get("dry_run")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let fail_fast = args
                .get("fail_fast")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let trace_dir = args
                .get("trace_dir")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .or_else(|| state.config.trace_dir.as_ref().map(PathBuf::from))
                .or_else(|| Some(PathBuf::from("runs")));

            // A mode switched on for this session beats the file; otherwise the file decides.
            let session_mode = state.inner.lock().await.mode;
            let mode_override = if dry_run {
                Some(ExecutionMode::DryRun)
            } else {
                (session_mode != state.config.mode).then_some(session_mode)
            };
            let review_override = match args.get("review_mode").and_then(Value::as_str) {
                Some(raw) => Some(ReviewMode::parse(raw).ok_or_else(|| {
                    format!("unknown review_mode `{raw}` (expected standard | describe | close_look)")
                })?),
                None => None,
            };
            let duplex_override = args.get("duplex").and_then(Value::as_bool);
            let runner = SuiteRunner::new(state.platform.clone());
            let report = runner
                .run(
                    &spec,
                    &base_dir,
                    SuiteRunOptions {
                        window_override,
                        model_override,
                        mode_override,
                        fail_fast_override: fail_fast,
                        output_dir: trace_dir,
                        html_path: None,
                        junit_path: None,
                        config: state.config.clone(),
                        provider_override: None,
                        reviewer_override: None,
                        review_model_override: args.get("review_model").and_then(Value::as_str).map(str::to_string),
                        review_override,
                        click_guard_override: None,
                        ai_executor: Some(Arc::new(DuplexAiExecutor::new(duplex_override))),
                    },
                    Arc::clone(stop),
                )
                .await
                .map_err(|e| e.to_string())?;
            Ok(text_result(serde_json::to_string_pretty(&report).unwrap()))
        }
        "desktop_stop" => {
            state.stop_all();
            Ok(text_result(json!({ "stopped": true }).to_string()))
        }
        other => Err(format!("unknown tool `{other}`")),
    }
}

/// The window named in a tool call, with a key identifying the request.
fn requested_window(args: &Value) -> Option<(String, CaptureTarget)> {
    if let Some(id) = args.get("window_id").and_then(Value::as_u64) {
        return Some((format!("id:{id}"), CaptureTarget::WindowId(id)));
    }
    let title = args.get("window_title").and_then(Value::as_str)?.trim();
    (!title.is_empty()).then(|| (title.to_string(), CaptureTarget::from_selector(title)))
}

/// The window a tool call should use: the one it names, else the one bound to the session. A window
/// is looked up once and then stays locked for as long as its process lives.
async fn target_from_args(state: &McpState, args: &Value) -> Result<CaptureTarget, String> {
    let Some((key, wanted)) = requested_window(args) else {
        return Ok(state.inner.lock().await.target.clone());
    };
    if let Some(t @ CaptureTarget::Pinned { pid, .. }) = state.inner.lock().await.pins.get(&key)
        && state.platform.is_pid_alive(*pid)
    {
        return Ok(t.clone());
    }
    let pinned = pin_target(state.platform.as_ref(), &wanted)
        .await
        .map_err(|e| e.to_string())?;
    state.inner.lock().await.pins.insert(key, pinned.clone());
    Ok(pinned)
}

fn text_result(text: String) -> Value {
    json!({ "content": [{ "type": "text", "text": text }] })
}

/// Serve MCP over stdio (JSON-RPC 2.0, newline-delimited).
pub async fn serve_stdio(state: McpState) -> anyhow::Result<()> {
    serve_lines(state, BufReader::new(tokio::io::stdin()), tokio::io::stdout()).await
}

/// Serve newline-delimited JSON-RPC 2.0. Requests are worked on one after the other in the order
/// they came, as two of them must not use the mouse at once. A stop, a cancellation, a ping and a
/// question about a running task do not wait for their turn.
pub async fn serve_lines<R, W>(state: McpState, reader: R, mut writer: W) -> anyhow::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (answers, mut to_write) = mpsc::unbounded_channel::<Value>();
    let writing = tokio::spawn(async move {
        while let Some(answer) = to_write.recv().await {
            writer.write_all((answer.to_string() + "\n").as_bytes()).await?;
            writer.flush().await?;
        }
        std::io::Result::Ok(())
    });

    let (queue, mut waiting) = mpsc::unbounded_channel::<(Value, Arc<AtomicBool>)>();
    let working = tokio::spawn({
        let (state, answers) = (state.clone(), answers.clone());
        async move {
            while let Some((req, stop)) = waiting.recv().await {
                if let Some(answer) = handle_with_switch(&state, req, stop).await {
                    let _ = answers.send(answer);
                }
            }
        }
    });

    // The stop switches of requests by id, for `notifications/cancelled`.
    let mut open: HashMap<String, Weak<AtomicBool>> = HashMap::new();
    let mut asides = JoinSet::new();
    let mut lines = reader.lines();
    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let _ = answers.send(json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": format!("parse error: {e}") }
                }));
                continue;
            }
        };
        let method = req["method"].as_str().unwrap_or("");
        if method == "notifications/cancelled" {
            let id = req["params"]["requestId"].to_string();
            if let Some(stop) = open.remove(&id).and_then(|s| s.upgrade()) {
                stop.store(true, Ordering::Relaxed);
            }
            continue;
        }
        let tool = req["params"]["name"].as_str().unwrap_or("");
        let at_once = method == "ping"
            || (method == "tools/call" && matches!(tool, "desktop_stop" | "desktop_task_status"));
        let stop = state.new_switch();
        if tool == "desktop_stop" && at_once {
            // Before the next line is read, so that it stops what came before it and nothing else.
            if let Some(answer) = handle_with_switch(&state, req, stop).await {
                let _ = answers.send(answer);
            }
        } else if at_once {
            let (state, answers) = (state.clone(), answers.clone());
            asides.spawn(async move {
                if let Some(answer) = handle_with_switch(&state, req, stop).await {
                    let _ = answers.send(answer);
                }
            });
        } else {
            open.retain(|_, s| s.strong_count() > 0);
            if let Some(id) = req.get("id") {
                open.insert(id.to_string(), Arc::downgrade(&stop));
            }
            let _ = queue.send((req, stop));
        }
        while asides.try_join_next().is_some() {}
        if writing.is_finished() {
            // Nobody reads the answers any more.
            state.stop_all();
            break;
        }
    }

    // No more requests: finish what was asked for and answer it.
    drop(queue);
    working.await?;
    while asides.join_next().await.is_some() {}
    drop(answers);
    writing.await??;
    Ok(())
}

#[derive(Clone)]
struct HttpCtx {
    mcp: McpState,
    token: Option<String>,
}

/// Serve MCP over Streamable HTTP (`POST /mcp`). Whoever can call it controls this computer, so an
/// address that others can reach needs a Bearer token (`ZEROFRAME_MCP_TOKEN`). Without one, only
/// programs on this computer are served, and no web page open in its browser.
pub async fn serve_http(state: McpState, addr: SocketAddr, token: Option<String>) -> anyhow::Result<()> {
    let token = token.map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
    if token.is_none() && !addr.ip().is_loopback() {
        anyhow::bail!(
            "{addr} can be reached from other computers, and whoever can call it controls the mouse and keyboard of this one. Set a secret first: `--token <secret>` or ZEROFRAME_MCP_TOKEN (or listen on 127.0.0.1)"
        );
    }
    let ctx = HttpCtx { mcp: state, token };
    let app = Router::new()
        .route("/mcp", post(http_mcp_handler))
        .with_state(ctx);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("ZeroFrame MCP HTTP listening on http://{addr}/mcp");
    axum::serve(listener, app).await?;
    Ok(())
}

async fn http_mcp_handler(
    State(ctx): State<HttpCtx>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Result<Json<Value>, StatusCode> {
    if let Some(ref expected) = ctx.token {
        let provided = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "))
            .unwrap_or("");
        if !constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
            return Err(StatusCode::UNAUTHORIZED);
        }
    } else if !is_from_this_computer(&headers) {
        return Err(StatusCode::FORBIDDEN);
    }
    match handle_rpc(&ctx.mcp, payload).await {
        Some(resp) => Ok(Json(resp)),
        None => Ok(Json(json!({}))),
    }
}

/// A web page can make the browser call a local address, also under a name of its own that it
/// points here. Such a call names the page in `Origin` or that name in `Host`.
fn is_from_this_computer(headers: &HeaderMap) -> bool {
    let is_local = |authority: &str| {
        let host = match authority.strip_prefix('[') {
            Some(v6) => v6.split(']').next().unwrap_or(""),
            None => authority.split(':').next().unwrap_or(""),
        };
        host.eq_ignore_ascii_case("localhost")
            || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
    };
    let text = |name: &str| headers.get(name).map(|v| v.to_str().unwrap_or(""));
    text("host").is_none_or(is_local)
        && text("origin").is_none_or(|o| o.split_once("://").is_some_and(|(_, host)| is_local(host)))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
