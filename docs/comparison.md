# ZeroFrame vs Computer Use vs OpenAI Skydive

This document provides an objective, clean-room engineering comparison focused on the three dimensions that matter most for production **black-box game QA** and **desktop automation** — **Efficiency (效率)**, **Stability (稳定性)**, and **Token Consumption (Token 消耗)** — plus the **Plain-Text / Markdown Black-Box QA Workflow** versus voice-first copilots.

Systems compared:
1. **ZeroFrame (`v0.1.2`)** (`fpgames/zeroframe`, dual-licensed `MIT OR Apache-2.0`, ~5.9 MB single Rust binary) — an open-source, millisecond-latency engine built for **black-box game QA** (plain-text/Markdown + YAML suites) and **ultra-fast desktop control**.
2. **Computer Use** — covering both the **classic discrete HTTP Computer Use loop** (Anthropic Computer Use / OpenAI HTTP CUA 1-action-per-turn JSON tool calling) and modern **AX/CDP-first local drivers** (benchmarked live on the same machine using `cua-driver 0.73.7`).
3. **OpenAI Skydive** (launched publicly on macOS 2026-12-14 and Windows 2026-12-18 inside the ChatGPT desktop app) — OpenAI's closed-source real-time voice + video desktop copilot.

> **Clean-Room Note**: All statements about OpenAI Skydive strictly reflect publicly announced product capabilities and observable product characteristics as of December 2026. Proprietary internal parameters of Skydive (internal frame rate, input timing, and internal continuous-video token billing) are explicitly marked as *closed / undisclosed*.

---

## 1. Executive Summary Matrix

| Dimension | **ZeroFrame (`v0.1.2`)** | **Computer Use** (Classic HTTP CUA / `cua-driver`) | **OpenAI Skydive** (ChatGPT Desktop) |
|---|---|---|---|
| **Primary Positioning** | **Black-box Game QA** (plain-text/Markdown & YAML suites) + ultra-fast desktop control + MCP server | General office/browser desktop automation (HTTP screenshot loop or AX/CDP driver) | Interactive personal & office desktop copilot (real-time voice + screen) |
| **Test Case Input Style** | **Plain-text / Markdown (`.md`/`.txt`/inline `--text`)**, **YAML suites**, **deterministic DSL**, **CLI prompt**, **MCP**, **Realtime WS** | Programmatic API prompts or recorded step scripts (`cua-driver`) | **Voice-first / live chat** interactive control (no batch `.md`/`.txt` QA case runner) |
| **Warm Frame Capture (Same Machine)** | **1.45 ms** p50 (`1000×600` game canvas MCP)<br>**2.24 ms** p50 (`1252×938` full display)<br>**3.36 ms** p50 (`1324×940` Safari MCP) | `cua-driver 0.73.7` (warm daemon): **73.88 ms** p50 (`1324×940` Safari PNG + AX)<br>Classic HTTP CUA: **300–500+ ms** capture + multi-second HTTP turn | Continuous native H.264 real-time video + audio stream (internal frame latency closed/undisclosed; publicly reported OSWorld 2.1 ~2 min vs ~11 min discrete polling) |
| **10-Round Live Pure-Canvas Stability** | **10/10 (100%)** pass · **`0.0 px`** click error (all 10 rounds) · **10/10** sprint chord (`294.6 ± 9.9 ms`) · **10/10** exact 3D `aim` · **10/10** CJK · **47 ms** wall-time spread | AX-first drivers are **blind** on pure GPU canvases (0 AX nodes) and lack timed chord `hold` / 3D `aim` / Windows `KEYEVENTF_SCANCODE`; classic CUA suffers per-turn drift & hardcoded sleep flakes | No batch repeatability mode, no programmatic coordinates/ScanCode/3D `aim`, and voice instructions are non-deterministic for QA regression |
| **Token Cost (9-Action Game Case)** | **0 tokens** (deterministic DSL CI replay)<br>**4,433 tokens** measured (AI Markdown case, 3 turns, `42.4 KB` JPEG)<br>**~3,550 tokens** (`zeroframe-realtime`, 1× system prompt) | **~31,000–48,500 tokens** (classic 1-action-per-turn HTTP CUA, 9–10 turns, **7×–11× higher**)<br>`cua-driver` AX tree adds `~2,800–3,500` text tokens/turn on desktop apps (`10.5 KB` measured on Safari) | **Closed / undisclosed** continuous H.264 + audio token budget; bundled under ChatGPT Pro / Business Premium quota (no per-case token report, no 0-token replay) |
| **Game-Native Input & Anomaly Detection** | **`hold w+shift 1500`**, **`aim dx dy steps`**, **Windows `KEYEVENTF_SCANCODE`**, **macOS `localEventsSuppressionInterval = 0.0`**, **PID crash (48 ms)** & **cursor-aware `GameFreeze`** | Standard click/type/hotkey only; no timed chord hold, 3D relative `aim`, ScanCode, or built-in crash/freeze detection | Native desktop input + click-through annotations (internals closed/undisclosed); no programmable game input primitives or crash/freeze QA assertions |
| **CI Reports & Token Visibility** | Built-in `TokenUsage` accounting + single-file **HTML visual timeline** (embedded keyframes + token KPIs) + **JUnit XML** + `trace.jsonl` | No built-in QA suite runner, token KPI timeline, or JUnit XML | None (consumer desktop app; no CLI, no headless CI, no reports) |
| **Auth, MCP & Model Ecosystem** | **Open-source (`MIT OR Apache-2.0`)**, **Zero-API-key** (12-tool MCP + `claude`/`codex`/`gemini` CLI + Ollama) + **21+ CN & global APIs** + **4 open Realtime endpoints** | Cloud CUA bound to single-vendor API keys; `cua-driver` provides local MCP | **Closed-source**, strictly bound to ChatGPT Desktop + ChatGPT Pro / Business Premium; **no MCP**, no BYO key, no domestic/local models |

