# AGENTS.md — ZeroFrame Development Guide

## Project Mission
**ZeroFrame** (`github.com/fpgames/zeroframe`) is an ultra-fast, clean-room Rust desktop & black-box game testing engine (dual-licensed `MIT OR Apache-2.0`).

Core goals:
1. **Millisecond capture & input latency** on macOS and Windows (persistent hot capture stream, zero-suppression HID input, streaming action-line execution, RTT-compensated `WaitBudget`).
2. **Game black-box QA first**: pure GPU canvas capture without Accessibility overhead, window-scoped `0..1000` normalized coordinates, hardware ScanCodes (`KEYEVENTF_SCANCODE`), timed chords (`hold w+shift 1500`), 3D relative mouse aiming (`aim`), adaptive loading/animation detection (`wait_change` / `wait_stable`), process crash & freeze anomaly detection, and structured `trace.jsonl` + keyframe JPEG + `report.json` output.
3. **Zero-API-key usability + universal model compatibility**:
   - Pluggable MCP server (`stdio` + Bearer `Streamable HTTP`) requiring **zero API key** for atomic/batch control tools (`desktop_observe`, `desktop_act`, `desktop_wait_change`, etc.).
   - Zero-key personal subscription CLI bridges (`claude-cli`, `codex-cli`, `gemini-cli`) + local Ollama/LM Studio.
   - 21+ domestic & overseas API providers (`doubao`, `qwen`, `zhipu`, `kimi`, `deepseek`, `siliconflow`, `minimax`, `openai`, `anthropic`, `gemini`, `openrouter`, `xai`, `groq`, `cerebras`, `custom`).

## A Tool for Any Agent and for the Command Line
- Nobody has to know ZeroFrame's code or edit a settings file to use it: `install.sh` / `install.ps1`, then `zeroframe setup` (`crates/zeroframe-cli/src/setup.rs`), which adds only its own entry, keeps a copy of the file and leaves alone what it cannot parse.
- The MCP tools and the commands can do the same things. Commands print JSON only on standard output, and exit with 0 only if it worked.
- How to use it is written once, in `skills/zeroframe/SKILL.md` (also printed by `zeroframe guide`); the short form every agent gets on connecting is `INSTRUCTIONS` in `zeroframe-mcp`. Keep both true when a tool, command or action changes. Nothing in them is about one app.

