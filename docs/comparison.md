# ZeroFrame vs Computer Use vs OpenAI Skydive

This document provides an objective, clean-room architectural and benchmark comparison between:

1. **ZeroFrame** (`fpgames/zeroframe`, dual-licensed `MIT OR Apache-2.0`, ~5.9 MB single Rust binary) — an open-source, millisecond-latency engine built specifically for **black-box game QA** and **ultra-fast desktop automation**.
2. **Computer Use** — covering both the **classic discrete HTTP Computer Use loop** (Anthropic Computer Use / OpenAI CUA tool-call paradigm) and modern **AX/CDP-first local drivers** (benchmarked live on the same machine using `cua-driver 0.73.7`).
3. **OpenAI Skydive** (launched publicly on macOS 2026-12-14 and Windows 2026-12-18 inside the ChatGPT desktop app) — OpenAI's closed-source real-time voice + video desktop copilot.

> **Clean-Room Note**: All statements about OpenAI Skydive strictly reflect publicly announced product capabilities and observable product characteristics as of December 2026. Proprietary internal implementation parameters of Skydive are explicitly marked as *closed / undisclosed*.

---

## 1. Executive Summary Matrix

| Dimension | **ZeroFrame** (`v0.1.0`) | **Computer Use** (Classic HTTP CUA / `cua-driver`) | **OpenAI Skydive** (ChatGPT Desktop) |
|---|---|---|---|
| **Primary Positioning** | **Black-box Game QA** + ultra-fast desktop control + MCP server + CI regression suites | General office/browser desktop automation (HTTP screenshot loop or AX/CDP driver) | Interactive personal & office desktop copilot (real-time voice + screen) |
| **License & Footprint** | **Open-source (`MIT OR Apache-2.0`)**, ~5.9 MB single Rust binary | Mixed (cloud APIs closed; drivers vary) | Closed-source proprietary desktop app |
| **OS Support** | **macOS** (Apple Silicon / Intel) + **Windows 10/11** (`x64`) + `MockPlatform` for headless CI | macOS / Windows / Linux (driver-dependent) | macOS (2026-12-14) & Windows (2026-12-18); no Linux / headless CI |
| **Capture Architecture** | **Persistent GPU hot stream**: macOS `ScreenCaptureKit` (120 Hz) + Windows `Windows.Graphics.Capture` (D3D11 staging + GDI fallback) + `WDA_EXCLUDEFROMCAPTURE` | Classic CUA: per-turn discrete full-screen screenshot; `cua-driver`: per-call window PNG + AX tree snapshot | Continuous native H.264 real-time video + audio stream (internal parameters closed/undisclosed) |
| **Warm Frame Capture Latency (Same Machine)** | **1.45 ms** p50 (`1000×600` game canvas MCP E2E)<br>**2.24 ms** p50 (`1252×938` full display)<br>**3.36 ms** p50 (`1324×940` Safari MCP E2E) | `cua-driver 0.73.7` (warm daemon): **73.88 ms** p50 (`1324×940` Safari PNG + AX)<br>Classic HTTP CUA: **300–500+ ms** capture/encode + multi-second HTTP turn | Continuous real-time stream (closed/undisclosed frame latency; publicly reported OSWorld 2.1 ~2 min vs ~11 min discrete polling) |
| **Visual Change / Motion Sensing** | Built-in **256×160 BT.601 Luma dirty-rect** (**12.4 µs/frame**), `wait_change`, `wait_stable`, cursor-aware `GameFreeze` detector | AX revision tracking (blind on GPU game canvases); classic CUA has no built-in dirty-rect settling | Closed / undisclosed internal pipeline |
| **Input Injection** | macOS zero-suppression (`localEventsSuppressionInterval = 0.0`) CGEvent + `250 µs` Unicode/CJK; Windows `KEYEVENTF_SCANCODE` (`PerMonitorAwareV2`) | AX actions / `set_value` / browser CDP + standard OS click/type; usually lacks game ScanCode / zero-suppression tuning | Native real-time mouse/keyboard + click-through visual annotations (internal parameters closed/undisclosed) |
| **Game-Native Input Primitives** | **`hold w+shift 1500`** (modifier-first timed chords), **`aim dx dy steps`** (3D relative camera), **Windows ScanCode**, **`0..1000` window-scoped coords** | Not native (`click`, `double_click`, `drag`, `hotkey`, `press_key` only; no timed chord hold or 3D relative `aim`) | Not exposed as programmable primitives (office/personal UX only) |
| **Action Protocol & Execution** | **Streaming plain-text DSL** (executes line-by-line on `\n`, **0.20 µs/action**), **`WaitBudget`** RTT deduction, **deterministic replay** (`exec` / `suite`) | Discrete JSON tool calls (waits for full JSON before acting); `cua-driver` adds `run_steps` / `run_script` batching | Closed end-to-end multimodal session; no programmable DSL or deterministic script replay |
| **Realtime Multimodal Channels** | Open **`zeroframe-realtime`** WebSocket + WebRTC signaling (**OpenAI Realtime, Gemini Live, Doubao Seed-Realtime, Qwen-Omni-Realtime**, custom WS) | Classic HTTP request/response only | Proprietary OpenAI-only real-time channel |
| **Auth & Model Ecosystem** | **Zero-API-key ready** (12-tool MCP + `claude`/`codex`/`gemini` CLI bridges + local Ollama/LM Studio) + **21+ CN & global APIs** (Doubao, Qwen, Zhipu, Kimi, DeepSeek, OpenAI, Anthropic, Gemini, etc.) | Bound to host/API provider keys (no built-in 21+ CN/global provider switcher or zero-key CLI bridges) | **Strictly bound to ChatGPT desktop + ChatGPT Pro / Business Premium** (limited trial on Plus/Standard); no BYO key, no third-party/CN/local models |
| **MCP Server Integration** | **Native 12-tool MCP Server** (`stdio` + Bearer `Streamable HTTP`, zero API key for atomic/batch/suite tools) | `cua-driver` provides local MCP; classic cloud CUA APIs require custom wrapper | **None** (cannot be plugged into Claude Code, Cursor, Codex, Windsurf, or CI) |
| **Game QA Suite & CI Reports** | **YAML multi-case suite** (`before_each`, mixed DSL/AI, retries, assertions), **PID crash & freeze auto-fail**, single-file **HTML visual timeline** + **JUnit XML** | None built-in (recording/replay only; no YAML QA assertions, crash/freeze detection, or JUnit XML) | None (interactive consumer assistant, not a QA/CI tool) |
| **Accessibility (`AX`/`UIA`) Strategy** | **Strictly opt-in** (`inspect_ui` / `desktop_inspect`): **0 ms overhead** on regular GPU game turns | **AX-first** on every observation (great for office/Electron apps; blind/overhead on pure GPU games) | Closed / undisclosed |