---

## 2. Efficiency Comparison (效率对比)

All local measurements below were collected live on the **same Apple Silicon macOS machine** (`target/release/zeroframe` 5.9 MB single binary vs `cua-driver 0.73.7` warm daemon), using:
1. A **live Safari window (`1324×940`)** for exact apples-to-apples window observation; and
2. A **native macOS pure-Canvas game harness (`1000×600`, borderless `NSWindow`, 0 AX child buttons)** matching Unity/Unreal/Godot/Metal game windows, with ground-truth telemetry recorded inside the game process.

### 2.1 Same-Machine Per-Observation Latency & Wire Payload

| Metric | **ZeroFrame (Persistent Hot Stream)** | **`cua-driver 0.73.7` (Warm Daemon)** | **Classic HTTP Computer Use** | **Advantage** |
|---|---:|---:|---:|---|
| Safari (`1324×940`) warm observe **p50** | **3.36 ms** (min **2.69 ms**) | **73.88 ms** (min 69.73, max 90.25 ms) | 300–500+ ms (per-turn capture + encode) | **22.0× faster** than `cua-driver` |
| Pure-Canvas Game (`1000×600`) warm MCP `desktop_observe` **p50** | **1.45–3.09 ms** *(1.45 ms blank / 3.09 ms rich HUD; `180.6 KB`)* | **72.89 ms** *(min 66.86, max 146.76 ms; **`1,030.3 KB`** PNG+AX on exact same game window)* | 300–500+ ms | **23.6×–51.0× faster**, **5.7× smaller** |
| Full display (`1252×938`) `zeroframe bench` **p50** | **2.24 ms** (p95 **2.59 ms**, cold 145.9 ms) | N/A | 300–500+ ms | Sub-3 ms hot frame grab |
| Encoded image + metadata payload (Safari `1324×940`) | **~86 KB** (28px-aligned `1280×908` JPEG) | **~398 KB** (`1324×940` PNG + 54-node AX JSON) | ~300–600 KB PNG/Base64 | **4.6× smaller** wire payload |
| Pure-Canvas Game (`1000×600`) JPEG per turn (measured live) | **14.1 KB / turn** (`42.4 KB` across 3 turns) | ~200–350 KB PNG | ~250–500 KB PNG | **15×–30× smaller** upload |
| Visual change / dirty-rect diff (`256×160` BT.601 Luma) | **12.40 µs / frame** | Not built-in (AX revision only — blind on games) | Not built-in | Instant adaptive `wait_change` / `wait_stable` |
| Streaming DSL parser overhead | **0.20 µs / action** (executes on `\n`) | Waits for complete JSON payload | Waits for complete JSON tool call | **Overlaps execution with token generation** |
| On-demand AX inspect (`inspect_ui`) | **0 ms** during game frames (59.18 ms when opted in) | **38.76 ms** p50 (runs on every observation) | N/A | Zero AX tax on GPU games |

### 2.2 End-to-End 9-Action Gameplay Loop Wall-Clock Breakdown

Consider a standard black-box game test case: *Click PLAY → wait out 250 ms animated loading bar → sprint chord `hold w+shift 300` → 3D camera `aim 120 -30 8` → `press space` jump → `type "Hero_测试01"` → checkpoint & verify*.