## Architecture & Performance Invariants
- **macOS Capture (`crates/zeroframe-platform/src/macos/sck_bridge.m`)**: keep `SCStream` persistent with `minimumFrameInterval = CMTimeMake(1, 120)` and `queueDepth = 8`. Warm frame grab + 256×160 Luma grid + ImageIO JPEG should stay `< 5 ms` p50.
- **macOS Input (`crates/zeroframe-platform/src/macos/input.rs`)**: always set `CGEventSourceSetLocalEventsSuppressionInterval(src, 0.0)` around `CGWarpMouseCursorPosition` (eliminates macOS's default 250 ms post-warp suppression delay), default `250 µs` typing interval, critically damped spring ease, and keep AX inspection strictly opt-in off the hot path.
- **Windows Platform (`crates/zeroframe-platform/src/windows/`)**: keep persistent `Windows.Graphics.Capture` (`wgc.rs`, `Direct3D11CaptureFramePool::CreateFreeThreaded` + D3D11 staging readback + `WDA_EXCLUDEFROMCAPTURE` + automatic GDI `BitBlt` fallback), `PerMonitorAwareV2`, `KEYEVENTF_SCANCODE` for DirectInput/Unity/Unreal games, relative `MOUSEEVENTF_MOVE` for 3D camera, `dwExtraInfo` event tag, and opt-in `UIAutomation` (`uia.rs`) strictly off the hot path.
- **Background Input (default mode)**: `DesktopPlatform::background_input` must never move the real cursor, change keyboard focus or switch the foreground app. macOS posts events to the target process (`macos/background.m`); Windows posts window messages from one dedicated thread (`windows/background.rs`), each with the target window's own DPI awareness (positions are already in its coordinates; otherwise Windows scales them twice for older games). `SendInput` / `CGEventPost` are foreground-mode only. A game that ignores window messages can offer an input connector (`zeroframe-platform/src/connector.rs`, `docs/input-connector.md`, Unity script in `connectors/unity`); it is found by process id, used only if the pipe belongs to that process, and nothing in it may be specific to one game. Some apps ignore background input: a run in which nothing sent ever showed ends as `inconclusive` with that reason (`background_input_ignored`), never as a frozen app. Sessions pin one window (`CaptureTarget::Pinned { window_id, pid }`); an ambiguous title must fail with the candidate list, never pick silently. Live desktop checks: `ZEROFRAME_LIVE=1 cargo test -p zeroframe-engine --test live_background_macos` (or `live_background_windows`, which also runs in CI).
- **Honest Results**: model latency (`WaitBudget`) is forfeited after the first input action in a reply; `wait_change` / `wait_stable` / freeze detection compare against the pre-input frame and ignore learned background animation (`zeroframe-core/src/motion.rs`, `zeroframe-engine/src/screen.rs`); `done` and `fail` are refused when the same reply sent input and otherwise require a review of every precondition, checked step and expectation against the run's numbered keyframes in time order (`zeroframe-engine/src/review.rs`; every distinct screen, notable state change and content unlike every kept shot gets one, up to 12 shots, 20 for `describe` / `close_look`, the tester's checkpoints first and near-duplicates last, before stages are spread), where a pass needs evidence and a cited screenshot, contradicting verdicts, identical neighbouring cited screenshots and out-of-order steps are unsure (a revisited screen counts as any of its visits), a screenshot is kept right after typing when another input follows in the same reply, only if the screen changed (`zeroframe-engine/src/typed.rs`), and the reviewer is told only engine measurements (steps, picture change against each screen's own learned animation, where a page that came up once while being watched is not animation, inputs sent with the unit of their positions), never the tester's checkpoint names or claims; review modes (`standard` / `describe` / `close_look`, `zeroframe-engine/src/reviewer.rs`) never make a pass out of anything else (a closer look judges the check again on the cited screenshots and those around them without being told the first verdict, answers for each thing the check asks for on its own, one not shown keeping it from passing, and only turns a pass it does not share, or a fail it finds met, into unsure, while an unsure stays unsure without another look; `review_model` lets another model than the tester judge, `AgentRunner::with_reviewer`, `describe` by default; how to judge is one short set of general rules shared by all modes (`JUDGING` in `prompt.rs`): judge what a check is meant to establish, and never add rules, word lists or text splitting for one game, screen, input or wording; outcomes and the last step are always shown the run's last screenshot too), and every review's prompts and replies are saved as `stepNNN_verify.txt`; `zeroframe review` replays a saved run's review (`zeroframe-engine/src/replay.rs`); the tester's claim alone neither passes nor fails a run (`zeroframe-engine/src/claim.rs`): a slip of its own is handed back, a fault of the app ends the run at once, only a check judged failed that is not the tester's doing (or a measured crash or freeze) is a failure of the app, and everything else ends as `inconclusive`, never as a pass; checkpoints without a screenshot fail; agent `assert` lines are recorded as unverified claims, never as passes; prompts use the model's coordinate unit only.
- **Foreground Safety**: before every foreground input, confirm the target process owns the foreground (`foreground_pid`) and, for pointer actions, that `window_at` the point is the target; otherwise send nothing and stop the run (`ActionOutcome::blocked`).
- **Vision Coordinate Accuracy**: align downscaled images to 28 px patches (`<= 1568` patches, `<= 1568` px long edge); disable chain-of-thought (`enable_thinking: false`) for Qwen3-VL / Bailian.
- **Streaming Execution & Realtime Channels**: parse plain-text action lines incrementally during SSE or WebSocket (`zeroframe-realtime`) generation and deduct request RTT via `WaitBudget`.
- **Clean-Room Hygiene**: 100% original `MIT OR Apache-2.0` code using documented public OS and vendor APIs only. Never copy code from non-commercial or copyleft repositories.

## Verification Commands
```bash
# Unit + integration tests (MockPlatform + loopback realtime WebSocket, works on any OS)
cargo test --workspace

# Cross-check Windows platform crate from macOS
cargo check --target x86_64-pc-windows-msvc --tests -p zeroframe-core -p zeroframe-dsl -p zeroframe-platform

# Release binary + live diagnostics, micro-benchmarks & YAML suite smoke test
cargo build --release -p zeroframe-cli
./target/release/zeroframe doctor
./target/release/zeroframe bench
./target/release/zeroframe --mock suite examples/game-qa-suite.yaml --trace-dir /tmp/zf-smoke
```

## Completed Milestones
- **Phase 3A — Windows GPU Hot Stream**: Persistent `Windows.Graphics.Capture` (`Direct3D11CaptureFramePool::CreateFreeThreaded` + D3D11 staging readback + `WDA_EXCLUDEFROMCAPTURE` + GDI fallback).
- **Phase 3B — Game QA Test Suites, Visual Reports & On-Demand Inspection**: Multi-case YAML suite runner (`zeroframe suite`), standalone HTML visual timeline reports, JUnit XML export, and opt-in macOS `AXUIElement` / Windows `UIAutomation` `inspect_ui`.
- **Phase 3C — Native Realtime Channels**: `zeroframe-realtime` crate for OpenAI Realtime, Gemini Live, Doubao Seed-Realtime, and Qwen-Omni-Realtime sharing ZeroFrame's hot frame stream and streaming DSL executor.
- **Phase 3D — Release Automation**: `.github/workflows/release.yml` building & publishing macOS arm64 (`.tar.gz`) and Windows x64 (`.zip`) single binaries with SHA256 checksums.
