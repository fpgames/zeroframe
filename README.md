<div align="center">

# ZeroFrame

**用 Rust 打造的超低延迟游戏黑盒测试与 AI 桌面操控引擎**

*零 SDK 侵入 · 零无障碍树依赖 · 毫秒级热流抓屏 · 支持 MCP 与个人订阅免 API Key 开箱即用*

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![Rust 2024](https://img.shields.io/badge/rust-edition%202024-orange.svg)](Cargo.toml)
[![Platforms](https://img.shields.io/badge/platform-macOS%20%7C%20Windows-informational.svg)](#平台支持)
[![MCP](https://img.shields.io/badge/MCP-stdio%20%7C%20HTTP-22c55e.svg)](#1-作为-mcp-工具接入任意-ai-agent完全不需要-api-key)

**简体中文** · **[English](README.en.md)** · [架构文档](docs/architecture.md) · **[横向对比（vs Computer Use / Skydive）](docs/comparison.md)** · [贡献指南](CONTRIBUTING.md)

</div>

---

## ZeroFrame 是什么？

**ZeroFrame** 是由 **[fpgames](https://github.com/fpgames)** 发起的开源项目——一个仅 ~5 MB 的纯 Rust 单二进制引擎，专为**高效游戏黑盒测试（Black-Box Game QA）**与**极速桌面自动化**打造，同时可作为标准 MCP 工具接入任意 AI Agent。

传统 UI 测试工具与桌面 Agent 高度依赖 DOM / 无障碍树（AX / UIA），且每轮重新截图延迟高。但**游戏几乎不暴露无障碍树**——Unity、Unreal、Godot、Cocos 等引擎渲染的是纯 GPU 画布，并且强依赖硬件扫描码（ScanCode）、组合键按住时长（如 `hold w+shift 1500` 疾跑）以及 3D 相对视角移动（`aim`）。

ZeroFrame 从操作系统底层重新设计整条「看屏 → 决策 → 操控 → 取证」链路：

- **毫秒级双端常驻热流抓屏**：
  - **macOS**：进程内保持 `ScreenCaptureKit`（120Hz）常驻，热取帧 + 256×160 Luma 脏区检测在 Apple Silicon 上实测 **p50 仅 2.08 ms**（告别每次截屏 300–500 ms 的冷启动）。
  - **Windows**：常驻 `Windows.Graphics.Capture`（`Direct3D11CaptureFramePool::CreateFreeThreaded`）+ Direct3D 11 Staging Readback，支持 DirectX / Vulkan / 无边框游戏不黑屏，支持 `WDA_EXCLUDEFROMCAPTURE` 叠加层隐藏，并在无 GPU / CI 环境下自动兜底 GDI `BitBlt`。
- **原生游戏级 HID 输入**：
  - **macOS**：基于 Apple 公开 CoreGraphics API，设置 `localEventsSuppressionInterval = 0.0` 消除系统默认 250 ms 鼠标跳转静默期，支持 0.25 ms 极速 Unicode/中文键入、临界阻尼平滑移动与 3D 相对鼠标增量。
  - **Windows**：开启 `PerMonitorAwareV2` 高分屏感知，通过 **硬件 ScanCode (`KEYEVENTF_SCANCODE`) `SendInput`** 确保 DirectInput / RawInput / Unity / Unreal 游戏稳定接收按键，并支持纯相对 `MOUSEEVENTF_MOVE` 3D 视角控制。
- **窗口级隔离与分辨率无关坐标**：按标题 / `window_id` / `pid` 绑定目标游戏窗口，默认采用 `0..1000` 窗口归一化坐标，无惧 Retina 2x、Windows 150% DPI 或窗口尺寸变化。
- **纯文本 / Markdown & YAML 黑盒 QA 套件 + Token 统计报表**：直接用中文/英文自然语言编写 `.md` / `.txt` 黑盒测试用例（[examples/game-qa-cases.md](examples/game-qa-cases.md)），或使用 `--text` 内联文本、YAML 多用例套件（`zeroframe suite`，含 `before_each`、DSL/AI 混合用例、失败重试、断言校验、崩溃/冻帧自动判失败），自动统计 **`TokenUsage`**（文本/视觉/输出 Token 与图像流量），生成单文件 **HTML 可视化时间线报告**与 CI 友好的 **JUnit XML**。
- **按需无障碍检查（`inspect_ui`）**：提供按需触发的 macOS `AXUIElement` 与 Windows `UIAutomation` 查询（`zeroframe inspect` / MCP `desktop_inspect`），常规游戏抓帧零开销。
- **流式动作 DSL + 原生实时多模态通道**：大模型边流式输出边逐行执行，配合 `WaitBudget` 抵扣推理耗时，并内置 `zeroframe-realtime` 原生实时 WebSocket/WebRTC 通道（兼容 **OpenAI Realtime**、**Gemini Live**、**豆包 Seed-Realtime**、**阿里 Qwen-Omni-Realtime**）。
- **免 API Key 即可上手 + 兼容国内外 21+ 主流模型**：支持 MCP 零 Key 直连、个人订阅 CLI 复用（`claude` / `codex` / `gemini`）、本地 Ollama，以及火山方舟豆包、阿里百炼通义千问、智谱、Kimi、DeepSeek、OpenAI、Anthropic、Gemini 等一键切换。

---

## 本机实测延迟与横向对比

可随时运行 `zeroframe bench` 复测。以下为 Apple Silicon macOS（Release 5.9 MB 单二进制）实测结果，完整对比（含同机 `cua-driver 0.73.7` Computer Use 与 OpenAI Skydive 分析）见 [docs/comparison.md](docs/comparison.md)：

| 指标 | 实测耗时 / 数据 |
|---|---:|
| 原生纯画布游戏窗口（1000×600）热流 MCP `desktop_observe` | **1.45 ms** (p50) / **3.35 ms** (p95)（较单次 CUA PNG+AX 快 **51×**） |
| 全屏 ScreenCaptureKit 热流取帧（1252×938 JPEG + 256×160 亮度网格） | **2.24 ms** (p50) / **2.59 ms** (p95) |
| 同机 Safari 窗口（1324×940）热流 MCP `desktop_observe` | **3.36 ms** (p50)（同窗口 `cua-driver` 为 73.88 ms，快 **22×**） |
| 原生纯画布 10 轮连续实测稳定性（点击/加载判稳/疾跑组合键/3D转视角/中文） | **10/10 (100%)** · **`0.0 px`** 点击误差 · **1,128 ms** p50（波动仅 47 ms） |
| 9 动作 Markdown 黑盒用例 AI 实测 Token 消耗（1000×600） | **4,433 tokens**（3 轮，`42.4 KB` JPEG，较传统 HTTP CUA 省 **7×–11×**；DSL 回放 **0 token**） |
| 256×160 Luma 脏区变化比对 / 流式 DSL 解析 | **12.40 µs** / 帧 · **0.20 µs** / 条 |

---

## 不一定需要 API Key：4 种灵活运行方式

| 使用方式 | 需要 API Key？ | 说明 |
|---|---|---|
| **1. MCP Server 接入外部 Agent** | **不需要** | 将 `zeroframe mcp` 接入 Claude Code / Cursor / Codex / Windsurf / OpenClaw，直接复用宿主 Agent 自己的模型与订阅调用 `desktop_observe` / `desktop_act`。 |
| **2. 个人订阅 CLI 桥接** | **不需要** | 直接调用本机已登录的 `claude`（Claude Pro/Max）、`codex`（ChatGPT Plus/Pro）或 `gemini` CLI（禁用工具只读模式）。ZeroFrame 从不读取或复制你的 OAuth 凭据。 |
| **3. 本地视觉模型** | **不需要** | 直连本机 **Ollama**（如 `ollama:qwen3-vl:8b`）、**LM Studio** 或自部署 **vLLM**。 |
| **4. 国内外云端 API（21+）** | 需要 | 一行切换：**火山方舟（豆包 Seed）**、**阿里百炼（Qwen3-VL，自动关闭 thinking + `NORM1000`）**、**智谱 GLM**、**月之暗面 Kimi**、**DeepSeek**、**硅基流动**、**MiniMax**、**OpenAI**、**Anthropic**、**Google Gemini**、**OpenRouter**、**xAI**、**Groq**、**Cerebras** 及任意 OpenAI 兼容网关（`custom`）。 |

---

## 安装与初始化

### 从源码编译（macOS / Windows）

需要 Rust 1.88+ 工具链（`rustup`）。

```bash
git clone https://github.com/fpgames/zeroframe.git
cd zeroframe
cargo build --release -p zeroframe-cli

# 编译产物路径：
#   macOS:   ./target/release/zeroframe
#   Windows: .\target\release\zeroframe.exe
```

可选：安装到全局 `PATH`：

```bash
cargo install --path crates/zeroframe-cli
```

### 一键体检与零配置初始化

```bash
zeroframe doctor      # 检查系统权限、显示器、可见窗口，并自动扫描已就绪的订阅 CLI / API Key
zeroframe providers   # 查看全部 21 个支持的模型供应商及当前状态
zeroframe init        # 生成 ~/.config/zeroframe/config.toml（自动预填最佳就绪模型）
```

> **macOS 权限**：请在「系统设置 → 隐私与安全性」中为终端（或宿主客户端）授予**屏幕录制**与**辅助功能**权限。
> **Windows 说明**：若被测游戏以管理员权限运行，请同样以管理员权限启动 `zeroframe`，确保 `SendInput` 可正常送达游戏窗口。

---

## 使用指南

### 1. 作为 MCP 工具接入任意 AI Agent（完全不需要 API Key）

在 Claude Code / Cursor / Codex / Windsurf 等客户端的 MCP 配置中添加（参考 [examples/mcp-clients.json](examples/mcp-clients.json)）：

```json
{
  "mcpServers": {
    "zeroframe": {
      "command": "/你的绝对路径/zeroframe",
      "args": ["mcp"]
    }
  }
}
```

也支持带 Bearer Token 鉴权的本地 Streamable HTTP 模式（`POST /mcp`）：

```bash
export ZEROFRAME_MCP_TOKEN="$(openssl rand -hex 32)"
zeroframe mcp --http 127.0.0.1:8766
```

#### 暴露的 11 个 MCP 工具

| 工具名 | 作用 |
|---|---|
| `desktop_status` | 查看系统权限、热流状态、当前模式/绑定窗口与可用模型（不抓屏）。 |
| `desktop_windows` | 列出当前所有可见窗口（`window_id`、`pid`、`app_name`、`title`、`bounds`），方便锁定游戏窗口。 |
| `desktop_observe` | 毫秒级热流取帧，返回 JPEG 图像、`dirty_rect` 脏区与坐标映射。 |
| `desktop_act` | 单次提交一行或多行 DSL 指令批量零停顿执行（可选 `observe_after` 自动判稳并返回新画面）。 |
| `desktop_wait_change` | 基于 256×160 Luma 网格等待加载界面变化（`change`）或动画稳定（`stable`）。 |
| `desktop_checkpoint` | 保存带标签的 QA 关键帧截图到追踪目录。 |
| `desktop_inspect` | 按需查询辅助功能 / UIA 控件树（常规帧零开销）。 |
| `desktop_set_mode` | 切换执行模式（`foreground` / `background` / `dry_run` / `guide`）或持久绑定目标游戏窗口。 |
| `desktop_run_task` | 启动后台自主黑盒测试闭环（返回 `task_id`）。 |
| `desktop_task_status` | 查询或阻塞等待（`wait_seconds`）自主任务的进度、检查点、异常告警与最终 `TestReport`。 |
| `desktop_stop` | 紧急停止开关，立即中止正在执行的动作批或自主任务。 |

---

### 2. 运行确定性游戏黑盒脚本（`exec`）

用极简纯文本编写分辨率无关的冒烟测试脚本（示例见 [examples/game-smoke-test.dsl](examples/game-smoke-test.dsl)）：

```text
# 点击游戏窗口中下方「开始游戏」（0-1000 窗口归一化坐标）
click 500 720

# 等待 Loading 切屏并自适应判稳（不再写死 sleep）
wait_change 8000
wait_stable 3000
checkpoint "entered_world"

# 疾跑前进（硬件 ScanCode 组合键按住 1.5 秒）并平滑转动 3D 镜头
hold w+shift 1500
aim 240 -20 12
checkpoint "after_camera_pan"

press esc
wait_stable 1000
checkpoint "pause_menu"
done "Game smoke test finished"
```

对指定游戏窗口执行并自动保存 `trace.jsonl` 与关键帧截图（加 `--dry-run` 或 `--mock` 可无侵入演练）：

```bash
zeroframe windows
zeroframe exec examples/game-smoke-test.dsl --window "MyGame" --trace-dir runs
```

---

### 3. 运行 AI 自主黑盒试玩测试（`run`）

给一句自然语言测试目标，ZeroFrame 会自动持续看屏、流式执行动作、检测崩溃与冻帧，并在结束时生成 `report.json`：

```bash
# 零配置自动选择（环境变量 Key -> 已登录订阅 CLI -> 本地 Ollama）
zeroframe run "进入大厅，打开设置界面调节音量开关，再返回主界面" \
  --window "MyGame" --trace-dir runs

# 指定免 Key 个人订阅 CLI：
zeroframe run "打通新手引导战斗" --window "MyGame" --model claude-cli:sonnet
zeroframe run "打通新手引导战斗" --window "MyGame" --model codex-cli:default

# 一行切换国内外主流模型或本地模型：
zeroframe run "验证商店弹窗能正常打开并关闭" --window "MyGame" --model qwen:qwen3-vl-plus
zeroframe run "验证商店弹窗能正常打开并关闭" --window "MyGame" --model doubao:doubao-seed-2-2-turbo
zeroframe run "验证商店弹窗能正常打开并关闭" --window "MyGame" --model zhipu:glm-4.5v
zeroframe run "验证商店弹窗能正常打开并关闭" --window "MyGame" --model openai:gpt-4.1-mini
zeroframe run "验证商店弹窗能正常打开并关闭" --window "MyGame" --model ollama:qwen3-vl:8b
```

---

### 4. 极简配置方式

编辑 `~/.config/zeroframe/config.toml`（或在项目目录放 `zeroframe.toml`，完整模板见 [examples/config.toml](examples/config.toml)）：

```toml
model = "auto"            # 或 "claude-cli:sonnet" / "qwen:qwen3-vl-plus" / "doubao:doubao-seed-2-2-turbo"
mode = "foreground"       # foreground | background | dry_run | guide
cursor_speed = "fast"     # fast | balanced | deliberate
max_image_width = 1280
jpeg_quality = 75
typing_interval_us = 250

# 按需取消注释（或直接导出环境变量 DASHSCOPE_API_KEY / ARK_API_KEY / OPENAI_API_KEY 等）
# [providers.qwen]
# api_key = "sk-..."
# model = "qwen3-vl-plus"
#
# [providers.doubao]
# api_key = "..."
# model = "doubao-seed-2-2-turbo"
#
# [providers.custom]
# base_url = "http://127.0.0.1:8000/v1"
# model = "my-vlm"
```

---

## 动作行 DSL 速查表

| 指令 | 示例 | 说明 |
|---|---|---|
| `click` / `double` / `right` / `middle` | `click 500 620` | 鼠标点击（默认 `0..1000` 窗口归一化坐标） |
| `move` | `move 300 400` | 移动光标到目标点 |
| `drag` | `drag 200 500 700 500 250` | 在指定毫秒内从起点拖拽到终点 |
| `aim` / `move_rel` | `aim 180 -20 10` | 3D 游戏镜头相对位移（支持分步平滑） |
| `scroll` | `scroll down at 500 500` | 滚轮滚动（支持 `up`/`down` 或整数格数） |
| `type` | `type "测试角色_01"` | 0.25 ms 极速 Unicode / 中文输入 |
| `press` | `press esc`、`press ctrl+shift+r` | 单键或组合快捷键（Windows 下使用硬件 ScanCode） |
| `hold` | `hold w+shift 1500` | 按住单键或组合键指定毫秒（跑动 / 蓄力 / 技能） |
| `key_down` / `key_up` | `key_down w` / `key_up w` | 显式按下 / 抬起按键 |
| `wait` | `wait 500` / `wait 0.5s` | 等待指定时长（AI 闭环中自动扣除已消耗的模型 RTT） |
| `wait_change` | `wait_change 8000` | 等待 256×160 亮度网格检测到画面变化（如加载完成） |
| `wait_stable` | `wait_stable 3000` | 等待连续帧画面稳定（如过场/弹窗动画结束） |
| `checkpoint` | `checkpoint "boss_room"` | 保存带标签的 QA 关键帧截图并写入 Trace |
| `assert` / `fail` / `done` | `done "冒烟测试通过"` | 记录黑盒断言或终止测试状态 |

---

### 5. 纯文本 / Markdown & YAML 黑盒测试套件与原生 Realtime 通道

```bash
# 直接运行中文/英文自然语言编写的 Markdown / 纯文本（.md / .txt）黑盒测试用例，由 AI 驱动指定游戏窗口
zeroframe suite examples/game-qa-cases.md --window "MyGame" --model qwen:qwen3-vl-plus --trace-dir runs/qa

# 或直接通过 --text 传入内联纯文本黑盒用例（也支持通过 MCP 的 desktop_suite(text_cases=...) 调用）
zeroframe suite --window "MyGame" --model doubao:doubao-seed-2-2-turbo --text "
## 登录与商城冒烟
1. 点击开始游戏按钮并等待加载进度条完全结束
2. 打开商城弹窗检查渲染正常后按 ESC 返回大厅
预期：大厅与商城均正常渲染，无闪退或冻帧
"

# 运行确定性 / 混合型 YAML 游戏黑盒 QA 套件，自动产出单文件 HTML 可视化时间线（含 Token KPI）与 JUnit XML
zeroframe suite examples/game-qa-suite.yaml --window "MyGame" --trace-dir runs/qa --junit runs/junit.xml

# 使用原生实时多模态通道驱动极速闭环（支持豆包 / 通义千问 / Gemini Live / OpenAI Realtime）
zeroframe realtime "完成新手战斗并返回主界面" --provider doubao-realtime --window "MyGame"
zeroframe realtime "完成新手战斗并返回主界面" --provider qwen-realtime --window "MyGame"
zeroframe realtime "完成新手战斗并返回主界面" --provider gemini-live --window "MyGame"
zeroframe realtime "完成新手战斗并返回主界面" --provider openai-realtime --window "MyGame"

# 按需查询前台或指定窗口的 AX / UIA 控件树（常规游戏帧零开销）
zeroframe inspect --window "MyApp"
```

---

## 平台支持

- **macOS（Apple Silicon / Intel，macOS 14+）**：原生 `ScreenCaptureKit` 常驻热流 + ImageIO 硬件 JPEG + CoreGraphics 零静默期 HID 输入 + 按需 `AXUIElement` 检查。
- **Windows（Windows 10/11）**：常驻 `Windows.Graphics.Capture` + Direct3D 11 Staging Readback（支持 `WDA_EXCLUDEFROMCAPTURE` 与自动 GDI `BitBlt` 兜底）、`PerMonitorAwareV2`、硬件 ScanCode `SendInput`、3D 相对视角移动、进程存活崩溃监测与按需 `UIAutomation` 检查。

## 开源许可

采用 **MIT**（[LICENSE-MIT](LICENSE-MIT)）或 **Apache-2.0**（[LICENSE-APACHE](LICENSE-APACHE)）双许可，100% 洁净室 Rust 实现。