| Execution Mode | LLM Turns | Capture + Encode Overhead | Wait / Loading Handling | Typical End-to-End Wall Time |
|---|---:|---:|---|---|
| **ZeroFrame Deterministic DSL (`zeroframe suite`)** | **0** | **~15 ms** (after 1× cold stream) | Adaptive `wait_change` + `wait_stable` (0 wasted sleep) | **1.13 s** *(measured 10-round live p50, incl. cold SCStream + HTML/JUnit)* |
| **ZeroFrame AI Markdown Case (`zeroframe suite cases.md`)** | **3** | **~4.5 ms** warm (`42.4 KB` total JPEG) | Streaming line-by-line + `WaitBudget` RTT deduction + `wait_change`/`wait_stable` | **1.50 s** *(live loopback SSE)* / **~4–9 s** *(with cloud VLM TTFT)* |
| **ZeroFrame Realtime (`zeroframe realtime`)** | **3** | **~4.5 ms** warm (persistent WS) | Persistent multimodal WebSocket + streaming DSL + `WaitBudget` | **~2.5–5 s** *(realtime cloud endpoint)* |
| **OpenAI Skydive (ChatGPT Desktop)** | Continuous stream | Native H.264 stream (closed/undisclosed) | Continuous streaming (publicly reported OSWorld 2.1: ~2 min vs ~11 min discrete CUA) | Fast for interactive office tasks; **cannot run automated batch game QA suites** |
| **Classic Discrete HTTP Computer Use** | **9–11** | **3,000–5,500 ms** (9–11× full screenshots) | Hardcoded `sleep` or extra screenshot poll turns | **~25–60+ s** *(9–11× full HTTP round-trips + full JSON completion)* |

### 2.3 Live Head-to-Head on Identical 3-Case Game Suite: ZeroFrame vs AX-First CUA MCP Driver (`cua-driver 0.73.7`)

Running the exact same **3-case pure-Canvas game QA suite (`examples/game-qa-cases.md`, `1000×600`, 0 AX buttons)** directly through an agent session using `cua-driver 0.73.7` MCP tools vs ZeroFrame revealed concrete architectural gaps:

| Dimension | **ZeroFrame (`v0.1.2`)** | **AX-First CUA MCP Session (`cua-driver 0.73.7`)** |
|---|---|---|
| **Same-window warm capture p50 & payload** | **3.09 ms** p50 · **180.6 KB** JPEG | **72.89 ms** p50 (**23.6× slower**) · **1,030.3 KB** PNG+AX (**5.7× larger**) |
| **Tool schema token overhead** | **~440 tokens** (built-in DSL prompt) / **~880 tokens** (12-tool MCP) | **~17,500+ tokens** (`70,264 B` across 25 MCP tool schemas) — **20×–40× larger** |
| **Case 1: Title → PLAY → Loading Bar → Lobby** | **100% pass** (`wait_change` + `wait_stable` auto-settles loading bar) | Click hit (`0 px`), but `ui_tree_revision` stayed unchanged (`effect: unverifiable`); no built-in visual loading settle |
| **Case 2: `hold w+shift 1500` Sprint + 3D `aim` + Jump** | **100% pass** (`sprint_ms = 1,475–1,497 ms`, `yaw = 50°–150°`, `jump = 1`) | **Failed spec**: `press_key(w+shift)` only tapped **`12 ms`** (no timed key-hold tool); **`yaw = 0°`** (no relative 3D `aim` tool; `drag` inside `run_steps` aborted with `USER_INPUT_ACTIVE` right after its own `press_key`) |
| **Case 3: Open Shop → Verify Prices → ESC Return** | **100% pass** (`3.6–6.9 s` + HTML/JUnit/Token report) | Background `click` + `press_key(escape)` succeeded on native AppKit without moving user cursor (genuine office-app strength), but required extra screenshot read round-trips and had no QA report/freeze check |
| **Total 3-case token cost (AI session)** | **13.3k–13.5k tokens** (`qwen3.6-flash` `11.58 s` / `gemini-2.5-flash` `22.26 s`) · **0 tokens** (DSL) | **~80k–160k+ cumulative context tokens** (70 KB tool schemas + growing multi-turn history + extra file-read turns for PNGs) — **6×–12× higher** |

---

## 3. Stability & Repeatability Comparison (稳定性对比)

For game QA, a tool that works "once in a demo" is useless if CI tests flake on round 4. We ran **10 consecutive live rounds** of the complete gameplay loop against the real native macOS pure-Canvas window (`1000×600`, 0 AX buttons, real `ScreenCaptureKit` + real `CoreGraphics` HID injection), plus a live AI-driven Markdown black-box case run and real OS anomaly injections.

### 3.1 10-Round Live Native Pure-Canvas Stability Benchmark (Measured)

