---
name: zeroframe
description: See and operate one desktop or game window, and test it like a user would (black box). Use it to look at a running app, click, type or press keys in it, check that a build works, or run written test cases with a report. Works on Windows and macOS through the zeroframe MCP tools or the zeroframe command.
---

# Operate and test a window with ZeroFrame

ZeroFrame works on **one window at a time**. By default (`auto` mode) it always starts in the background: the window may be covered, and the user keeps the mouse, the keyboard and the window in front. Only if the window demonstrably ignores background input does it automatically degrade to a brief foreground burst — restoring the user's previous window and cursor right after each burst, and yielding immediately if the user moves the mouse.

There are two ways to use it, with the same abilities. If you have tools named `desktop_*`, use those. Otherwise run the `zeroframe` command in a shell; every command prints JSON.

| Step | Tools | Command |
|---|---|---|
| 1. Find the window | `desktop_windows` | `zeroframe windows` |
| 2. Choose it | `desktop_set_mode {window_id}` | add `--window-id ID` to each command |
| 3. Look | `desktop_observe` | `zeroframe observe --window-id ID --out shot.jpg`, then open the picture |
| 4. Act and look again | `desktop_act {actions, observe_after: true}` | `zeroframe act --window-id ID --out after.jpg "click 500 620"` |

Repeat 4 until done. Titles can repeat; `window_id` never does.

## Choose the fastest path

- **Quick look or 1–2 static clicks (0 extra model cost)**: use `observe` + `act` directly, batching certain lines together with `wait_change` / `wait_stable` so the engine waits on frame diffs locally instead of burning extra conversation round-trips.
- **Multi-step workflows, real-time games, or written test cases**: delegate once to `zeroframe run` / `zeroframe suite` (tools: `desktop_run_task` / `desktop_suite`) instead of stepping frame-by-frame in the main chat. ZeroFrame runs the closed loop locally — automatically using configured `[duplex]` full-duplex video streaming with `ClickGuard` when available, falling back seamlessly to `model` (API, signed-in subscription CLI, or local Ollama) — and verifies keyframes with an independent reviewer (`describe` by default, or `close_look`). Pass `--duplex` / `--no-duplex` (or `duplex: true/false` in MCP) to override per call.

## Actions

One per line, several in one call. Positions are thousandths of the window's width and height: `500 500` is its centre.

```
click 500 620            double / right / move <x> <y>
drag 200 500 800 500 300
scroll down at 500 500
type "hello"
press enter              press ctrl+s
hold w+shift 1500        hold keys for a time, in ms
aim 160 -40              turn a 3D camera
wait 500                 wait_change 5000    wait_stable 3000
```

## Rules that keep results true

- **Look before you act, and judge by the new picture.** "sent" only means that the input went out.
- Send together only what is certain on the screen you see. After something that opens a menu, a page or a loading screen, look again.
- `screen_changed: false` means nothing visible happened; `null` means it cannot be told, because only a little changed or the picture moves by itself. Do not repeat blindly, or a button is pressed twice: look.
- `desktop_stop` stops what is running, what waits its turn and background tasks at once. What was stopped is reported as stopped, never as passed or failed.
- Some software, many RawInput/DirectInput games among it, ignores background input. Default `auto` mode tries background first and degrades to brief focus-restoring foreground bursts only when needed (reporting `degraded_to_foreground: true`). Use `--background` (`desktop_set_mode {mode: "background"}`) to forbid fallback completely; use `--foreground` (`desktop_set_mode {mode: "foreground"}`) to skip the background probe from step 1 (**ask the user first**). A game the user builds can take an input connector instead (`docs/input-connector.md`) to stay 100% in the background.
- Do not minimize the window. If several windows match a title, ask or use `window_id`; never guess.
- In real-time scenes let one action finish before the next, and take a picture while its effect is on screen.
- Say what you saw, also when it did not work. If the screen cannot show something, say so.

## Run written test cases

Write what a tester would do, in plain words, in a `.md` file:

```markdown
## Change the language
Steps:
1. Open Settings, then Language
2. Choose English
Expected:
- The settings page is shown in English
```

```
zeroframe suite cases.md --window "My App" --model codex-cli:default --trace-dir runs
```

(tool: `desktop_suite`). A model operates the window and every expectation is checked against the screenshots afterwards; `--review-model` lets another model do the checking. `zeroframe providers` lists the models; signed-in `claude`, `codex` and `gemini` commands need no API key.

Exit code 0 means every case passed. Each case ends as **passed**, **failed** (the app did something wrong) or **not confirmed** (nothing shows the app at fault, a person has to look). Report the three separately and point to the HTML report in the trace folder.

## When something is off

`zeroframe doctor` checks permissions, windows and models; `zeroframe doctor --fix` opens the OS permission prompts on macOS (Screen Recording and Accessibility) or installs/starts the persistent elevated helper on Windows (`ZeroFrameElevatedService`, so normal agents and shells can control administrator games without repeated UAC prompts).
