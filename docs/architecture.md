# ZeroFrame Architecture

ZeroFrame is designed around a single principle: **treat desktop and game control like a real-time rendering pipeline rather than a request/response RPC script.**

## System Overview

```mermaid
flowchart LR
    subgraph Callers["Callers & Integrations"]
        MCP_AGENT["External AI Agents<br/>Claude Code / Codex / Cursor / Windsurf"]
        CLI_USER["QA Engineers & CI<br/>zeroframe exec / suite / run / realtime / bench"]
    end

    subgraph Core["ZeroFrame Single Binary (Rust)"]
        MCP["zeroframe-mcp<br/>stdio + Streamable HTTP"]
        DISPATCH["Dispatcher (zeroframe-realtime)<br/>live broadcast if a realtime model is set up,<br/>else picture by picture"]
        ENGINE["zeroframe-engine<br/>Streaming Loop · YAML QA Suite Runner<br/>Adaptive Settling · WaitBudget · Crash & Freeze Detector"]
        REALTIME["zeroframe-realtime<br/>OpenAI Realtime · Gemini Live<br/>Doubao Seed-Realtime · Qwen-Omni-Realtime"]
        DSL["zeroframe-dsl<br/>Incremental Plain-Text Action Parser"]
        PROV["zeroframe-providers<br/>Subscription CLIs · Local Ollama · 21+ APIs"]
        ZCORE["zeroframe-core<br/>NORM1000 / 28px Patch Mapping<br/>256×160 Luma FrameGate · Trace · HTML & JUnit"]
    end

    subgraph OS["zeroframe-platform (Native OS Layer)"]
        MAC["macOS<br/>Persistent ScreenCaptureKit (120Hz)<br/>ImageIO JPEG · Zero-Suppression CGEvent · On-Demand AX"]
        WIN["Windows<br/>Persistent WGC + D3D11 Staging (+ GDI Fallback)<br/>WDA_EXCLUDEFROMCAPTURE · ScanCode SendInput · On-Demand UIA"]
        SERVICE["Elevated service (Windows, optional)<br/>named pipe, for games run as administrator"]
        MOCK["MockPlatform<br/>Deterministic In-Memory Test Harness"]
    end

    MCP_AGENT -->|JSON-RPC 2.0| MCP
    CLI_USER -->|"act / exec: step by step"| ENGINE
    CLI_USER -->|"run / suite: whole task"| DISPATCH
    MCP -->|"desktop_act: step by step"| ENGINE
    MCP -->|"desktop_run_task / desktop_suite: whole task"| DISPATCH
    DISPATCH --> ENGINE
    DISPATCH --> REALTIME
    ENGINE --> PROV
    PROV -->|SSE / stream-json deltas| DSL
    REALTIME -->|Persistent WebSocket / WebRTC| DSL
    DSL -->|Line-by-line Actions| ENGINE
    ENGINE --> ZCORE
    REALTIME --> ZCORE
    ENGINE --> OS
    REALTIME --> OS
    WIN -.-> SERVICE
```

Two ways to work with it:

- **Step by step**: the calling agent (or person) is the brain. It looks (`desktop_observe`), decides and sends a batch of actions (`desktop_act`).
- **The whole task**: `run`, `suite`, `desktop_run_task` and `desktop_suite` go through one dispatcher (`zeroframe-realtime/src/dispatch.rs`). It picks a realtime model that watches the window live, or else a model that is shown one picture per step, and a reviewer judges the result from the screenshots.

## Key Latency & Game-Testing Design Choices

