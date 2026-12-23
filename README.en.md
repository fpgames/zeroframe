<div align="center">

# ZeroFrame

**Millisecond Black-Box Game QA & AI Desktop Control Engine (Single Rust Binary)**

*Zero SDK integration · Zero Accessibility dependency · 2 ms hot-stream capture · Zero-API-key MCP for any AI Agent*

[![Release](https://img.shields.io/github/v/release/fpgames/zeroframe?color=22c55e)](https://github.com/fpgames/zeroframe/releases/latest)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![Platforms](https://img.shields.io/badge/platform-macOS%20%7C%20Windows-informational.svg)](#5-models-runtime-boundaries--troubleshooting)
[![MCP](https://img.shields.io/badge/MCP-stdio%20%7C%20HTTP-22c55e.svg)](#32-connect-to-any-ai-agent-mcp-zero-api-key)

**[简体中文](README.md)** · **English** · **[Live Benchmarks (vs Computer Use & Skydive)](docs/comparison.md)** · [Architecture](docs/architecture.md) · [Contributing](CONTRIBUTING.md)

</div>

---

## 1. What Is ZeroFrame? What Does It Do?

**ZeroFrame** is a ~5 MB clean-room Rust binary for **macOS** and **Windows**, built for **pure GPU canvases** (Unity, Unreal, Godot, Cocos, native games, H5 Canvas) where traditional DOM / Accessibility (AX/UIA) automation tools are blind.

Three core workflows out of the box:

1. **Ultra-Fast Visual Eyes & Game-Ready Hands for AI Agents (MCP)**: Plug into Claude Code, Codex CLI, Cursor, Windsurf, Cline, or OpenClaw with **zero extra API keys** — reuse your host agent's own model and subscription.
2. **Natural-Language Black-Box QA Suites (`zeroframe suite`)**: Write test cases in plain Markdown / text ([examples/game-qa-cases.md](examples/game-qa-cases.md)) with zero coordinates. ZeroFrame drives the game window and generates a standalone **HTML visual timeline**, **TokenUsage breakdown**, and **JUnit XML**.
3. **Zero-Token Deterministic CI Regression (`zeroframe exec` / YAML)**: Run repeatable plain-text DSL scripts (`hold w+shift 1500`, 3D relative `aim`, adaptive `wait_change` / `wait_stable`) with built-in **process crash** and **frame freeze** detection.

---

## 2. Why ZeroFrame Over Computer Use?

Measured live on the **same Apple Silicon machine**, **same pure-Canvas 0-AX game window (`1000×600`)**, and **same 3-case suite** ([examples/game-qa-cases.md](examples/game-qa-cases.md)) across 4 real cloud VLMs on **ZeroFrame** vs **Computer Use (`cua-driver 0.73.7`)** (full data in [docs/comparison.md](docs/comparison.md)):

| Dimension | **ZeroFrame** | **Computer Use (`cua-driver` / Classic HTTP CUA)** | Difference |
|---|---|---|---|
| **Warm Frame Capture (p50)** | **`1.45–3.09 ms`** (persistent ScreenCaptureKit / WGC D3D11) | `72.89 ms` (`cua-driver`) / `300–500+ ms` (HTTP CUA) | **23.6×–51× faster** |
| **Per-Frame Payload** | **`~180 KB`** (28px patch-aligned JPEG, 0 AX noise) | `1,030 KB` (PNG + AX JSON) | **5.7× smaller** |
| **Tool Schema Overhead** | **`~440–880 tokens`** (12 compact MCP tools / DSL) | `~17,500+ tokens` (`70 KB` 25-tool schema) | **20×–40× lower** |
| **4-Provider Full Game Pass Rate** | **4/4 providers 100% pass** (`0.2–2.0 px` error) | **0/4 providers pass** (no timed `hold`, no 3D `aim`, coord mismatch) | **100% vs 0%** |
| **3-Case Wall Time & Tokens** | **`11.58 s` / `13.4k tokens`** (`qwen3.6-flash`); DSL replay **`0 tokens`** | `49.6–77.2 s` / `64k–83k tokens` (**8×–13×** with full session schema) | **1.7×–4.6× faster · 4.8×–13× cheaper** |
| **Game-Native Primitives & QA** | `hold w+shift 1500`, 3D relative `aim`, Windows `KEYEVENTF_SCANCODE`, macOS 0 ms warp suppression, `wait_change`/`wait_stable`, crash/freeze detection, HTML/JUnit reports | Generic click/tap/hotkey only; no timed chords, 3D aiming, ScanCodes, visual settling, or QA reports | **Purpose-built for games** |

> **When to pick which**: Black-box game QA, GPU canvases, `.md`/CI regression, or speed/token-sensitive visual control → **ZeroFrame**. Background office/browser DOM form-filling without moving the user's cursor → **AX/CDP Computer Use or Playwright**.

---

## 3. Quickstart & Agent Integration

### 3.1 Install in 30 Seconds

**Option A: Prebuilt Single Binary (Recommended — No Rust Required)**

Download from [GitHub Releases](https://github.com/fpgames/zeroframe/releases/latest):
- **Windows x64**: `zeroframe-windows-x64.zip` → `zeroframe.exe`
- **macOS arm64**: `zeroframe-macos-arm64.tar.gz` → `zeroframe`

**Option B: Build from Source (Rust 1.88+)**

```bash
git clone https://github.com/fpgames/zeroframe.git && cd zeroframe
cargo build --release -p zeroframe-cli
# Binary: ./target/release/zeroframe (Windows: .\target\release\zeroframe.exe)
```

**Verify permissions & visible windows:**

```bash
zeroframe doctor    # Check OS permissions, displays, and detected models/CLIs
zeroframe windows   # List visible windows (window_id, pid, app_name, title, bounds)
zeroframe bench     # Measure live local warm capture & luma diff latency
```

---

### 3.2 Connect to Any AI Agent (MCP, Zero API Key)

`zeroframe mcp` exposes 12 compact MCP tools. Your host agent uses **its own brain & subscription** — no ZeroFrame API key required.

#### Claude Code
```bash
claude mcp add zeroframe -- /abs/path/to/zeroframe mcp
```

#### Codex CLI
```bash
codex mcp add zeroframe -- /abs/path/to/zeroframe mcp
```
Or add to `~/.codex/config.toml`:
```toml
[mcp_servers.zeroframe]
command = "/abs/path/to/zeroframe"
args = ["mcp"]
```

#### Cursor / Windsurf / Cline / OpenClaw / Generic MCP Client
Add to your MCP config (see [examples/mcp-clients.json](examples/mcp-clients.json)):
```json
{
  "mcpServers": {
    "zeroframe": {
      "command": "/abs/path/to/zeroframe",
      "args": ["mcp"]
    }
  }
}
```
> **Windows path example**: `"command": "C:\\tools\\zeroframe\\zeroframe.exe"`.

#### Remote / Container / HTTP Agents (Streamable HTTP + Bearer Auth)
```bash
export ZEROFRAME_MCP_TOKEN="replace-with-random-secret"
zeroframe mcp --http 127.0.0.1:8766
# Endpoint: POST http://127.0.0.1:8766/mcp  Header: Authorization: Bearer <token>
```

---

### 3.3 How to Call ZeroFrame Inside Your Agent

#### For Humans: Just Prompt Naturally

Once connected, prompt Claude Code / Codex / Cursor directly:

- **Interactive QA**: *"Use zeroframe to bind `MyGame`, click PLAY into the lobby, hold W+Shift for 1.5s, pan the 3D camera right, jump, and verify nothing broke."*
- **Disambiguate duplicate windows**: *"Call `desktop_windows`, bind the second game client by its exact `window_id`, and grab a frame."*
- **Batch black-box suite**: *"Run `desktop_suite` with `examples/game-qa-cases.md` against `MyGame`, then report any failures and the HTML report path."*

#### For AI Agents: 4-Step Minimal MCP Loop

```jsonc
// 1. Discover windows & pick exact window_id (avoids duplicate-title collisions)
desktop_windows({})

// 2. Bind target persistently (all future actions map to its 0..1000 window space)
desktop_set_mode({ "window_id": 15349, "mode": "foreground" })

// 3. Grab a warm JPEG frame (< 5 ms)
desktop_observe({})

// 4. Batch multiple DSL lines in one call + auto-settle & return the updated frame
desktop_act({
  "actions": "click 500 633\nwait_change 5000\nwait_stable 2000\nhold w+shift 1500\naim 160 0 10\npress space",
  "observe_after": true
})
```

Or run an entire `.md` / `.txt` / `.yaml` QA suite in a single tool call:
```jsonc
desktop_suite({
  "suite_path": "examples/game-qa-cases.md", // or pass inline "text_cases": "## Case 1\n1. Click PLAY..."
  "window_title": "MyGame",
  "trace_dir": "runs/qa"
})
```

#### All 12 MCP Tools Reference

| Tool | Key Arguments | Purpose |
|---|---|---|
| `desktop_windows` | `{}` | List visible windows (`window_id`, `pid`, `app_name`, `title`, `bounds`) |
| `desktop_set_mode` | `window_id` / `window_title` / `mode` / `trace_dir` | Bind target window persistently, set trace folder, or switch mode (`foreground` / `dry_run` / `guide`) |
| `desktop_observe` | `window_id` / `window_title` / `inspect_ui` | Grab warm JPEG frame + dirty rect (keep `inspect_ui: false` for GPU games) |
| `desktop_act` | `actions`, `coord_space`, `observe_after` | **Core tool**: run batched DSL lines with optional `observe_after: true` settled frame |
| `desktop_wait_change` | `mode` (`change` \| `stable`), `timeout_ms` | Block on 256×160 luma diff until loading finishes or animations settle, returning the fresh frame |
| `desktop_checkpoint` | `label` | Save a labeled QA screenshot into `trace_dir` |
| `desktop_inspect` | `x`, `y` (optional) | On-demand macOS AX / Windows UIA tree query (for standard desktop apps only) |
| `desktop_suite` | `suite_path` or `text_cases`, `window_title`, `model` | Run `.md`/`.txt`/`.yaml` QA suite and emit HTML visual timeline + JUnit XML + TokenUsage |
| `desktop_run_task` | `task`, `window_title`, `model`, `max_steps` | Launch an autonomous visual test loop in the background; returns `task_id` |
| `desktop_task_status` | `task_id`, `wait_seconds` | Poll or wait for an autonomous task's status, anomalies, and `TestReport` |
| `desktop_status` | `{}` | Inspect OS permissions, active binding, and ready models (no capture) |
| `desktop_stop` | `{}` | Emergency kill-switch to halt active batches or autonomous tasks |

#### Copy-Paste Agent Rules Snippet (`CLAUDE.md` / `AGENTS.md` / Cursor Rules)

<details>
<summary>Expand: paste these 5 lines so your agent uses ZeroFrame optimally on the first try</summary>

```markdown
## ZeroFrame MCP Usage Rules
1. Always call `desktop_windows` first and bind the target via `desktop_set_mode({ "window_id": <id> })`.
2. Default coordinates are `0..1000` normalized to the bound window (`0 0` top-left, `1000 1000` bottom-right) — never convert to raw screen pixels.
3. For GPU games / canvases, keep `inspect_ui: false` and rely on `desktop_observe`.
4. Batch consecutive actions in a single `desktop_act` (`\n`-separated), use `wait_change` / `wait_stable` instead of fixed sleeps, and pass `"observe_after": true` to save round-trips.
5. Use `hold w+shift 1500` for movement/sprinting and `aim <dx> <dy> <steps>` for 3D camera rotation (never `drag` for FPS look).
```

</details>

---

### 3.4 Standalone CLI Workflows (Without an External Agent)

#### A. Plain-Text / Markdown Black-Box QA Suites

Write human-readable test cases ([examples/game-qa-cases.md](examples/game-qa-cases.md)) and run them directly:

```bash
# macOS / Linux (on Windows PowerShell: $env:DASHSCOPE_API_KEY="..."; .\zeroframe.exe ...)
export DASHSCOPE_API_KEY="sk-..."   # standard Bailian key or Token Plan sk-sp- auto-routed
zeroframe suite examples/game-qa-cases.md --window "MyGame" --model qwen:qwen3.8-flash --trace-dir runs/qa
```

Or pass inline plain-text cases via `--text`:

```bash
zeroframe suite --window "MyGame" --model gemini:gemini-2.5-flash --text "
## Shop Smoke Test
1. Click the Shop button and verify items/prices render cleanly
2. Press ESC to return to the lobby
Expected: Lobby renders with no crash or freeze
" --trace-dir runs/shop
```

Outputs in `runs/qa/suite-*/`: **`suite-report.html`** (single-file keyframe timeline + Token KPIs), **`suite-report.json`**, and **`junit.xml`**.

#### B. Zero-Token Deterministic DSL / YAML Suites (CI Regression)

```bash
zeroframe exec examples/game-smoke-test.dsl --window "MyGame" --trace-dir runs/smoke
zeroframe suite examples/game-qa-suite.yaml --window "MyGame" --trace-dir runs/ci --junit runs/junit.xml
```

#### C. Single-Goal Autonomous Run & Realtime Channels

```bash
# Autonomous run using a zero-API-key subscription CLI (codex-cli:default | claude-cli:sonnet)
zeroframe run "Complete tutorial and verify audio settings toggle" --window "MyGame" --model codex-cli:default

# Native low-latency realtime WebSocket (openai-realtime | gemini-live | doubao-realtime | qwen-realtime)
zeroframe realtime "Finish tutorial combat and return to lobby" --provider gemini-live --window "MyGame"
```

---

## 4. Action DSL Quick Reference

All absolute coordinates default to **`0..1000` window-normalized** space (independent of resolution, Retina 2×, or Windows DPI scaling):

| Command | Example | Description |
|---|---|---|
| `click` / `double` / `right` / `middle` | `click 500 620` | Mouse click (left / double / right / middle) |
| `move` | `move 300 400` | Smooth cursor move |
| `drag` | `drag 200 500 700 500 250` | Drag over duration (ms) |
| `aim` / `move_rel` | `aim 180 -20 10` | **Relative 3D mouse delta** (`dx dy steps`, no left-button hold) |
| `scroll` | `scroll down at 500 500` | Scroll wheel (`up`/`down` or integer delta) |
| `type` | `type "Hero_01"` | High-speed Unicode / CJK text input |
| `press` | `press esc`, `press ctrl+shift+r` | Key tap or chord (hardware ScanCode on Windows) |
| `hold` | `hold w+shift 1500` | **Hold key/chord for `ms`** (sprint / movement / charge) |
| `key_down` / `key_up` | `key_down w` / `key_up w` | Explicit press / release |
| `wait` | `wait 500` / `wait 0.5s` | Sleep (automatically deducts model RTT via `WaitBudget`) |
| `wait_change` | `wait_change 8000` | Block until 256×160 luma grid detects visual change |
| `wait_stable` | `wait_stable 3000` | Block until consecutive frames settle |
| `checkpoint` | `checkpoint "boss_room"` | Capture labeled QA screenshot into trace |
| `assert` / `fail` / `done` | `done "Smoke test passed"` | Record assertion or finish with pass/fail status |

---

## 5. Models, Runtime Boundaries & Troubleshooting

### 5.1 Recommended Models & Zero-Key Options

Run `zeroframe providers` to inspect all 21+ providers, or `zeroframe init` to scaffold `~/.config/zeroframe/config.toml` ([examples/config.toml](examples/config.toml)):

| Provider | Env Var / Setup | `--model` Example | Notes |
|---|---|---|---|
| **Alibaba Bailian (Fastest)** | `DASHSCOPE_API_KEY` (auto-routes `sk-` & Token Plan `sk-sp-`) | `qwen:qwen3.8-flash` / `qwen:qwen3-vl-plus` | `11.6–13.9 s` for 3 cases; auto-disables thinking |
| **Volcengine Ark / Doubao** | `ARK_API_KEY` | `doubao:doubao-seed-2-2-turbo-261215` | `0.2 px` click error; auto-disables thinking |
| **Google Gemini** | `GEMINI_API_KEY` | `gemini:gemini-2.5-flash` | `0.2 px` click error; native `0..1000` grounding |
| **Codex / Claude CLI Subscriptions** | Signed-in `codex` or `claude` CLI | `codex-cli:default` / `claude-cli:sonnet` | **$0 API spend** using your existing subscription |
| **Local Ollama** | Running local Ollama with VLM | `ollama:qwen3-vl:8b` | 100% offline / private |
| **Any OpenAI-Compatible Endpoint** | `ZEROFRAME_CUSTOM_BASE_URL` + `ZEROFRAME_CUSTOM_API_KEY` | `custom:my-vlm` | vLLM, LM Studio, or corporate proxy |

### 5.2 Focus, Background Windows & Duplicate Window Names

- **Does ZeroFrame take over the mouse/keyboard focus?**
  - **Capture / settling (`observe`, `wait_change`, `wait_stable`, `dry_run`)**: **No** — zero focus theft, cursor never moves.
  - **Input actions (`act`, `exec`, `run`, `suite`)**: **Yes**. ZeroFrame brings the target window to the foreground and injects hardware-level HID events (Windows ScanCode `SendInput` / macOS `CGEventPost`), because GPU game engines typically pause or ignore unfocused/background messages. Run automated suites on a dedicated QA machine, VM, or remote desktop session if you don't want local cursor contention.
- **Can a background target window still be tested?**
  - **Occluded behind other windows (not minimized)**: **Yes** — ScreenCaptureKit / WGC captures through occlusion, and ZeroFrame raises the window automatically before sending input.
  - **Minimized or on another virtual desktop/Space**: **No** — the OS halts frame rendering and hides it from window enumeration; restore the window first.
- **What if multiple windows share the same name?**
  - CLI `--window "<query>"` performs a case-insensitive substring match and picks the first match in window order.
  - When running multiple game instances or overlapping window titles, use MCP `desktop_windows` to inspect exact `window_id`s (Windows `HWND` / macOS `CGWindowID`) and bind with `desktop_set_mode({ "window_id": 12345 })`.

### 5.3 Common Troubleshooting

- **macOS capture denied or clicks ignored**: Grant both **Screen Recording** and **Accessibility** to your terminal (or host Agent app) under *System Settings → Privacy & Security*, then restart the app.
- **Windows game ignores keys/clicks**: If the game runs elevated (Administrator), launch PowerShell or your host Agent **As Administrator** so Windows UIPI allows `SendInput`.
- **Safe dry-run without touching input**: Pass `--dry-run` or `--mock` on the CLI, or call `desktop_set_mode({ "mode": "dry_run" })` via MCP.

---

## License

Dual-licensed under **MIT** ([LICENSE-MIT](LICENSE-MIT)) or **Apache-2.0** ([LICENSE-APACHE](LICENSE-APACHE)), at your option. 100% clean-room Rust implementation.
