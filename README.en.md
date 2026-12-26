<div align="center">

# ZeroFrame

**Millisecond Black-Box Game QA & AI Desktop Control Engine (Single Rust Binary)**

*Zero SDK integration · Zero Accessibility dependency · 2 ms hot-stream capture · Zero-API-key MCP for any AI Agent*

[![Release](https://img.shields.io/github/v/release/fpgames/zeroframe?color=22c55e)](https://github.com/fpgames/zeroframe/releases/latest)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![Platforms](https://img.shields.io/badge/platform-macOS%20%7C%20Windows-informational.svg)](#5-models-runtime-boundaries--troubleshooting)
[![MCP](https://img.shields.io/badge/MCP-stdio%20%7C%20HTTP-22c55e.svg)](#32-connect-your-ai-agents-one-command-no-api-key)

**[简体中文](README.md)** · **English** · **[Live Benchmarks (vs Computer Use & Skydive)](docs/comparison.md)** · [Architecture](docs/architecture.md) · [Contributing](CONTRIBUTING.md)

</div>

---

## 1. What Is ZeroFrame? What Does It Do?

**ZeroFrame** is a ~5 MB Rust binary for **macOS** and **Windows**, built for **pure GPU canvases** (Unity, Unreal, Godot, Cocos, native games, H5 Canvas) where traditional DOM / Accessibility (AX/UIA) automation tools are blind.

Three core workflows out of the box:

1. **Ultra-Fast Visual Eyes & Game-Ready Hands for AI Agents (MCP)**: Plug into Claude Code, Codex CLI, Cursor, Windsurf, Cline, or OpenClaw with **zero extra API keys** — reuse your host agent's own model and subscription.
2. **Natural-Language Black-Box QA Suites (`zeroframe suite`)**: Write test cases in plain Markdown / text ([examples/game-qa-cases.md](examples/game-qa-cases.md)) with zero coordinates. ZeroFrame drives the game window and generates a standalone **HTML visual timeline**, **TokenUsage breakdown**, and **JUnit XML**.
3. **Zero-Token Deterministic CI Regression (`zeroframe exec` / YAML)**: Run repeatable plain-text DSL scripts (`hold w+shift 1500`, 3D relative `aim`, adaptive `wait_change` / `wait_stable`) with built-in **process crash** and **frame freeze** detection.

**Runs in the background by default**: clicks, keys and text go only to the one bound game window — your cursor stays put, and keyboard focus and the active app don't change. Covered or minimized game windows still work, and windows that share a title never get mixed up. Some games ignore background input: once such a window has shown no reaction at all, ZeroFrame borrows the foreground for a moment and hands it straight back; add `--background` if it must never do that (see [5.2](#52-background-operation-focus--duplicate-window-names)).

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

> **When to pick which**: Black-box game QA, GPU canvases, `.md`/CI regression, or speed/token-sensitive visual control → **ZeroFrame** (works in the background first, taking your mouse and keyboard only if a game ignores that). Form automation that needs the web DOM or an office app's control tree → **Playwright or AX/CDP Computer Use**.

---

## 3. Quickstart & Agent Integration

### 3.1 Install (one command)

**Windows** (PowerShell):
```powershell
irm https://raw.githubusercontent.com/fpgames/zeroframe/main/install.ps1 | iex
```

**macOS** (Apple silicon):
```bash
curl -fsSL https://raw.githubusercontent.com/fpgames/zeroframe/main/install.sh | sh
```

Run the same command again to update. The download's checksum is verified before anything is installed. You can also download from [GitHub Releases](https://github.com/fpgames/zeroframe/releases/latest) by hand, or build from source (Rust 1.88+): `cargo build --release -p zeroframe-cli`.

### 3.2 Connect your AI agents (one command, no API key)

```bash
zeroframe setup
```

It finds the agents installed on this computer and adds ZeroFrame to them: **Claude Code, Codex, Cursor, VS Code, Windsurf, Claude Desktop, Gemini CLI, Qwen Code, OpenCode**. Restart the agent, then say "use zeroframe to list my windows and show me one".

- Only some: `zeroframe setup codex cursor`. See first which it would touch: `zeroframe setup --list`. Take it out again: `zeroframe setup --remove`.
- Only its own entry is added. The settings file as it was is kept beside it (`*.before-zeroframe`), and a file it cannot read is left alone: it tells you what to add.
- Any other agent that supports MCP takes this entry:
```json
{ "mcpServers": { "zeroframe": { "command": "/full/path/to/zeroframe", "args": ["mcp"] } } }
```

**An agent without MCP that can only run commands** works as well: have it read `zeroframe guide`, or put [skills/zeroframe](skills/zeroframe/SKILL.md) into its skills folder.

### 3.3 Without any agent, from the command line

```bash
zeroframe windows                                                   # list windows and their window_id
zeroframe observe --window-id 15349 --out shot.jpg                  # take a screenshot
zeroframe act --window-id 15349 --out after.jpg "click 500 620"     # click, then see the result
zeroframe suite cases.md --window "My App" --model codex-cli:default --trace-dir runs   # run test cases
zeroframe doctor                                                    # when something is off
```

Standard output holds JSON only. The exit code is 0 when it worked, and not 0 when an action could not be carried out or a case did not pass ("not confirmed" included); the reason is on standard error. `act -` reads several action lines from standard input.

#### Remote / Container / HTTP Agents (Streamable HTTP + Bearer Auth)
```bash
export ZEROFRAME_MCP_TOKEN="replace-with-random-secret"
zeroframe mcp --http 127.0.0.1:8766
# Endpoint: POST http://127.0.0.1:8766/mcp  Header: Authorization: Bearer <token>
```
Whoever can call it controls this computer, so an address that others can reach (such as `0.0.0.0`) needs a token, or the server does not start. On this computer only and without a token, it serves local programs but no web page open in the browser.

---

### 3.4 How to Call ZeroFrame Inside Your Agent

#### For Humans: Just Prompt Naturally

Once connected, prompt Claude Code / Codex / Cursor directly:

- **Interactive QA**: *"Use zeroframe to bind `MyGame`, click PLAY into the lobby, hold W+Shift for 1.5s, pan the 3D camera right, jump, and verify nothing broke."*
- **Disambiguate duplicate windows**: *"Call `desktop_windows`, bind the second game client by its exact `window_id`, and grab a frame."*
- **Test while you work**: *"Run `examples/game-qa-cases.md` in background mode only and tell me the results."* ("Background mode only" means your mouse is never touched; without it, a game that ignores background input gets the foreground for a moment.)
- **Batch black-box suite**: *"Run `desktop_suite` with `examples/game-qa-cases.md` against `MyGame`, then report any failures and the HTML report path."*

#### For AI Agents: 4-Step Minimal MCP Loop

```jsonc
// 1. Discover windows and take the unique window_id (titles can repeat, window_id cannot)
desktop_windows({})

// 2. Bind it: the whole session is locked to this window and its 0..1000 coordinate space.
//    `auto` by default: works in the background and leaves the user's cursor and focus alone,
//    borrowing the foreground for a moment only if the window ignores that.
//    Add "mode": "background" if the user's mouse must never be touched.
desktop_set_mode({ "window_id": 15349 })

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
| `desktop_windows` | `{}` | List windows (`window_id`, `pid`, `app_name`, `title`, `bounds`, `is_minimized`) |
| `desktop_set_mode` | `window_id` / `window_title` / `mode` / `trace_dir` | Lock onto a window, set trace folder, or switch mode (`auto` default, background first / `background` only / `foreground` / `dry_run` / `guide`) |
| `desktop_observe` | `window_id` / `window_title` / `inspect_ui` | Grab warm JPEG frame + dirty rect (keep `inspect_ui: false` for GPU games) |
| `desktop_act` | `actions`, `coord_space`, `observe_after` | **Core tool**: run batched DSL lines with optional `observe_after: true` settled frame; reports `screen_changed` (`null`: cannot be told, look at the picture) and `degraded_to_foreground` |
| `desktop_wait_change` | `mode` (`change` \| `stable`), `timeout_ms` | Block on 256×160 luma diff until loading finishes or animations settle, returning the fresh frame |
| `desktop_checkpoint` | `label` | Save a labeled QA screenshot into `trace_dir` |
| `desktop_inspect` | `x`, `y` (optional) | On-demand macOS AX / Windows UIA tree query (for standard desktop apps only) |
| `desktop_suite` | `suite_path` or `text_cases`, `window_title`, `model`, `review_model`, `review_mode`, `duplex` | Run `.md`/`.txt`/`.yaml` QA suite (auto-using `[duplex]` video streaming for AI cases when configured) and emit HTML visual timeline + JUnit XML + TokenUsage |
| `desktop_run_task` | `task`, `window_title`, `model`, `review_model`, `review_mode`, `duplex`, `max_steps` | Delegate an autonomous multi-step/game test to ZeroFrame's local loop (auto-using `[duplex]` video streaming + ClickGuard + independent review); returns `task_id` |
| `desktop_task_status` | `task_id`, `wait_seconds` | Poll or wait for an autonomous task's status, anomalies, and `TestReport` |
| `desktop_status` | `{}` | Inspect OS permissions, active binding, and ready models (no capture) |
| `desktop_stop` | `{}` | Emergency stop for what is running, what waits its turn and background tasks, without waiting for any of them (a `hold` in progress runs to its end first) |

#### Copy-Paste Agent Rules Snippet (`CLAUDE.md` / `AGENTS.md` / Cursor Rules)

<details>
<summary>Expand: paste these 6 rules so your agent uses ZeroFrame optimally on the first try</summary>

```markdown
## ZeroFrame MCP Usage Rules
1. Always call `desktop_windows` first and bind the target via `desktop_set_mode({ "window_id": <id> })`.
2. Default coordinates are `0..1000` normalized to the bound window (`0 0` top-left, `1000 1000` bottom-right) — never convert to raw screen pixels.
3. For GPU games / canvases, keep `inspect_ui: false` and rely on `desktop_observe`.
4. Batch consecutive actions in a single `desktop_act` (`\n`-separated), use `wait_change` / `wait_stable` instead of fixed sleeps, and pass `"observe_after": true` to save round-trips.
5. Use `hold w+shift 1500` for movement/sprinting and `aim <dx> <dy> <steps>` for 3D camera rotation (never `drag` for FPS look).
6. If the user's mouse must not be touched, call `desktop_set_mode({ "mode": "background" })` first; otherwise stay in the default `auto`. When `screen_changed` is not `true`, look at the picture before sending the same action again (it may click twice). Ask the user before using `foreground` throughout.
```

</details>

---

### 3.5 Test suites and autonomous runs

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

**Preconditions and step checks**: with only `Expected:` lines the review checks outcomes. When a case also requires *how* it is done (log in with a given account, enter through a given menu), declare it as a precondition or turn on step checks; the review then confirms each was really done, steps in order:

```markdown
check_steps: yes

## Case 3: Switch account and enter training
Preconditions:
- Logged in as test02 (not the previously saved account)
Steps:
1. On the login page change the account to test02
2. Enter the training ground from character select
Expected:
- The training ground is shown
```

In YAML use `preconditions:` and `check_steps: true` (suite-wide or per case). The reviewer sees only the screenshots, their step numbers, how much each differs from the previous one as measured by the engine, and the inputs actually sent; never the tester's checkpoint names or summary.

Models often fill in an account and press the button that leaves the page in one reply. The engine then keeps one more screenshot, taken right after typing and before that click, so the reviewer sees what was entered and not only the field's old value. If typing changed nothing on screen, no such screenshot is kept.

**Write cases in plain words**: the review judges whether what a check is meant to establish holds, not its wording. Another way to the same result is fine unless the case is about that way. It sees only the screenshots and the inputs sent, so what the screen cannot show (a system setting, data on a server) is answered "unsure".

#### Passed, failed, not confirmed

Neither "done" nor "failed" counts because the tester says so; the review decides from the screenshots:
- **Passed**: screenshots prove every check.
- **Failed**: the reviewer saw the app do something wrong, or the engine measured a crash or a freeze.
- **Not confirmed** (`NOT CONFIRMED`, `inconclusive: true` in JSON, an error and not a failure in JUnit): not a pass, but nothing shows the app at fault either, so a person has to look. The test was not carried out right, ran out of steps, lost its model, or the screenshots cannot show what was asked.

Once the reviewer finds the app at fault the run ends there, so the tester cannot cover it up by going on. When the tester reports a failure of its own making (a wrong click, a step left out), the reviewer says what went wrong and the tester gets to put it right, at most twice. What the reviewer says screenshots cannot tell, or the same checks merely "unsure" twice in a row, is not asked for again: the run ends as not confirmed. The command line exits with an error for both failed and not confirmed.

**Click guard**: the screen may change between the screenshot a model looked at and its click, e.g. the click before it opened a list, a panel pops up or the window is resized. The engine looks at the target once more before the click: if the window only moved, the click follows it; if the target changed, the click is held back and the model looks again.
- By default this is done for every click. One that follows another input of the same reply at another place waits up to 0.3 s, because the model has not seen what that input did.
- Never hold a click back (games that need very fast clicks): `click_guard: off` / `false`, `--no-click-guard`.

 It only compares the screen before the click and does not judge whether a click had an effect.

**Let another model judge** (`review_model: codex-cli:default` in YAML and text cases, `复核模型` in Chinese text cases, `--review-model` on the command line, `review_model` in the config file, or `ZEROFRAME_REVIEW_MODEL`): by default the model that plays also reviews its run. With this set, the fast model still plays and the other one decides from the screenshots whether the run passed. A signed-in Codex subscription is a good judge: a run starts one Codex, keeps it open and closes it at the end. Codex thinks a little longer when it judges (medium) than when it plays (low); `ZEROFRAME_CODEX_EFFORT` sets both.

**Review modes** (`review: close_look` in YAML, `review: close_look` / `复核: 细看` in text cases, `--review close_look` on the command line, `review_mode` in `config.toml`, or `ZEROFRAME_REVIEW_MODE`):
- `describe` (default): the reviewer first writes what each screenshot shows, then judges. Many screenshots are spread over several larger images so that small text can be read, with no extra round-trips.
- `close_look`: as `describe`, then each check is judged again on the screenshots its judgement cited and those right before and after them, shown larger, without being told the first verdict. Each thing the check asks for is answered on its own, and one that is not shown keeps the check from passing. Outcomes and the last step are also shown the run's last screenshot. A pass counts only when both judgements pass, and a failure becomes unsure when the second one finds the check met. What the first judgement was unsure about stays unsure and is not looked at again. At most one more model call per check.
- `standard`: single-pass review without writing per-screenshot descriptions first.

Each review's full prompts and replies are saved next to the trace as `stepNNN_verify.txt`, and every picture the reviewer was shown as `stepNNN_verify.jpg`, `_2`, `_3`.

A model request that fails for a passing reason (dropped connection, rate limit, 5xx) is sent again after 1 s and after 3 s, so one dropped connection no longer ends a case; a refused key or a bad request is not retried.

**Review a saved run again, offline**: `zeroframe review <run-dir> --model gemini:gemini-3.8-flash --review close_look [--suite FILE --case NAME] [--repeat 3] [--out DIR]` rebuilds the review from `trace.jsonl` and the saved screenshots (screens, steps, inputs sent), so a run can be judged again with another model or mode without the game; `--prompt-only` prints what was rebuilt without calling a model.

Outputs in `runs/qa/suite-*/`: **`suite-report.html`** (single-file keyframe timeline + Token KPIs), **`suite-report.json`**, and **`junit.xml`**.

#### B. Zero-Token Deterministic DSL / YAML Suites (CI Regression)

```bash
zeroframe exec examples/game-smoke-test.dsl --window "MyGame" --trace-dir runs/smoke
zeroframe suite examples/game-qa-suite.yaml --window "MyGame" --trace-dir runs/ci --junit runs/junit.xml
```

> **Choosing the window**: `--window "MyGame"` matches title or app name and stops with a candidate list if several windows match. With multiple clients open, look up the `window_id` with `zeroframe windows` and pass `--window-id 15349` (or `--pid`).

#### C. Single-Goal Autonomous Run & Unified `[duplex]` Video Streaming

`zeroframe run`, `zeroframe suite`, and MCP `desktop_run_task` / `desktop_suite` share the same `[duplex]` configuration in `config.toml`: when a native realtime key (Gemini, Qwen, Doubao, OpenAI) or custom `[duplex].ws_url` is configured, `enabled = "auto"` **broadcasts the bound window to the model for the whole run** (a picture as soon as something changes and at least one a second when nothing does, also while the model thinks or acts; a big change makes it look again; never more pictures than the provider takes, which is 1 a second for Gemini and Qwen; `stream_keepalive_ms = 0` sends changes only, which costs less), with ClickGuard, and verifies keyframes with an independent static vision reviewer (`review_model` or `model`), falling back seamlessly to classic streaming SSE / zero-key CLI bridges otherwise.

```bash
# Unified entry: automatically uses [duplex] video streaming or falls back to model / subscription CLI
zeroframe run "Complete tutorial and verify audio settings toggle" --window "MyGame"

# Per-run override: force duplex video streaming (--duplex) or classic streaming (--no-duplex)
zeroframe run "Pick a hero and enter combat" --window "MyGame" --duplex --review close_look

# Direct low-level realtime command (shares config.toml keys, ClickGuard, and independent reviewer)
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
| `press` | `press esc`, `press ctrl+shift+r` | Key tap or chord (hardware ScanCode on Windows in foreground mode) |
| `hold` | `hold w+shift 1500` | **Hold key/chord for `ms`** (sprint / movement / charge) |
| `key_down` / `key_up` | `key_down w` / `key_up w` | Explicit press / release |
| `wait` | `wait 500` / `wait 0.5s` | Sleep. In AI runs, model latency covers waits only until the reply sends its first input; waits after an input always run in full |
| `wait_change` | `wait_change 8000` | Block until the last input really changes the screen; the screen's own background animation does not count, and a timeout is reported as `TIMED OUT` |
| `wait_stable` | `wait_stable 3000` | Block until transitions finish; endlessly looping background animation counts as settled |
| `checkpoint` | `checkpoint "boss_room"` | Capture labeled QA screenshot into trace; if the screenshot cannot be taken or saved, the checkpoint fails and does not count as reached |
| `assert` | `assert "Inventory is open"` | Recorded as the model's own claim, not verified; listed separately in reports and JUnit and **never counted as a pass** |
| `fail` / `done` | `done "Smoke test passed"` | Finish the case. In AI runs `done` is refused when the same reply sends input; otherwise the run's key screenshots (at least one of every distinct screen, both states of a screen that changed notably while on show, and a page revisited with other content, the latest first when they do not all fit; checkpoints first; up to 9 screenshots, 12 when the run went through more screens, 20 for a review that describes them; repeated screens merged, numbered in time order) plus the current screen go to a review that must name, for every precondition, checked step and expectation, the screenshots and evidence that prove it. Only then does the run pass; a pass without evidence, without a cited screenshot, with contradicting verdicts, citing screenshots that are the same picture, or with steps shown out of order (a screen the run returns to counts as any of its visits) does not count. `fail` is reviewed the same way and not simply blamed on the app. Missing items go back into the history and the run continues (at most 3 reviews); see [Passed, failed, not confirmed](#passed-failed-not-confirmed) for how it can end |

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

### 5.2 Background Operation, Focus & Duplicate Window Names

- **Does ZeroFrame take over my mouse and keyboard?** Hardly. In the default **`auto` mode** clicks, keys and text first go straight to the bound window in the background: the cursor does not move, and keyboard focus and the active app stay yours, so you can keep working while tests run. Only a window that shows no reaction at all within 2 seconds, and never reacted to such background input before, gets the foreground for the moment of the input; your window and cursor are put back right after, and it lets go at once if you move the mouse or switch windows. Add `--background` to rule that out.
- **Can a window in the background be tested?**
  - **Covered by other windows**: yes, capture and input work as usual.
  - **Minimized**: yes. Binding restores it in the background and places it behind the window you are using.
  - **On another virtual desktop / Space, or full screen in another Space**: the OS stops drawing it; switch it back to the current desktop first.
- **What if several windows share a name?** They never get mixed up.
  - Binding by title prefers an exact title over a partial match (so a browser tab that mentions the game is not picked). If several windows still match, ZeroFrame **stops and lists every candidate's `window_id`** instead of guessing.
  - Once bound, the session is **locked to that one window** (window id + process). Same-named windows opened later are ignored; if the game recreates its window, only the same process is followed; if the game exits you get "target not found", never a different same-named window.
  - With several clients open, find the `window_id` with `zeroframe windows` / `desktop_windows` and bind with `--window-id <id>` or `desktop_set_mode({ "window_id": <id> })`.
- **When is foreground mode needed?** Some software takes input only from the real mouse and keyboard and cannot see background input: many games (they read the hardware directly, or pause as soon as they lose focus), some anti-cheat, and some newer Windows apps such as the built-in Calculator. Try a click first and use background mode if the screen reacts. When the picture keeps changing by itself, so that nothing can be told from it, the result is `screen_changed: null` with a note, not a reaction. An automatic run that never gets any reaction stops, reports "not confirmed" and says why; it does not call the game frozen. A game you can build yourself can take an input connector and be tested in the background all the same (see the next item). Otherwise `desktop_act` returns `screen_changed: false` with a hint. Switch with `--foreground` or `desktop_set_mode({ "mode": "foreground" })`: it takes over the real mouse and keyboard and brings the game to the front, so leave the mouse alone while it runs.
  - Before every input, foreground mode confirms the game window is in front and that the click point is not covered by another window. If the OS refuses to switch or the point is covered, **no input is sent**: the run stops and reports `Stopped for safety: input not sent …`, so keystrokes never land in another program.
- **My own game ignores background input. How do I test it in the background?** (Windows) Give the test build an input connector. For Unity, copy [`connectors/unity/ZeroFrameInput.cs`](connectors/unity/ZeroFrameInput.cs) into the project, make a development build and start it with `-zeroframe-input`; ZeroFrame finds it by itself. Clicks and keys are then fed in from inside the game, so its window may be covered and your mouse and keyboard stay yours. Other engines can implement the [protocol](docs/input-connector.md). Release builds do not contain it.

### 5.3 Common Troubleshooting

- **macOS capture denied or clicks ignored**: Grant both **Screen Recording** and **Accessibility** to your terminal (or host Agent app) under *System Settings → Privacy & Security*, then restart the app.
- **Windows game ignores keys/clicks**: If the game runs elevated (Administrator), launch PowerShell or your host Agent **As Administrator** so Windows (UIPI) lets input through. If the game is not elevated but never reacts (`screen_changed: false`), it only reads hardware input; use foreground mode (see 5.2).
- **"N windows match"**: several windows share the name; bind with `--window-id` using an id from the message.
- **Safe dry-run without touching input**: Pass `--dry-run` or `--mock` on the CLI, or call `desktop_set_mode({ "mode": "dry_run" })` via MCP.

---

## License

Dual-licensed under **MIT** ([LICENSE-MIT](LICENSE-MIT)) or **Apache-2.0** ([LICENSE-APACHE](LICENSE-APACHE)), at your option.