---

## 2. Same-Machine Live Benchmarks (Apple Silicon macOS)

All measurements below were collected live on the **same Apple Silicon macOS machine** (`target/release/zeroframe` 5.9 MB vs `cua-driver 0.73.7` warm daemon), targeting both:
1. A **real live Safari window** (`1324×940`, `window_id=14811`) for exact apples-to-apples window observation; and
2. A **native macOS pure-Canvas game test harness** (`1000×600`, borderless `NSWindow` exposing **0 AX child buttons**, matching Unity/Unreal/Godot/Metal game windows) with ground-truth telemetry recorded inside the game process.

### 2.1 Apples-to-Apples Window Capture & Payload Comparison (Same Safari `1324×940` Window)

| Metric | **ZeroFrame (Persistent MCP `stdio`)** | **`cua-driver 0.73.7` (Warm Daemon)** | Difference |
|---|---:|---:|---|
| Warm visual observation **p50** | **3.36 ms** (min **2.69 ms**) | **73.88 ms** (min **69.73 ms**, max **90.25 ms**) | **22.0× faster** |
| Encoded payload size | **~86 KB** (28px patch-aligned `1280×908` JPEG + metadata) | **~398 KB** (`1324×940` PNG + 54-node AX tree JSON/markdown) | **4.6× smaller** |
| Cold first-frame stream init | 216.06 ms (one-time `SCStream` startup) | N/A (per-call capture each time) | Paid once per window session |
| On-demand AX-only inspect | 59.18 ms (51 elements; **0 ms** when disabled) | **38.76 ms** (54 elements; runs on every `get_window_state`) | `cua-driver` is faster for AX-heavy office apps; ZeroFrame skips AX on games |

### 2.2 Pure-Canvas Game Window End-to-End Verification (`1000×600`, 0 AX Child Buttons)

| Test Metric | Measured Ground-Truth Result |
|---|---:|
| Warm persistent MCP `desktop_observe` (includes capture + 256×160 luma + JPEG + base64 + JSON-RPC IPC) | **1.45 ms p50** / **3.35 ms p95** / **1.23 ms min** (**51× faster** than 73.88 ms per-call capture) |
| Full display micro-benchmark (`zeroframe bench`, `1252×938` JPEG + 256×160 luma) | **2.24 ms p50** / **2.59 ms p95** (cold 145.91 ms) |
| 256×160 Luma dirty-rect diff (`zeroframe bench`) | **12.40 µs / frame** |
| Streaming DSL parser (`zeroframe bench`) | **0.20 µs / action** |
| `0..1000` normalized click accuracy (`click 500 500` on `1000×600` canvas PLAY button) | **`0.0 px` error** (`play_button_hit = true`, `last_click_norm = (500, 500)`) |
| Adaptive loading settle (`wait_change` + `wait_stable` across 300 ms animated loading bar) | Settled cleanly into `scene = 2` (Arena) without hardcoded sleep |
| Modifier-first timed sprint chord (`hold w+shift 400`) | **`w_had_shift = true`**, real Cocoa hold duration **`374.4 ms`** |
| 3D relative camera aiming (`aim 120 -30 8`) | Exact **`8` events**, **`yaw = 120`**, **`pitch = -30`** |
| Space jump (`press space`) | Exact **`jump_count = 1`** |
| High-speed Unicode & CJK typing (`type "Hero_测试01"` at `250 µs` interval) | Exact **`"Hero_测试01"`** (0 dropped characters) |
| Full 11-action real-OS YAML QA suite (incl. cold stream + loading + 400 ms hold + HTML timeline + JUnit XML) | **1,363 ms total** (`224 KB` standalone `suite-report.html` + `661 B` `junit.xml`) |
| Real OS `GameFreeze` detection (frozen canvas while cursor clicks multiple coordinates) | Detected & auto-failed cleanly (cursor-only footprint `<= 32` cells ignored) |
| Real OS `ProcessExited` crash detection (`_exit(1)` mid-suite) | Detected & auto-failed in **48 ms** (`Target process pid=... exited unexpectedly`) |

