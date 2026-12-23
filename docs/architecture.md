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
        ENGINE["zeroframe-engine<br/>Streaming Loop · YAML QA Suite Runner<br/>Adaptive Settling · WaitBudget · Crash & Freeze Detector"]
        REALTIME["zeroframe-realtime<br/>OpenAI Realtime · Gemini Live<br/>Doubao Seed-Realtime · Qwen-Omni-Realtime"]
        DSL["zeroframe-dsl<br/>Incremental Plain-Text Action Parser"]
        PROV["zeroframe-providers<br/>Subscription CLIs · Local Ollama · 21+ APIs"]
        ZCORE["zeroframe-core<br/>NORM1000 / 28px Patch Mapping<br/>256×160 Luma FrameGate · Trace · HTML & JUnit"]
    end

    subgraph OS["zeroframe-platform (Native OS Layer)"]
        MAC["macOS<br/>Persistent ScreenCaptureKit (120Hz)<br/>ImageIO JPEG · Zero-Suppression CGEvent · On-Demand AX"]
        WIN["Windows<br/>Persistent WGC + D3D11 Staging (+ GDI Fallback)<br/>WDA_EXCLUDEFROMCAPTURE · ScanCode SendInput · On-Demand UIA"]
        MOCK["MockPlatform<br/>Deterministic In-Memory Test Harness"]
    end

    MCP_AGENT -->|JSON-RPC 2.0| MCP
    CLI_USER --> ENGINE
    CLI_USER --> REALTIME
    MCP --> ENGINE
    ENGINE --> PROV
    PROV -->|SSE / stream-json deltas| DSL
    REALTIME -->|Persistent WebSocket / WebRTC| DSL
    DSL -->|Line-by-line Actions| ENGINE
    ENGINE --> ZCORE
    REALTIME --> ZCORE
    ENGINE --> OS
    REALTIME --> OS
```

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

5. **Black-Box Game QA Evidence & Anomaly Detection**
   - Every autonomous or scripted run can emit `trace.jsonl`, labeled keyframe `.jpg` checkpoints, and a structured `report.json`.
   - When bound to a game window, the runner monitors OS process liveness (`kill(pid, 0)` on macOS, `GetExitCodeProcess` on Windows) to detect unexpected crashes (`ProcessExited`) and detects consecutive unchanged frames (`GameFreeze`).
