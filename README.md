<div align="center">

# ZeroFrame

**Ultra-fast, clean-room Rust engine for black-box game testing and AI desktop automation.**

*Zero SDK integration. Zero Accessibility dependency. Millisecond frame capture. Works with zero API keys via MCP or existing CLI subscriptions.*

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![Rust 2024](https://img.shields.io/badge/rust-edition%202024-orange.svg)](Cargo.toml)
[![Platforms](https://img.shields.io/badge/platform-macOS%20%7C%20Windows-informational.svg)](#platform-support)
[![MCP](https://img.shields.io/badge/MCP-stdio%20%7C%20HTTP-22c55e.svg)](#1-use-as-an-mcp-tool-for-any-ai-agent-zero-api-key)

English · **[简体中文](README.zh-CN.md)** · [Architecture](docs/architecture.md) · **[Comparison (vs Computer Use & Skydive)](docs/comparison.md)** · [Contributing](CONTRIBUTING.md)

</div>

---

## What is ZeroFrame?

**ZeroFrame** is a lightweight (~5 MB) single-binary Rust engine built by **[fpgames](https://github.com/fpgames)** to give QA engineers, game studios, and AI agents **real-time visual eyes and hardware-level hands** across **macOS** and **Windows**.

Traditional UI test frameworks and desktop agents rely on DOM or Accessibility trees (`AXUIElement` / `UIAutomation`) and slow per-turn screenshot tools. **Games don't expose Accessibility trees** — Unity, Unreal Engine, Godot, Cocos, and custom engines render pure GPU canvases, require hardware scan codes and timed key holds (`hold w+shift 1500`), use relative mouse deltas for 3D camera aiming (`aim`), and stall if input injection drops or delays events.

ZeroFrame solves this from the OS layer up:

- **Millisecond Hot-Stream Capture**:
  - **macOS**: Keeps a persistent native `ScreenCaptureKit` stream warm (`120 Hz`) so grabbing a fresh frame + 256×160 luma dirty-rect diff takes **~2.08 ms** (p50 on Apple Silicon), not 300–500 ms.
  - **Windows**: Persistent `Windows.Graphics.Capture` (`Direct3D11CaptureFramePool::CreateFreeThreaded`) + D3D11 staging readback (capturing DirectX/Vulkan/borderless games without GDI black frames, plus `WDA_EXCLUDEFROMCAPTURE` overlay exclusion and automatic GDI `BitBlt` fallback).
- **Game-Ready HID Input**:
  - **macOS**: Public CoreGraphics HID injection with `localEventsSuppressionInterval = 0.0` (eliminating macOS's default 250 ms post-warp stall), 0.25 ms Unicode typing, critically damped cursor easing, and 3D relative mouse deltas.
  - **Windows**: `PerMonitorAwareV2` DPI handling, **hardware ScanCode (`KEYEVENTF_SCANCODE`) `SendInput`** compatible with DirectInput/RawInput/Unity/Unreal games, and pure relative `MOUSEEVENTF_MOVE` 3D aiming.
- **Window-Scoped & Resolution-Independent**: Lock onto any game window by title, `window_id`, or `pid` (even occluded windows on macOS) and operate in normalized `0..1000` window coordinates across Retina / High-DPI displays.
- **Plain-Text / Markdown & YAML Black-Box QA Suites + Token Reports**: Write natural-language black-box test cases directly in `.md` / `.txt` ([examples/game-qa-cases.md](examples/game-qa-cases.md)), pass inline `--text`, or author multi-case YAML suites (`zeroframe suite`) with `before_each` hooks, mixed DSL & AI cases, retries, declarative assertions, automatic **crash detection** (PID liveness) and **freeze detection**, built-in **`TokenUsage` accounting**, single-file **HTML visual timeline reports** (inline base64 keyframes + token KPIs), and CI-ready **JUnit XML** export.
- **On-Demand UI Inspection (`inspect_ui`)**: Opt-in macOS `AXUIElement` and Windows `UIAutomation` queries (`zeroframe inspect` / MCP `desktop_inspect`) that incur **0 ms overhead** on regular GPU game frames.
- **Streaming Plain-Text Action DSL & Native Realtime Channels**: Executes each action line the instant `\n` arrives from a streaming LLM or persistent realtime WebSocket (`zeroframe realtime` supporting **OpenAI Realtime**, **Gemini Live**, **Doubao Seed-Realtime**, and **Qwen-Omni-Realtime**), with RTT-compensated `WaitBudget` and adaptive `wait_change` / `wait_stable` screen settling.
- **Zero-API-Key Friendly**: Plug directly into external AI agents via MCP, reuse your existing paid CLI subscriptions (`claude`, `codex`, `gemini`), run local vision models (`ollama`, `lmstudio`), or switch across **21+ domestic & overseas API providers** with a single flag.

---

## Measured Local Micro-Benchmarks

Run `zeroframe bench` on your own machine to verify live numbers. Measured on Apple Silicon macOS (release build, 5.9 MB single binary) — see [docs/comparison.md](docs/comparison.md) for the full same-machine comparison against Computer Use (`cua-driver 0.73.7`) and OpenAI Skydive:

| Operation | Measured Latency / Metric |
|---|---:|
| Pure-Canvas game window (`1000×600`) warm MCP `desktop_observe` | **1.45 ms** p50 / **3.35 ms** p95 (**51×** faster than per-call CUA PNG+AX) |
| Full display ScreenCaptureKit warm grab (`1252×938` JPEG + 256×160 luma) | **2.24 ms** p50 / **2.59 ms** p95 |
| Live Safari window (`1324×940`) warm MCP `desktop_observe` | **3.36 ms** p50 (**22×** faster than `cua-driver` 73.88 ms on the same window) |
| 10-round live pure-Canvas stability (click, loading settle, `hold w+shift`, 3D `aim`, CJK) | **10/10 (100%)** · **`0.0 px`** click error · **1,128 ms** p50 (47 ms spread) |
| Measured 9-action AI Markdown black-box case token usage (`1000×600`) | **4,433 tokens** (3 turns, `42.4 KB` JPEG, **7×–11× fewer** than classic HTTP CUA; **0 tokens** for DSL replay) |
| 256×160 luma dirty-rect diff / Streaming DSL parser | **12.40 µs** / frame · **0.20 µs** / action |

---

## No API Key Required — 4 Flexible Ways to Run

| Mode | API Key Needed? | How it works |
|---|---|---|
| **1. MCP Server** | **No** | Plug `zeroframe mcp` into Claude Code, Cursor, Codex, Windsurf, or OpenClaw. The host agent uses its own model/subscription to call ZeroFrame's fast `desktop_observe` / `desktop_act` tools. |
| **2. Subscription CLI Bridge** | **No** | Reuse your already signed-in `claude` (Claude Pro/Max), `codex` (ChatGPT Plus/Pro), or `gemini` CLI in locked-down, tool-disabled mode. ZeroFrame never reads or copies your OAuth tokens. |
| **3. Local Vision Models** | **No** | Connect to local **Ollama** (`ollama:qwen3-vl:8b`), **LM Studio**, or self-hosted **vLLM**. |
| **4. Cloud API Providers (21+)** | Yes | One-line switching across **Volcengine Ark (Doubao Seed)**, **Alibaba Bailian (Qwen3-VL, auto `enable_thinking=false`)**, **Zhipu GLM**, **Moonshot Kimi**, **DeepSeek**, **SiliconFlow**, **MiniMax**, **OpenAI**, **Anthropic**, **Google Gemini**, **OpenRouter**, **xAI**, **Groq**, **Cerebras**, and any OpenAI-compatible gateway (`custom`). |

---

## Installation & Setup

### Build from source (macOS / Windows)

Requires Rust 1.88+ (`rustup`).

```bash
git clone https://github.com/fpgames/zeroframe.git
cd zeroframe
cargo build --release -p zeroframe-cli

# Single binary produced at:
#   macOS:   ./target/release/zeroframe
#   Windows: .\target\release\zeroframe.exe
```

Optional: install into your `PATH`:

```bash
cargo install --path crates/zeroframe-cli
```

### Check permissions & auto-detect ready providers

```bash
zeroframe doctor      # Checks OS permissions, displays, visible windows & ready CLIs/keys
zeroframe providers   # Lists all 21 supported providers and readiness status
zeroframe init        # Generates ~/.config/zeroframe/config.toml with best detected default
```

> **macOS Permissions**: Grant **Screen Recording** and **Accessibility** to your terminal (or host app) in *System Settings → Privacy & Security*.
> **Windows Notes**: For games running elevated (as Administrator), launch `zeroframe` from an elevated terminal so `SendInput` reaches the game window.

---

## How to Use ZeroFrame

### 1. Use as an MCP Tool for Any AI Agent (Zero API Key)

Add ZeroFrame to Claude Code, Cursor, Codex, Windsurf, or any MCP-compatible client ([examples/mcp-clients.json](examples/mcp-clients.json)):

```json
{
  "mcpServers": {
    "zeroframe": {
      "command": "/absolute/path/to/zeroframe",
      "args": ["mcp"]
    }
  }
}
```

Or expose authenticated loopback Streamable HTTP (`POST /mcp`):

```bash
export ZEROFRAME_MCP_TOKEN="$(openssl rand -hex 32)"
zeroframe mcp --http 127.0.0.1:8766
```

#### Exposed MCP Tools (11)

| Tool | Purpose |
|---|---|
| `desktop_status` | Inspect permissions, hot-stream status, active mode/target, and ready providers (no capture). |
| `desktop_windows` | List visible desktop and game windows (`window_id`, `pid`, `app_name`, `title`, `bounds`). |
| `desktop_observe` | Grab a fresh JPEG frame + `dirty_rect` + coordinate mapping (optionally bound to a game window). |
| `desktop_act` | Execute one or many plain-text DSL action lines in a single zero-stall batch (optional `observe_after`). |
| `desktop_wait_change` | Poll 256×160 luma diff until a loading screen changes (`change`) or animation settles (`stable`). |
| `desktop_checkpoint` | Save a labeled QA screenshot into the active trace directory. |
| `desktop_inspect` | Opt-in on-demand Accessibility / UIA inspection (zero overhead on regular frames). |
| `desktop_set_mode` | Switch mode (`foreground` / `background` / `dry_run` / `guide`) or bind a persistent game window. |
| `desktop_run_task` | Launch an autonomous visual test task in the background (returns `task_id`). |
| `desktop_task_status` | Poll or wait (`wait_seconds`) for an autonomous task's status, checkpoints, anomalies, and `TestReport`. |
| `desktop_stop` | Emergency kill-switch to immediately abort any active batch or autonomous run. |

---

### 2. Run Deterministic Black-Box Game Test Scripts (`exec`)

Write clean, resolution-independent `.dsl` smoke tests ([examples/game-smoke-test.dsl](examples/game-smoke-test.dsl)):

```text
# Click "Start Game" near bottom-center (0-1000 window coordinates)
click 500 720

# Wait for loading screen transition without blind fixed sleeps
wait_change 8000
wait_stable 3000
checkpoint "entered_world"

# Sprint forward (hardware ScanCode chord) and pan 3D camera
hold w+shift 1500
aim 240 -20 12
checkpoint "after_camera_pan"

press esc
wait_stable 1000
checkpoint "pause_menu"
done "Game smoke test finished"
```

Run it against a live game window (or add `--dry-run` / `--mock` to test without real input):

```bash
zeroframe windows
zeroframe exec examples/game-smoke-test.dsl --window "MyGame" --trace-dir runs
```

---

### 3. Run Autonomous Vision-Driven Black-Box Testing (`run`)

Let any vision model or signed-in subscription CLI playtest a scenario end-to-end, streaming actions line-by-line and recording `trace.jsonl`, keyframe `.jpg`s, and `report.json`:

```bash
# Auto-detect (uses env API key -> signed-in claude/codex/gemini CLI -> local Ollama)
zeroframe run "Enter the lobby, open settings, toggle sound, and return to main menu" \
  --window "MyGame" --trace-dir runs

# Explicitly pick a zero-key subscription CLI:
zeroframe run "Complete the tutorial battle" --window "MyGame" --model claude-cli:sonnet
zeroframe run "Complete the tutorial battle" --window "MyGame" --model codex-cli:default

# Explicitly pick any domestic, overseas, or local provider:
zeroframe run "Verify shop purchase dialog opens" --window "MyGame" --model qwen:qwen3-vl-plus
zeroframe run "Verify shop purchase dialog opens" --window "MyGame" --model doubao:doubao-seed-2-2-turbo
zeroframe run "Verify shop purchase dialog opens" --window "MyGame" --model openai:gpt-4.1-mini
zeroframe run "Verify shop purchase dialog opens" --window "MyGame" --model anthropic:claude-sonnet-4-6
zeroframe run "Verify shop purchase dialog opens" --window "MyGame" --model ollama:qwen3-vl:8b
```

---

### 4. Simple Single-File Configuration

Create `~/.config/zeroframe/config.toml` (or `./zeroframe.toml` inside your game test repo — see [examples/config.toml](examples/config.toml)):

```toml
model = "auto"            # or "claude-cli:sonnet", "qwen:qwen3-vl-plus", "doubao:doubao-seed-2-2-turbo", ...
mode = "foreground"       # foreground | background | dry_run | guide
cursor_speed = "fast"     # fast | balanced | deliberate
max_image_width = 1280
jpeg_quality = 75
typing_interval_us = 250

# Uncomment only what you need (or export standard env vars like DASHSCOPE_API_KEY / ARK_API_KEY / OPENAI_API_KEY):
# [providers.qwen]
# api_key = "sk-..."
# model = "qwen3-vl-plus"
#
# [providers.custom]
# base_url = "http://127.0.0.1:8000/v1"
# model = "my-vlm"
```

---

## Action-Line DSL Reference

| Command | Example | Description |
|---|---|---|
| `click` / `double` / `right` / `middle` | `click 500 620` | Mouse click (`0..1000` window-normalized by default) |
| `move` | `move 300 400` | Move cursor to target coordinates |
| `drag` | `drag 200 500 700 500 250` | Drag from `(x1,y1)` to `(x2,y2)` over duration ms |
| `aim` / `move_rel` | `aim 180 -20 10` | Relative mouse delta for 3D FPS/TPS camera look |
| `scroll` | `scroll down at 500 500` | Scroll vertically/horizontally (`up`, `down`, or integer delta) |
| `type` | `type "Hero_01"` | High-speed Unicode / CJK typing |
| `press` | `press esc`, `press ctrl+shift+r` | Tap key or shortcut chord (hardware ScanCode on Windows) |
| `hold` | `hold w+shift 1500` | Hold a key or chord for `ms` (movement / sprint / charge) |
| `key_down` / `key_up` | `key_down w` / `key_up w` | Explicit press/release control |
| `wait` | `wait 500` / `wait 0.5s` | Wait duration (RTT-deducted via `WaitBudget` during model turns) |
| `wait_change` | `wait_change 8000` | Block until 256×160 luma grid detects a visual change |
| `wait_stable` | `wait_stable 3000` | Block until consecutive frames settle |
| `checkpoint` | `checkpoint "boss_room"` | Capture labeled QA screenshot & log trace marker |
| `assert` / `fail` / `done` | `done "All checks passed"` | Record black-box QA assertion or terminal pass/fail state |

---

## Workspace Crates

```text
crates/
├── zeroframe-core       # Coordinates (NORM1000 / 28px-patch), 256×160 Luma FrameGate, WaitBudget, JSONL Trace, HTML Timeline & JUnit XML
├── zeroframe-dsl        # Fault-tolerant SSE streaming action-line parser (desktop + game primitives)
├── zeroframe-platform   # macOS ScreenCaptureKit + zero-suppression CGEvent + AXUIElement; Windows WGC D3D11 + ScanCode SendInput + UIA; MockPlatform
├── zeroframe-providers  # 21+ providers: Subscription CLIs (Claude/Codex/Gemini), Ollama, CN & Global APIs
├── zeroframe-engine     # Streaming turn executor, YAML QA suite runner, adaptive settling, crash/freeze anomaly detector
├── zeroframe-realtime   # Native realtime multimodal WebSocket/WebRTC channel (OpenAI Realtime, Gemini Live, Doubao Seed-Realtime, Qwen-Omni-Realtime)
├── zeroframe-mcp        # MCP Server (stdio + Bearer Streamable HTTP, 12 tools incl. desktop_suite)
└── zeroframe-cli        # Single `zeroframe` binary (init, doctor, providers, windows, observe, inspect, act, exec, suite, run, realtime, mcp, bench)
```

See [docs/architecture.md](docs/architecture.md) for architecture diagrams and design details.

### Run Plain-Text / Markdown & YAML QA Suites + Realtime Sessions

```bash
# Run natural-language Markdown / plain-text (.md / .txt) black-box QA cases directly against a game window
zeroframe suite examples/game-qa-cases.md --window "MyGame" --model qwen:qwen3-vl-plus --trace-dir runs/qa

# Or pass inline plain-text black-box test cases without creating a file
zeroframe suite --window "MyGame" --model doubao:doubao-seed-2-2-turbo --text "
## Smoke Test
1. Click PLAY and wait for the lobby to finish loading
2. Hold W+Shift for 1.5s, aim camera right, and press Space
Expected: Character moves and jumps with no crash or freeze
"

# Run a deterministic/hybrid YAML black-box QA suite with HTML visual timeline, Token KPIs & JUnit XML
zeroframe suite examples/game-qa-suite.yaml --window "MyGame" --trace-dir runs/qa --junit runs/junit.xml

# Run a native low-latency realtime multimodal session
zeroframe realtime "Complete tutorial combat and verify lobby returns" --provider qwen-realtime --window "MyGame"
zeroframe realtime "Complete tutorial combat and verify lobby returns" --provider gemini-live --window "MyGame"
zeroframe realtime "Complete tutorial combat and verify lobby returns" --provider doubao-realtime --window "MyGame"
zeroframe realtime "Complete tutorial combat and verify lobby returns" --provider openai-realtime --window "MyGame"

# On-demand Accessibility / UIAutomation inspection (0 ms overhead on regular game runs)
zeroframe inspect --window "MyApp"
```

## Platform Support

- **macOS (Apple Silicon / Intel, macOS 14+)**: Native `ScreenCaptureKit` persistent hot stream + ImageIO JPEG + CoreGraphics zero-suppression HID input + on-demand `AXUIElement` inspection.
- **Windows (Windows 10/11)**: Persistent `Windows.Graphics.Capture` + Direct3D 11 staging readback (with `WDA_EXCLUDEFROMCAPTURE` and automatic GDI `BitBlt` fallback), `PerMonitorAwareV2` DPI, hardware ScanCode `SendInput`, relative 3D mouse deltas, process liveness crash detection, and on-demand `UIAutomation` inspection.

## License

Dual-licensed under **MIT** ([LICENSE-MIT](LICENSE-MIT)) or **Apache-2.0** ([LICENSE-APACHE](LICENSE-APACHE)), at your option. 100% clean-room Rust implementation.