---

## 3. Architectural Deep Dive: Why Each Tool Excels in Different Scenarios

### Why ZeroFrame Wins for Black-Box Game QA & High-Frequency Visual Control
1. **Games Have No Accessibility Tree**: Unity, Unreal Engine, Godot, Cocos, and custom Metal/DirectX/Vulkan renderers expose a single opaque canvas. AX-first drivers spend 40–90 ms querying empty trees and taking per-call PNG screenshots, whereas ZeroFrame keeps a native GPU stream (`ScreenCaptureKit` / `Windows.Graphics.Capture`) hot for **1–3 ms** warm frames and uses a **12.4 µs** 256×160 luma grid for motion detection.
2. **Games Require Hardware-Level Input Primitives**: Standard desktop automation lacks modifier-first timed holds (`hold w+shift 1500`), 3D relative camera deltas (`aim 120 -30 8`), macOS zero-suppression warps (`localEventsSuppressionInterval = 0.0`), and Windows `KEYEVENTF_SCANCODE` injection for DirectInput/RawInput titles.
3. **CI/CD & Reproducible QA Evidence**: QA teams need deterministic regression suites (`zeroframe suite`), automatic crash/freeze detection, standalone HTML visual timelines with embedded keyframes, and JUnit XML reports — none of which exist in consumer copilots like Skydive or raw CUA APIs.
4. **Open, Zero-Key & Multi-Model Freedom**: Studios in China and globally often cannot lock CI pipelines to a ChatGPT Pro desktop subscription. ZeroFrame works with **zero API key** (MCP + local Ollama + personal CLI bridges), switches across **21+ domestic & overseas VLM providers**, and supports **4 native realtime multimodal endpoints** (`zeroframe-realtime`).

### Where Computer Use (`cua-driver` / AX-First Drivers) Still Shines
- **Background Office, Browser & Electron Automation**: When automating macOS/Windows productivity apps that expose rich Accessibility trees or browser DOMs, an AX/CDP-first driver (supporting background `set_value`, `invoke_menu`, CDP `browser_click`, virtual `agent_display`, and `USER_INPUT_ACTIVE` pointer-sharing guards) can operate completely in the background without moving the user's cursor.
- ZeroFrame complements this with opt-in `inspect_ui` (`zeroframe inspect` / MCP `desktop_inspect`) when semantic UI metadata is occasionally helpful, while keeping **0 ms AX/UIA overhead** on the hot visual path.

### Where OpenAI Skydive Shines
- **Interactive Consumer Voice + Screen Co-Piloting**: For ChatGPT Pro / Business Premium users who want conversational voice guidance, live click-through drawing annotations on their desktop, and instant human takeover (`Esc`×2) without writing scripts or configuring providers, Skydive offers a turnkey consumer UX.
- However, because Skydive is closed-source, subscription-locked, and offers no CLI, MCP Server, deterministic DSL, game input primitives, or CI reporting, it cannot serve as an automated game QA engine or pluggable multi-model tool.

---

## 4. Quick Decision Guide

| Use Case | Best Choice |
|---|---|
| **Black-box game QA & CI regression** (Unity/Unreal/Godot/native GPU, crash/freeze checks, HTML/JUnit reports) | **ZeroFrame** |
| **Ultra-low-latency MCP visual eyes & hands** for Claude Code / Codex / Cursor / custom agents (zero API key) | **ZeroFrame** (`zeroframe mcp`) |
| **Multi-provider / domestic China VLMs / local Ollama / open Realtime WebSocket** automation | **ZeroFrame** (`run` / `realtime`) |
| **Background office & browser DOM form-filling** without moving the user's mouse | **AX/CDP-first Computer Use driver** (`cua-driver` / Playwright) |
| **Conversational personal desktop assistant** with live voice + screen annotations (ChatGPT Pro user) | **OpenAI Skydive** |