1. **Persistent Hot Capture Stream (macOS & Windows)**
   - Initializing a screen capture session per turn costs 150–400 ms on macOS and Windows.
   - **macOS**: Keeps a native `SCStream` (`1/120s` interval, `queueDepth = 8`) alive in-process and retains the latest `CVPixelBufferRef` under an `os_unfair_lock`. Warm frame grabs compute the 256×160 BT.601 luma grid and hardware-encoded ImageIO JPEG directly (~2.08 ms p50 on Apple Silicon).
   - **Windows**: Keeps a persistent `Windows.Graphics.Capture` (`Direct3D11CaptureFramePool::CreateFreeThreaded` + `GraphicsCaptureSession`) alive in-process. `FrameArrived` drains to the latest frame and performs a zero-CPU-readback GPU-to-GPU copy into a persistent `DEFAULT` texture; `grab_frame()` copies into a reusable `STAGING` texture for single-pass BGRA→RGBA + 256×160 luma readback. DirectX/Vulkan/borderless games capture without GDI black frames, overlays can opt out via `WDA_EXCLUDEFROMCAPTURE`, and headless/CI sessions seamlessly fall back to GDI `BitBlt`.

2. **Zero-Suppression & Hardware-ScanCode Input**
   - **macOS**: `CGWarpMouseCursorPosition` triggers a 250 ms local event suppression delay by default. ZeroFrame temporarily sets `CGEventSourceSetLocalEventsSuppressionInterval(src, 0.0)` using Apple's public CoreGraphics API, restoring the original value on drop.
   - **Windows**: Standard virtual-key or `WM_CHAR` messages are ignored by many Unity, Unreal Engine, DirectInput, and RawInput games. ZeroFrame maps keys to hardware scan codes via `MapVirtualKeyW(..., MAPVK_VK_TO_VSC)` with `KEYEVENTF_SCANCODE`, sends pure relative deltas via `MOUSEEVENTF_MOVE` for 3D cameras, and tags injected events via `dwExtraInfo`.

3. **28 px Patch-Aligned Scaling & Resolution-Independent Coordinates**
   - Vision models commonly divide images into 28×28 patches and resize inputs exceeding their patch budget, which causes subtle coordinate drift.
   - `fit_patch_aligned` scales frames to fit `<= 1568` patches and `<= 1568` px on the long edge, while `CaptureMapping` translates normalized `0..1000` window-relative coordinates accurately across Retina / High-DPI / multi-monitor setups.

4. **Plain-Text Streaming DSL + `WaitBudget` + Adaptive Settling**
   - Instead of waiting for verbose JSON tool calls to finish generating, ZeroFrame streams concise plain-text action lines (`click 500 620`, `hold w+shift 1500`, `aim 120 -20 8`) and executes each line immediately upon `\n`.
   - `WaitBudget` deducts elapsed model inference/network RTT from explicit `wait <ms>` steps to avoid double-waiting.
   - `wait_stable` polls the 256×160 luma grid and reuses the settled frame directly for the next model turn, eliminating fixed blind sleeps after loading screens or menu transitions.

5. **Background First, the Foreground Only for a Moment (`auto`, the default)**
   - Input goes to the bound window without touching the real cursor, focus or active app. A window that shows nothing at all for 2 seconds, and never reacted to that kind of background input before, gets the input once more in a short foreground burst, after which the user's window and cursor are put back.
   - Any change, however small, counts as an answer: input is never repeated in an app that is only slow. `background` mode never takes the foreground.

6. **Live Broadcast of the Bound Window**
   - The window (never the whole desktop) is on air for the whole run, also while the model thinks or acts: a change goes out at once, within what the provider takes, and a still window about once a second. Locally it is looked at every 200 ms, so a scene that is gone cuts the reply short and the model is asked again.
   - Each question carries the history of what was done. When a connection ends, a new one takes over without repeating anything.

7. **Always Stoppable**
   - Each MCP request has its own stop switch. `desktop_stop` reaches the running one, those waiting and background tasks right away; what was stopped ends as "not confirmed".

8. **Black-Box Game QA Evidence & Anomaly Detection**
   - Every autonomous or scripted run can emit `trace.jsonl`, labeled keyframe `.jpg` checkpoints, and a structured `report.json`.
   - When bound to a game window, the runner monitors OS process liveness (`kill(pid, 0)` on macOS, `GetExitCodeProcess` on Windows) to detect unexpected crashes (`ProcessExited`) and detects consecutive unchanged frames (`GameFreeze`).