| Verification Metric | Target / Ground Truth | **10-Round Measured Result** | Stability Rate |
|---|---|---|---:|
| Suite pass rate (`zeroframe suite`) | `passed == true` | **10 / 10 passed** | **100%** |
| Normalized click precision (`click 500 500` → PLAY center `(500, 300)`) | `err <= 1.0 px` | **`0.0 px` min / `0.0 px` median / `0.0 px` max** (`(500, 300)` all 10 rounds) | **100%** |
| Adaptive loading transition (`wait_change` + `wait_stable` across 250 ms animation) | Settle into `scene = 2` (Arena) | **10 / 10 settled cleanly** (zero hardcoded sleep) | **100%** |
| Modifier-first timed sprint chord (`hold w+shift 300`) | `w_had_shift == true`, duration ≈ `300 ms` | **10 / 10 `w_had_shift = true`**; Cocoa hold **`294.6 ms` mean** (`272.6–307.0 ms`, **stdev `9.9 ms`**, 3.3% CV) | **100%** |
| 3D relative camera aiming (`aim 120 -30 8`) | Exact cumulative `yaw = 120, pitch = -30` | **10 / 10 exact `yaw = 120, pitch = -30`** *(0 px drift even as macOS AppKit coalesces rapid `mouseMoved` packets from 8 steps into 6–7 callbacks)* | **100%** |
| Action key tap (`press space`) | `jump_count == 1` | **10 / 10 exact `jump_count = 1`** | **100%** |
| High-speed Unicode + CJK typing (`type "Hero_测试01"` @ `250 µs`) | Exact `"Hero_测试01"` | **10 / 10 exact `"Hero_测试01"`** (0 dropped characters) | **100%** |
| End-to-end engine latency stability (incl. cold SCStream + HTML + JUnit) | Tight jitter | **`1,128 ms` p50** (`min 1,115 ms`, `p95 1,145 ms`, `max 1,162 ms` — **47 ms total spread**) | **4.2% spread** |
| Real OS `GameFreeze` detection (frozen canvas while cursor clicks multiple points) | Auto-fail with `GameFreeze` | **Detected & auto-failed cleanly** (cursor-only footprint `<= 32` cells ignored) | **Verified** |
| Real OS `ProcessExited` crash detection (`_exit(1)` mid-suite) | Auto-fail with `ProcessExited` | **Detected & auto-failed in `48 ms`** | **Verified** |

### 3.2 Why Stability Diverges Across Architectures (Failure-Mode Matrix)

| Common Black-Box Game QA Failure Mode | **ZeroFrame** | **Classic Computer Use / Generic Drivers** | **OpenAI Skydive** |
|---|---|---|---|
| **Coordinate drift on Retina / High-DPI / resized windows** | **Eliminated**: window-scoped `0..1000` normalization + 28px patch-aligned image downscaling (`<= 1568` patches) | Frequent offset drift across Retina 2x / Windows 150% DPI or arbitrary screenshot scaling | Desktop-wide visual grounding (no window-locked `0..1000` contract) |
| **macOS 250 ms post-warp input drop** | **Eliminated**: `CGEventSourceSetLocalEventsSuppressionInterval(src, 0.0)` around every warp | Generic `CGWarpMouseCursorPosition` triggers macOS's default 250 ms event suppression stall | Internal input pipeline closed/undisclosed |
| **DirectInput / Unity / Unreal ignoring virtual key codes (Windows)** | **Eliminated**: hardware `KEYEVENTF_SCANCODE` (`MapVirtualKeyW`) + `PerMonitorAwareV2` | Many Python/JS drivers send virtual keycodes (`wVk`) only, silently ignored by raw-input games | Office-oriented desktop input (no programmable ScanCode API) |
| **Loading screens & variable frame-time animations flaking tests** | **Eliminated**: `256×160` Luma `wait_change` / `wait_stable` adapts automatically to real GPU frame changes | Hardcoded `sleep(3)` flakes under CI load or wastes minutes padding worst-case waits | Interactive human pacing (not designed for deterministic CI retries/assertions) |
| **Silent game hang / soft-lock or background crash** | **Caught automatically**: PID liveness polling (`48 ms`) + cursor-aware consecutive zero-diff `GameFreeze` detector | Test keeps clicking dead/frozen screen until generic timeout | No process crash monitor or freeze detector |
| **Ambiguous test specification & non-reproducible voice instructions** | **Eliminated**: version-controlled plain-text/Markdown cases (`.md`/`.txt`) + YAML assertions + deterministic DSL replay | Ad-hoc prompt strings; no built-in Markdown/YAML suite contract | Voice-first interactive sessions cannot be checked into Git or re-run identically in CI |

---

## 4. Token Consumption & Bandwidth Comparison (Token 与流量消耗对比)

Token consumption directly determines whether AI-driven black-box game QA is affordable at CI scale (e.g., 50 test cases × 10 daily builds = 500 runs/day).

### 4.1 Live Measured Token Usage: Markdown Black-Box Case on Native Pure-Canvas (`1000×600`)

Running a real Chinese natural-language Markdown test case (`live-cases.md`, 4 natural-language steps + expected outcome) via `zeroframe suite` against the **live native macOS pure-Canvas window** produced **100% verified OS ground truth** (`play_err_px = 0.0`, `scene = 2`, `w_had_shift = true`, `w_hold_ms = 304.0 ms`, `aim_yaw = 120`, `aim_pitch = -30`, `jump_count = 1`, `typed_text = "Hero_测试01"`) with the following **exact measured `TokenUsage`**:

| Turn | HTTP Request Bytes | System Prompt | User Prompt + History | 28px-Aligned JPEG | Vision Tokens (`36×22`) | DSL Output Tokens | Actions Executed in Turn |
|---|---:|---:|---:|---:|---:|---:|---|
| Turn 1 | 21,314 B | 1,760 chars | 630 chars | 13,755 B | 792 | 13 | `click 500 500` + `wait_change` + `wait_stable` |
| Turn 2 | 21,114 B | 1,760 chars | 662 chars | 13,578 B | 792 | 16 | `hold w+shift 300` + `aim 120 -30 8` + `press space` + `type "Hero_测试01"` |
| Turn 3 | 24,480 B | 1,760 chars | 730 chars | 16,044 B | 792 | 17 | `checkpoint "md_arena_ok"` + `done "..."` |
| **Total** | **66,908 B (~65.3 KB)** | — | **2,011 text tokens** | **43,371 B (42.4 KB)** | **2,376 image tokens** | **46 output tokens** | **9 actions in 3 turns (`4,433` total tokens)** |

### 4.2 Side-by-Side Token Consumption Across Paradigms (Same 9-Action Game QA Case)

| System / Mode | Turns | Input Text Tokens | Input Image Tokens | Output Tokens | **Total Tokens / Case** | Relative Cost vs ZeroFrame AI | Total Image Upload |
|---|---:|---:|---:|---:|---:|---:|---:|
| **ZeroFrame DSL CI Replay (`suite` `.yaml` / ```` ```dsl ````)** | **0** | **0** | **0** | **0** | **0** | **0× (Free)** | **0 KB** |
| **ZeroFrame Realtime (`zeroframe realtime`)** *(1000×600)* | 3 | ~1,130 *(system sent 1×)* | 2,376 | 46 | **~3,552** | **0.80×** | ~42 KB |
| **ZeroFrame AI Markdown Case (`zeroframe suite cases.md`)** *(measured `1000×600`)* | **3** | **2,011** *(0 AX tokens)* | **2,376** | **46** | **4,433** | **1.0× (Baseline)** | **42.4 KB** |
| **ZeroFrame AI Markdown Case** *(scaled to `1280×720` HD)* | 3 | ~2,011 | 3,588 (`46×26×3`) | 46 | **~5,645** | **1.27×** | ~90–150 KB |
| **`cua-driver` + LLM (Batched `run_steps`, 3–4 turns)** | 3–4 | ~3,500–12,000 *(+2.8k–3.5k/turn if AX non-empty; measured `10,497 B` on Safari)* | ~4,000–6,400 *(full PNG)* | ~400–800 *(JSON)* | **~8,000–19,000** | **1.8×–4.3×** | ~1.0–1.6 MB |
| **Classic Discrete HTTP Computer Use (1-action-per-turn JSON)** | **9–10** | **~20,000–30,000** *(tool schemas + growing turn history)* | **~10,000–16,000** *(9–10 full screenshots)* | **~1,200–2,500** *(JSON tool calls + rationale)* | **~31,200–48,500** | **7.0×–10.9×** | **~3.0–5.0 MB** |
| **Classic HTTP CUA with Chain-of-Thought Thinking Enabled** | 9–10 | ~20,000–30,000 | ~10,000–16,000 | ~6,000–18,000 *(+500–1,500 thinking/turn)* | **~36,000–64,000** | **8.1×–14.4×** | ~3.0–5.0 MB |
| **OpenAI Skydive** | Continuous stream | *Closed / undisclosed* | *Closed / undisclosed* (H.264 stream) | *Closed / undisclosed* | *Bundled in Pro / Business Premium subscription* | Fixed seat fee; **unsuitable for headless CI** | Continuous video stream |

### 4.3 Six Engineering Choices That Cut ZeroFrame's Token Bill by 7×–11×

1. **Multi-Action Plain-Text DSL Batching**: Instead of burning a full screenshot + HTTP round-trip for every single click or keypress, ZeroFrame outputs 3–6 action lines per turn, collapsing a 9–10 action gameplay flow into **3 turns**.
2. **Ultra-Compact Plain-Text Output (`46` tokens total vs `1,200–2,500`)**: A line like `hold w+shift 300` costs **~4 tokens** instead of ~80–150 tokens of nested JSON tool-call boilerplate (`{"type":"tool_use","name":"computer","input":{"action":"key_hold",...}}`).
3. **28 px Patch-Aligned Downscaling (`<= 1568` patches)**: Avoids sending oversized Retina 4K PNGs while matching modern VLM vision patch grids (Qwen-VL / Doubao / Gemini / GPT-4o) with zero coordinate interpolation error.
4. **Zero AX-Tree Token Bloat on GPU Games**: AX-first drivers serialize massive accessibility trees on every turn (`10,497 bytes` ≈ 2,800–3,500 text tokens/turn measured on Safari). ZeroFrame keeps `inspect_ui` strictly opt-in — **0 AX tokens** on regular game turns.
5. **Thinking-Token Suppression Across Vendors**: Automatically disables hidden chain-of-thought reasoning tokens on **Alibaba Bailian / Qwen (`enable_thinking: false`)**, **Volcengine Ark / Doubao (`thinking: {"type": "disabled"}`)**, and **Google Gemini Flash (`reasoning_effort: "none"`)**, cutting per-turn TTFT by 28%–34% and eliminating 500–2,000 hidden reasoning tokens per turn.
6. **Zero-Token Deterministic Replay + Hybrid Suites**: Once an AI plain-text test case verifies a feature or discovers coordinates, teams can freeze stable smoke paths into fenced ```` ```dsl ```` blocks inside the **same `.md` or `.yaml` suite** to run nightly CI regression at **0 LLM tokens**, reserving AI tokens only for dynamic/exploratory cases.

### 4.4 Live Multi-Model Real Cloud & Subscription Evaluation (9 Models, Same Pure-Canvas Game)

To verify real-world cloud accuracy, speed, and token usage end-to-end (zero mocks, zero hardcoded coordinates), we ran the exact same **3-case Chinese natural-language Markdown suite (`examples/game-qa-cases.md`)** against a live native macOS pure-Canvas game window (`1000×600`, 0 AX buttons) across **9 real models** spanning Alibaba Bailian Token Plan, Volcengine Ark (Doubao), Google Gemini, and zero-key ChatGPT Subscription (`codex-cli`):

| Model / Provider | Auth Mode | Game Ground-Truth Verified | PLAY Click Error | 3-Case Wall Time | Avg Tokens / Case | `WaitBudget` Saved |
|---|---|---|---:|---:|---:|---:|
| **`qwen:qwen3.6-flash`** *(Bailian Token Plan)* | `DASHSCOPE_API_KEY` (`sk-sp-`) | **✅ 100%** *(3/3 1st try)* | `2.0 px` | **`11.58 s`** (`3.86 s`/case) | **4,476** (9 turns) | `997 ms` |
| **`qwen:deepseek-v4.1-flash-1214`** *(Bailian Token Plan)* | `DASHSCOPE_API_KEY` (`sk-sp-`) | **✅ 100%** *(3/3 1st try)* | `5.0 px` | **`13.09 s`** (`4.36 s`/case) | **4,514** (9 turns) | `1,400 ms` |
| **`qwen:qwen3.8-flash`** *(Bailian Token Plan)* | `DASHSCOPE_API_KEY` (`sk-sp-`) | **✅ 100%** *(3/3 1st try)* | `1.4 px` | **`13.90 s`** (`4.63 s`/case) | **4,481** (9 turns) | `600 ms` |
| **`gemini:gemini-2.5-flash`** | `GEMINI_API_KEY` | **✅ 100%** *(3/3 1st try)* | **`0.2 px`** | **`22.26 s`** (`7.42 s`/case) | **4,437** (9 turns) | `500 ms` |
| **`doubao:doubao-seed-2-2-turbo-261215`** | `ARK_API_KEY` | **✅ 100%** *(3/3 1st try)* | **`0.2 px`** | `38.31 s` (`12.77 s`/case) | **4,455** (9 turns) | `1,000 ms` |
| **`qwen:qwen4-max`** *(Bailian Token Plan)* | `DASHSCOPE_API_KEY` (`sk-sp-`) | **✅ 100%** *(3/3 1st try)* | **`0.2 px`** | `33.69 s` (`11.23 s`/case) | 5,116 (10 turns) | `500 ms` |
| **`gemini:gemini-3.5-flash`** | `GEMINI_API_KEY` | **✅ 100%** *(Case 3 retried 1×)* | `1.4 px` | `40.45 s` (`13.48 s`/case) | 4,483 (9 turns) | `0 ms` |
| **`gemini:gemini-3.5-flash-lite`** | `GEMINI_API_KEY` | ⚠️ **Partial** *(missed Case 3 ESC close)* | `2.0 px` | `22.01 s` (`7.34 s`/case) | **3,954** (8 turns) | `0 ms` |
| **`codex-cli:default`** *(ChatGPT Subscription)* | **Zero API Key** | **✅ 100%** *(3/3 1st try)* | **`0.4 px`** | `105.66 s` *(CLI spawn overhead)* | 5,460 (**$0 API fee**) | `0 ms` |

Key takeaways from real cloud runs:
- **Fastest overall**: **`qwen3.6-flash`** (`11.58 s` total for all 3 cases including 1.5 s real sprint + loading animation!) and **`qwen3.8-flash`** (`13.90 s`, `1.4 px` accuracy) via Bailian Token Plan (`sk-sp-` auto-routed by ZeroFrame).
- **Highest coordinate precision**: **`qwen4-max`**, **`gemini-2.5-flash`**, and **`doubao-seed-2-2-turbo-261215`** all tied at **`0.2 px`** from exact button center on a pure 0-AX canvas.
- **Zero-API-key subscription viability**: **`codex-cli:default`** achieved **100% first-try pass rate (`0.4 px` error)** using only a ChatGPT subscription with `$0` API spend.

### 4.5 Controlled 4×2 Matrix: Same Providers on ZeroFrame vs `cua-driver 0.73.7` Tool-Calling Harness

To isolate engine & protocol impact from model quality, we ran the **exact same 4 real cloud models** (with identical thinking-disabled flags) on the **exact same 3-case pure-Canvas game suite (`examples/game-qa-cases.md`, `1000×600`, 0 AX buttons)** through **ZeroFrame** vs a persistent-session **`cua-driver 0.73.7` tool-calling agent harness** (even giving CUA a compact 7-tool schema instead of its full 70 KB 25-tool schema, with zero driver errors):

| Provider / Model | Harness | Cases Passed & Ground Truth | PLAY Err | 3-Case Wall Time | Turns | Total Tokens *(CUA = server billing)* | Image Upload |
|---|---|---|---:|---:|---:|---:|---:|
| **`qwen3.6-flash`** *(Bailian)* | **ZeroFrame** | **✅ 3/3 (100% GT)** | **`2.0 px`** | **`11.58 s`** | **9** | **`13,429`** | **`469 KB`** |
| **`qwen3.6-flash`** *(Bailian)* | CUA (`cua-driver`) | ❌ 2/3 *(Case 2 fail: `sprint=22ms`, `yaw=0°`)* | `20.0 px` | `53.45 s` *(4.6× slower)* | 18 | `64,081` *(**4.8× more**)* | `5.77 MB` *(12.3×)* |
| **`qwen3.8-flash`** *(Bailian)* | **ZeroFrame** | **✅ 3/3 (100% GT)** | **`1.4 px`** | **`13.90 s`** | **9** | **`13,443`** | **`472 KB`** |
| **`qwen3.8-flash`** *(Bailian)* | CUA (`cua-driver`) | ❌ 1/3 *(Case 2 fail: `sprint=59ms`, `yaw=0°`; Case 3 timeout)* | `2.0 px` | `49.63 s` *(3.6× slower)* | 20 | `76,008` *(**5.7× more**)* | `6.88 MB` *(14.6×)* |
| **`gemini-2.5-flash`** *(Google)* | **ZeroFrame** | **✅ 3/3 (100% GT)** | **`0.2 px`** | **`22.26 s`** | **9** | **`13,312`** | **`471 KB`** |
| **`gemini-2.5-flash`** *(Google)* | CUA (`cua-driver`) | ❌ 0/3 *(`play_clicks=0`: model outputs `0..1000` norm coords into `600px` pixel space)* | miss | `77.24 s` *(3.5× slower)* | 24 | `82,950` *(**6.2× more**)* | `4.83 MB` *(10.3×)* |
| **`doubao-seed-2-2-turbo-261215`** *(Ark)* | **ZeroFrame** | **✅ 3/3 (100% GT)** | **`0.2 px`** | **`38.31 s`** | **9** | **`13,366`** | **`481 KB`** |
| **`doubao-seed-2-2-turbo-261215`** *(Ark)* | CUA (`cua-driver`) | ❌ 2/3 *(Case 2 fail: `sprint=45ms`, `yaw=0°`, `jump=0`)* | `4.0 px` | `64.57 s` *(1.7× slower)* | 18 | `82,322` *(**6.2× more**)* | `5.77 MB` *(12.0×)* |

Key scientific findings from the 4×2 controlled matrix:
1. **100% vs 0% full-suite game completion**: All 4 providers passed **3/3 cases (100% ground truth)** on ZeroFrame, whereas **0/4 providers** could complete Case 2 on `cua-driver` (`sprint_ms = 0–59 ms` vs 1,500 ms target; `yaw_deg = 0°` on all 4 models due to missing timed `hold` and 3D relative `aim` primitives).
2. **Coordinate-space mismatch exposed live**: `gemini-2.5-flash` achieved **`0.2 px`** accuracy on ZeroFrame (`NORM1000`) yet **0/3** on `cua-driver`'s raw `1000×600` pixel coordinates because Gemini natively grounds in `0..1000` space.
3. **4.8×–6.2× fewer tokens & 10×–15× less image traffic** (even before adding a host agent's full 70 KB 25-tool CUA MCP schema, which pushes real session token consumption to **8×–13×** higher than ZeroFrame).

---

## 5. Plain-Text / Markdown Black-Box QA Workflow vs Voice Copilot

OpenAI Skydive is designed around **live human voice + screen co-piloting** — great when a person sits at their desk talking to ChatGPT, but impractical for real QA engineering where teams maintain dozens or hundreds of **written black-box test cases** in Git, Jira, or TestRail and run them automatically against target game windows.

ZeroFrame directly supports **written plain-text / Markdown black-box test cases** out of the box (no raw coordinates required — AI reads the steps and expected outcomes, looks at the target game window, and drives it automatically):

```markdown
# 游戏黑盒测试用例集 (examples/game-qa-cases.md)
窗口: MyGame
重试: 1
最大步数: 15

## 用例1：标题画面进入游戏大厅
1. 在标题界面找到并点击「开始游戏 / PLAY」按钮
2. 等待加载进度条或过场动画完全结束
预期：画面成功进入游戏大厅，没有黑屏、闪退或报错弹窗

## 用例2：角色疾跑、3D 镜头旋转与跳跃
1. 按住 W+Shift 向前疾跑约 1.5 秒
2. 使用相对鼠标向右转动 3D 镜头观察周围场景
3. 按下空格键跳跃一次
预期：角色位置与镜头视角发生明显变化，画面流畅无冻帧
```

Run it directly from CLI, inline text, YAML (`steps:` / `expected:`), or MCP:

```bash
# 1) Directly execute a Markdown or plain-text (.md / .txt) black-box test case file
zeroframe suite examples/game-qa-cases.md --window "MyGame" --model qwen:qwen3-vl-plus --trace-dir runs/qa

# 2) Pass inline plain-text test cases directly on the CLI
zeroframe suite --window "MyGame" --model doubao:doubao-seed-2-2-turbo --text "
## 登录冒烟测试
1. 点击开始游戏按钮并等待加载完成
2. 打开商城弹窗再按 ESC 返回大厅
预期：大厅与商城正常渲染，无崩溃与冻帧
"

# 3) Or invoke via MCP from Claude Code / Cursor / Codex (tool: desktop_suite with text_cases=...)
```

Every run automatically records **`token_usage`** (`llm_turns`, `input_text_tokens`, `input_image_tokens`, `output_tokens`, `total_tokens`, `image_bytes_sent`, `wait_saved_ms`) into `suite-report.json`, renders it right in the standalone **HTML visual timeline report**, and exports **JUnit XML** for CI.

---

## 6. Architectural Deep Dive & Quick Decision Guide

### Where Each Tool Shines
- **ZeroFrame**: Built from the OS layer up for **black-box game QA**, **plain-text/Markdown + YAML test suites**, **millisecond visual control**, **zero-API-key MCP integration**, **domestic China + global + local VLM flexibility**, and **7×–11× lower token consumption** (or **0 tokens** for deterministic DSL regression).
- **AX/CDP-First Computer Use (`cua-driver` / Playwright)**: Ideal for **office, Electron, and browser DOM form-filling** where apps expose rich Accessibility trees or a DOM to act on. ZeroFrame complements this with opt-in `inspect_ui` (`zeroframe inspect` / MCP `desktop_inspect`) at **0 ms overhead** on regular GPU turns. Since `v0.1.3` ZeroFrame also operates the bound window **in the background by default** (no cursor movement, focus or foreground change; verified live on macOS and on a Windows CI desktop), so not disturbing the user is no longer a reason to pick one over the other.
- **OpenAI Skydive**: Ideal for **interactive personal voice + screen co-piloting** on macOS/Windows for ChatGPT Pro / Business Premium users who want conversational guidance and click-through desktop annotations without writing test cases or scripts.

### Quick Decision Guide

| Use Case | Best Choice |
|---|---|
| **Black-box game QA from written `.md`/`.txt`/`.yaml` test cases** (Unity/Unreal/Godot/native GPU, crash/freeze checks, HTML/JUnit/Token reports) | **ZeroFrame** (`zeroframe suite`) |
| **High-frequency CI regression with 0 token cost** & repeatable `0.0 px` precision | **ZeroFrame** (deterministic DSL / hybrid suite) |
| **Ultra-low-latency MCP visual eyes & hands** for Claude Code / Codex / Cursor / custom agents (zero API key) | **ZeroFrame** (`zeroframe mcp`) |
| **Multi-provider / domestic China VLMs (Qwen/Doubao/Zhipu/Kimi) / local Ollama / open Realtime WebSocket** | **ZeroFrame** (`run` / `suite` / `realtime`) |
| **Game QA while the user keeps working** (covered or minimized game window, no mouse / focus takeover, same-named windows never confused) | **ZeroFrame** (default background mode, `v0.1.3`+) |
| **Office & browser automation that needs the DOM or control tree** (form fields, labels, selectors) | **AX/CDP-first Computer Use driver** (`cua-driver` / Playwright) |
| **Conversational personal desktop assistant** with live voice + screen annotations (ChatGPT Pro user) | **OpenAI Skydive** |
