<div align="center">

# ZeroFrame

**毫秒级黑盒游戏测试 & AI 桌面操控引擎（Rust 单二进制）**

*零 SDK 侵入 · 零无障碍树依赖 · 2 ms 热流抓屏 · 接入任意 AI Agent 免 API Key*

[![Release](https://img.shields.io/github/v/release/fpgames/zeroframe?color=22c55e)](https://github.com/fpgames/zeroframe/releases/latest)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![Platforms](https://img.shields.io/badge/platform-macOS%20%7C%20Windows-informational.svg)](#5-模型速查边界说明与高频排查)
[![MCP](https://img.shields.io/badge/MCP-stdio%20%7C%20HTTP-22c55e.svg)](#32-接入-ai-助手一行命令免-api-key)

**简体中文** · **[English](README.en.md)** · **[实测对比（vs Computer Use / Skydive）](docs/comparison.md)** · [架构文档](docs/architecture.md) · [贡献指南](CONTRIBUTING.md)

</div>

---

## 1. 这是什么？用来干啥的？

**ZeroFrame** 是一个仅 ~5 MB 的纯 Rust 单二进制引擎（macOS / Windows），专门解决**纯 GPU 画面无法被传统 UI 自动化工具操控**的问题（Unity、Unreal、Godot、Cocos、原生游戏、H5 Canvas 等几乎不暴露无障碍树 AX/UIA）。

它提供 **3 种核心用法**：

1. **给你的 AI Agent 装上「高速眼 + 游戏手」（MCP）**：接入 Claude Code / Codex / Cursor / Windsurf / Cline / OpenClaw，**不需要额外 API Key**，直接复用宿主 Agent 自己的大模型看屏操控游戏或桌面。
2. **自然语言黑盒测试用例直接跑（`zeroframe suite`）**：用普通中文/英文 `.md` / `.txt` 写测试步骤（[examples/game-qa-cases.md](examples/game-qa-cases.md)），无需手写坐标，AI 自动驱动窗口并输出 **HTML 关键帧时间线**、**Token 报表** 与 **JUnit XML**。
3. **0-Token 确定性回归脚本（`zeroframe exec` / YAML）**：用极简 DSL（支持 `hold w+shift 1500`、`aim` 3D 转视角、`wait_change` / `wait_stable` 判稳）跑高频 CI 冒烟，自动监测**进程崩溃**与**画面冻帧**。

**默认后台运行，不打扰你干活**：点击、按键、输入只发给绑定的那一个游戏窗口——你的鼠标不会被拖走、键盘焦点和当前窗口不变；游戏窗口被挡住或最小化也照样能测；同名窗口不会串。有些游戏不认后台输入：确认它毫无反应后，会短暂借用前台点一下，马上还给你；完全不想被碰，就加 `--background`（详见 [5.2](#52-后台运行不抢焦点与重名窗口)）。

---

## 2. 相比直接用 Computer Use 有什么优势？

同一台 Apple Silicon 机器、同一个原生纯画布 0-AX 游戏窗口（`1000×600`）、同一份 3 条中文黑盒用例（[examples/game-qa-cases.md](examples/game-qa-cases.md)），4 家云端视觉模型分别在 **ZeroFrame** 与 **Computer Use（`cua-driver 0.73.7`）** 上同台实测（完整数据见 [docs/comparison.md](docs/comparison.md)）：

| 维度 | **ZeroFrame** | **Computer Use (`cua-driver` / 传统 HTTP CUA)** | 差距 |
|---|---|---|---|
| **热流抓屏延迟 (p50)** | **`1.45–3.09 ms`**（常驻 ScreenCaptureKit / WGC D3D11） | `72.89 ms`（`cua-driver`）/ `300–500+ ms`（HTTP CUA） | **快 23.6×–51×** |
| **单帧视觉负载** | **`~180 KB`**（28px 对齐 JPEG，0 AX 树噪音） | `1,030 KB`（PNG + AX JSON） | **小 5.7×** |
| **工具 Schema 固定开销** | **`~440–880 tokens`**（12 个精简 MCP 工具 / DSL） | `~17,500+ tokens`（`70 KB` 25 工具 Schema） | **省 20×–40×** |
| **4 家同模型游戏全套通过率** | **4/4 模型 100% 通过**（`0.2–2.0 px` 精度） | **0/4 模型通过**（缺疾跑按住、缺 3D `aim`、坐标错配） | **100% vs 0%** |
| **3 条用例总耗时 & Token** | **`11.58 s` / `13.4k tokens`**（`qwen3.6-flash`）；DSL 回放 **`0 token`** | `49.6–77.2 s` / `64k–83k tokens`（含完整会话 Schema 达 **8×–13×**） | **快 1.7×–4.6× · 省 4.8×–13×** |
| **游戏专项输入与 QA 能力** | `hold w+shift 1500`、`aim` 3D 相对视角、Win 硬件 `ScanCode`、macOS 零 250ms 静默期、`wait_change`/`wait_stable`、崩溃/冻帧监测、HTML/JUnit 报表 | 仅通用点按/热键；无持续组合键、无 3D 相对视角、无 ScanCode、无视觉判稳与 QA 报表 | **游戏黑盒原生支持** |

> **怎么选**：测游戏 / GPU 画布 / 跑 `.md` 或 CI 回归 / 追求极速和低 Token → **用 ZeroFrame**（默认先在后台运行，尽量不占用你的鼠标键盘）；需要读取网页 DOM 或办公软件控件树做表单自动化 → **用浏览器自动化或 AX/CDP 类 Computer Use**。

---

## 3. 如何使用 & 接入各种 Agent

### 3.1 安装（一行命令）

**Windows**（PowerShell）：
```powershell
irm https://raw.githubusercontent.com/fpgames/zeroframe/main/install.ps1 | iex
```

**macOS**（Apple 芯片）：
```bash
curl -fsSL https://raw.githubusercontent.com/fpgames/zeroframe/main/install.sh | sh
```

再跑一次同样的命令就是升级。脚本会核对下载文件的校验值，对不上就不安装。也可以到 [GitHub Releases](https://github.com/fpgames/zeroframe/releases/latest) 手动下载，或从源码编译（Rust 1.88+）：`cargo build --release -p zeroframe-cli`。

### 3.2 接入 AI 助手（一行命令，免 API Key）

```bash
zeroframe setup
```

它会找到这台电脑上装了的助手，把 ZeroFrame 加进去：**Claude Code、Codex、Cursor、VS Code、Windsurf、Claude Desktop、Gemini CLI、Qwen Code、OpenCode**。重启助手后，直接说「用 zeroframe 列出窗口，截一张给我看」就行。

- 只加某几个：`zeroframe setup codex cursor`；先看看会动哪些：`zeroframe setup --list`；撤掉：`zeroframe setup --remove`。
- 只加自己这一条，别的设置不动；改之前会在旁边留一份原文件（`*.before-zeroframe`）；看不懂的文件不改，只告诉你该加什么。
- 其他支持 MCP 的助手，把这段填进它的配置：
```json
{ "mcpServers": { "zeroframe": { "command": "zeroframe 的完整路径", "args": ["mcp"] } } }
```

**助手不支持 MCP，只能跑命令？** 一样能用：让它先运行 `zeroframe guide` 看用法，或把 [skills/zeroframe](skills/zeroframe/SKILL.md) 放进它的 Skill 目录。

### 3.3 不用 AI 助手，直接敲命令

```bash
zeroframe windows                                                   # 列出窗口，拿 window_id
zeroframe observe --window-id 15349 --out shot.jpg                  # 截图
zeroframe act --window-id 15349 --out after.jpg "click 500 620"     # 点一下，再截图看结果
zeroframe suite cases.md --window "My App" --model codex-cli:default --trace-dir runs   # 跑写好的用例
zeroframe doctor                                                    # 不好用时先查权限和窗口
```

标准输出只有 JSON，方便脚本读取。做成了退出码是 0；动作没执行成、用例没通过（包括"未能证实"）都不是 0，原因写在标准错误里。`act -` 可以从标准输入读多行动作。

#### 远程 / 容器 / HTTP Agent（Streamable HTTP + Bearer 鉴权）
```bash
export ZEROFRAME_MCP_TOKEN="replace-with-random-secret"
zeroframe mcp --http 127.0.0.1:8766
# 接入端点：POST http://127.0.0.1:8766/mcp  Header: Authorization: Bearer <token>
```
能调用它的人就能操作这台电脑，所以监听别的电脑能连到的地址（如 `0.0.0.0`）时必须设 token，否则拒绝启动。只监听本机、又没设 token 时，只接受本机程序的请求，浏览器里的网页调不动。

---

### 3.4 接入后在 Agent 里怎么调用？

#### 给用户：直接用自然语言下指令

接入完成后，在 Claude Code / Codex / Cursor 里直接说人话即可：

- **探索试玩**：「用 zeroframe 查一下窗口列表，绑定 `MyGame`，点开始游戏进大厅，按住 W+Shift 跑 1.5 秒并右转视角，截图确认画面正常」
- **多开精确绑定**：「先用 `desktop_windows` 看所有同名游戏窗口，用 `window_id` 绑定第 2 个窗口后截一帧」
- **边干活边测**：「只用后台模式跑 `examples/game-qa-cases.md`，跑完告诉我结果」（说了“只用后台模式”就绝不碰你的鼠标；不说的话，遇到不认后台输入的游戏会短暂借用一下前台）
- **一键跑黑盒测试集**：「调用 `desktop_suite` 对 `MyGame` 运行 `examples/game-qa-cases.md`，告诉我哪些用例失败和 HTML 报告路径」

#### 给 Agent：标准 4 步 MCP 调用流程（最小 Token 闭环）

Agent 接入 ZeroFrame 后，按以下 4 步即可零失误驱动任何游戏或桌面窗口：

```jsonc
// 1. 查窗口，拿唯一的 window_id（标题可能重名，window_id 不会）
desktop_windows({})

// 2. 绑定目标窗口：整个会话锁定这一个窗口，后续坐标都是它的 0..1000 归一化坐标
//    默认 auto：先在后台操作，不碰用户的鼠标和焦点；窗口确实不认后台输入时才短暂借用前台
//    绝不能碰用户的鼠标时，再加 "mode": "background"
desktop_set_mode({ "window_id": 15349 })

// 3. 看一帧（< 5 ms 热流取帧，返回 JPEG + 脏区 + 坐标映射）
desktop_observe({})

// 4. 一次批量执行多条 DSL 动作，并自动等画面稳定后返回新截图（减少来回轮次）
desktop_act({
  "actions": "click 500 633\nwait_change 5000\nwait_stable 2000\nhold w+shift 1500\naim 160 0 10\npress space",
  "observe_after": true
})
```

如果用户直接给了 `.md` / `.txt` / `.yaml` 黑盒测试用例，Agent 也可以一次委托跑完并拿结构化报告：
```jsonc
desktop_suite({
  "suite_path": "examples/game-qa-cases.md", // 或直接传 "text_cases": "## 用例1\n1. 点击开始..."
  "window_title": "MyGame",
  "trace_dir": "runs/qa"
})
```

#### 全部 12 个 MCP 工具速查

| 工具名 | 常用参数 | 作用 |
|---|---|---|
| `desktop_windows` | `{}` | 列出窗口的 `window_id`、`pid`、`app_name`、`title`、`bounds`、`is_minimized` |
| `desktop_set_mode` | `window_id` / `window_title` / `mode` / `trace_dir` | 锁定窗口、设置追踪目录或切换模式（`auto` 默认，后台优先 / `background` 只用后台 / `foreground` / `dry_run` / `guide`） |
| `desktop_observe` | `window_id` / `window_title` / `inspect_ui` | 毫秒级抓一帧 JPEG（游戏默认 `inspect_ui: false` 保持 0 AX 开销） |
| `desktop_act` | `actions` / `coord_space` / `observe_after` | **核心工具**：单次批量执行多行 DSL，支持 `observe_after: true` 自动判稳返图；返回 `screen_changed`（`null` 表示说不准，要看图），改用前台时返回 `degraded_to_foreground` |
| `desktop_wait_change` | `mode` (`change` \| `stable`), `timeout_ms` | 用 256×160 亮度网格等加载结束或动画稳定，返回最新画面 |
| `desktop_checkpoint` | `label` | 保存带标签的 QA 关键帧截图到 `trace_dir` |
| `desktop_inspect` | `x`, `y`（可选） | 按需查询 macOS AX / Windows UIA 控件树（仅测普通桌面 App 时使用） |
| `desktop_suite` | `suite_path` 或 `text_cases`, `window_title`, `model`, `review_model`, `review_mode`, `duplex` | 跑多用例 `.md`/`.txt`/`.yaml` 黑盒套件（AI 用例按 `[duplex]` 自动启用双工视频流），生成 HTML 时间线 + JUnit XML + Token 统计 |
| `desktop_run_task` | `task`, `window_title`, `model`, `review_model`, `review_mode`, `duplex`, `max_steps` | 一次委托完整多步/游戏试玩给本地闭环（自动走 `[duplex]` 双工视频流 + ClickGuard + 独立复核，无双工时无缝兜底），立即返回 `task_id` |
| `desktop_task_status` | `task_id`, `wait_seconds` | 查询或阻塞等待自主任务结果、异常与报告 |
| `desktop_status` | `{}` | 查看权限、绑定目标、就绪模型（不抓屏） |
| `desktop_stop` | `{}` | 紧急停止开关：正在执行的、排队等着的、后台任务都停下，不用等前面的做完（正在 `hold` 的键要按够时间才松开） |

#### 推荐：直接粘进 `CLAUDE.md` / `AGENTS.md` / Cursor Rules 的 Agent 提示片段

<details>
<summary>点击展开：复制 6 条规则，让你的 Agent 第一次调用就走最优路径</summary>

```markdown
## 使用 ZeroFrame MCP 操控桌面 / 游戏窗口规则
1. 操作前先调 `desktop_windows` 确认目标窗口，优先用 `desktop_set_mode({ "window_id": <id> })` 精确绑定。
2. 坐标默认是目标窗口内的 `0..1000` 归一化坐标（左上 `0 0`，右下 `1000 1000`），禁止换算成屏幕原始像素。
3. 游戏或纯画布窗口不要开 `inspect_ui`，直接用 `desktop_observe` 看图。
4. 尽量把连续动作合并在一次 `desktop_act` 的 `actions` 里（换行分隔），加 `wait_change` / `wait_stable` 替代写死等待，并传 `"observe_after": true` 省掉额外的抓屏轮次。
5. 游戏疾跑/蓄力用 `hold w+shift 1500`，3D 镜头转动用 `aim <dx> <dy> <steps>`，不要用 `drag` 模拟 FPS 视角。
6. 用户说别碰鼠标时，先 `desktop_set_mode({ "mode": "background" })`；否则保持默认 `auto`。`screen_changed` 不是 `true` 时先看图，不要直接重发同一个动作（可能会点两次）；要全程用 `foreground` 先征得用户同意。
```

</details>

---

### 3.5 跑测试用例和自主试玩

#### A. 跑自然语言 Markdown / 纯文本黑盒用例（推荐）

直接用中文/英文写测试用例（完整示例见 [examples/game-qa-cases.md](examples/game-qa-cases.md)）：

```markdown
# 游戏黑盒测试用例集
窗口: MyGame
重试: 1

## 用例1：标题画面进入大厅
1. 点击「开始游戏 / PLAY」按钮
2. 等待加载动画完全结束
预期：成功进入游戏大厅，无黑屏、闪退或报错弹窗

## 用例2：疾跑、转视角与跳跃
1. 按住 W+Shift 向前疾跑 1.5 秒
2. 向右转动 3D 镜头并按空格跳跃一次
预期：角色位移与视角均正常变化，画面无冻帧
```

一条命令运行并自动生成报告：

```bash
# macOS / Linux 风格（Windows PowerShell 用 $env:DASHSCOPE_API_KEY="..." 和 .\zeroframe.exe）
export DASHSCOPE_API_KEY="你的百炼 Key（普通 sk- 或 Token Plan sk-sp- 均自动支持）"
zeroframe suite examples/game-qa-cases.md --window "MyGame" --model qwen:qwen3.8-flash --trace-dir runs/qa
```

也支持不建文件直接 `--text` 内联运行：

```bash
zeroframe suite --window "MyGame" --model doubao:doubao-seed-2-2-turbo-261215 --text "
## 商城冒烟
1. 点击商城按钮打开弹窗，确认商品价格正常渲染
2. 按 ESC 返回大厅
预期：大厅正常渲染，无报错或闪退
" --trace-dir runs/shop
```

**前置条件与步骤核对**：只写"预期"时，复核只看结果。用例还要求"用指定账号登录"或"从某个入口进入"时，把它写成前置条件，或打开步骤核对，复核会逐条确认真的做过、顺序也对：

```markdown
核对步骤: 是

## 用例3：切换账号进入训练场
前置条件：
- 使用账号 test02 登录（不是上次保存的账号）
步骤：
1. 在登录页把账号换成 test02
2. 从选人页进入训练场
预期：
- 进入训练场
```

YAML 里对应 `preconditions:` 和 `check_steps: true`（可写在套件或单个用例上）。复核员只看到截图、步骤号、引擎测得的"与上一张相比画面变了多少"和实际发出的输入，看不到测试模型自己起的检查点名和总结。

模型常在一次回复里填完账号就点进入。这时引擎会在点击前多留一张"刚输完字"的截图，复核能看到填好的内容，不会只看到输入框里的旧账号；如果输完字画面没有变化，就不留这张图。

**用例用平常的话写就行**：复核看的是这条要求的目的有没有达到，不逐字对。换一种方式做到也算，除非用例要测的就是那种方式。它只看得到截图和引擎发出的输入，画面上看不出来的东西（比如系统设置、后台数据）会答"不确定"。

#### 通过、失败、未能证实

测试模型说"做完了"或"失败了"都不直接算数，要由复核看过截图再定：
- **通过**：每一条都有截图证明。
- **失败**：复核在截图里看到软件确实不对，或引擎测到闪退、卡死。
- **未能证实**（`NOT CONFIRMED`，JSON 里 `inconclusive: true`，JUnit 里算 error 不算 failure）：不算通过，但也没有证据说是软件的错，需要人看一眼。比如测试没做对、步数用完、模型接口断了，或者截图本来就看不出来。

复核一旦认定是软件的错，这一轮当场结束，不让测试模型继续操作把错误盖过去。如果是测试模型自己点错、漏做就报失败，复核会指出错在哪，退回去让它改正或重做，最多两次。复核明确说截图没法判断的，或同样的几条连续两次都只是"看不出来"，就不再要求测试模型继续试，直接记为未能证实。命令行对"失败"和"未能证实"都返回非零退出码。

**点击前核对**：模型看图到真正点击之间，画面可能已经变了，比如上一下点击打开了下拉框、突然弹出面板、窗口被改了大小。引擎会在点击前再看一眼目标位置：窗口只是挪动就跟着点，目标变了就先不点，让模型重新看图。
- 默认每次点击都核对。同一次回复里换位置接着点时，最多多等 0.3 秒，因为前一步的结果模型还没看到。
- 完全不拦（连点要求极快的游戏）：`点击确认: 关` / `click_guard: false` / `--no-click-guard`。

它只核对点击前的画面，不判断点了有没有效果。

**换一个模型来判结果**（`复核模型: codex-cli:default` / YAML `review_model` / 命令行 `--review-model` / 配置文件 `review_model` / 环境变量 `ZEROFRAME_REVIEW_MODEL`）：默认由操作游戏的模型自己复核。指定后，操作还用原来的快模型，过没过由另一个模型看截图决定。推荐用已登录的 Codex 订阅来判：一次运行只启动一个 Codex，中途保持打开，跑完自动退出。判结果时 Codex 默认多想一会儿（medium），操作时少想（low）；`ZEROFRAME_CODEX_EFFORT` 可以统一改。

**复核方式**（`复核: 细看` / YAML `review: close_look` / 命令行 `--review close_look` / 配置文件 `review_mode` / 环境变量 `ZEROFRAME_REVIEW_MODE`）：
- `describe`（默认）：复核员先逐张写出每张截图是什么页面、能读到什么字，再下结论。截图多时分成几张大图给它看，小字也能认；不增加额外轮次。
- `close_look`：在 `describe` 基础上，把判断引用的截图连同前后各一张单独放大，让模型重新判一次这条要求，并且不告诉它第一次的结论。要求里有几件事就逐件回答，有一件没证明就不算通过。预期结果和最后一步还会带上整轮的最后一张图。两次都通过才算通过；第一次判失败、第二次却认为已满足的，改为"不确定"；第一次就说"不确定"的不再重判。每条最多多一次模型调用。
- `standard`：精简一次复核（不要求先逐张描述）。

每次复核的完整提示词和回复都存在 trace 目录的 `stepNNN_verify.txt`，给复核看的每张图存为 `stepNNN_verify.jpg`、`_2`、`_3`。

模型接口短暂出错（断线、限流、5xx）时，同一请求会在 1 秒、3 秒后各重发一次，不会因为一次断线就中止整个用例；密钥错误、请求格式错误等不会自行恢复的错误不重发。

**离线重判已有的实跑**：`zeroframe review <run目录> --model gemini:gemini-3.8-flash --review close_look [--suite 用例文件 --case 用例名] [--repeat 3] [--out 输出目录]`。它从 `trace.jsonl` 和保存的截图还原当时的复核（截图、步骤、发出的输入），不用游戏就能换模型或复核方式重判；加 `--prompt-only` 只打印还原出的内容，不调模型。

跑完在 `runs/qa/suite-*/` 下直接打开：
- **`suite-report.html`**：单文件可视化时间线（内嵌关键帧截图 + Token 消耗面板）
- **`suite-report.json`** & **`junit.xml`**：CI 流水线直接采集

#### B. 跑确定性 DSL / YAML 回归（0 Token，适合高频 CI）

```bash
zeroframe exec examples/game-smoke-test.dsl --window "MyGame" --trace-dir runs/smoke
zeroframe suite examples/game-qa-suite.yaml --window "MyGame" --trace-dir runs/ci --junit runs/junit.xml
```

> **选窗口**：`--window "MyGame"` 按标题/程序名匹配，重名时会报错并列出候选；多开时用 `zeroframe windows` 查到 `window_id` 后改用 `--window-id 15349`（或 `--pid`）。

#### C. 单句自主试玩 & `[duplex]` 全双工视频流统一入口

`zeroframe run`、`zeroframe suite` 和 MCP `desktop_run_task` / `desktop_suite` 共享同一套 `[duplex]` 配置：只要配了支持视频流的 Key（Gemini / 豆包 / 通义千问 / OpenAI）或自定义 `[duplex].ws_url`，默认 `enabled = "auto"` 会**把你绑定的那个窗口一直直播给 AI**（画面有变化马上发，没变化也至少每秒一张；AI 思考或操作时照样直播，画面大变就让它重新看；每秒张数不超过服务商上限，Gemini 和通义千问是 1 张；`stream_keepalive_ms = 0` 可改成只在变化时发，更省），并带 ClickGuard 防误点，并自动用静态视觉 `model` / `review_model` 做独立复核；未配置或网关不支持 WebSocket 时无缝回退到普通流式模型 / 免 Key 订阅 CLI。

```bash
# 统一入口：自动按 config.toml 选用全双工视频流或普通/免 Key 订阅模型
zeroframe run "完成新手引导并打开设置页检查音量开关" --window "MyGame"

# 单次覆盖：强制走全双工视频流（--duplex）或强制走普通流式（--no-duplex）
zeroframe run "选英雄并进入战斗" --window "MyGame" --duplex --review close_look

# 也可直接调用底层 realtime 子命令（自动复用 config.toml 密钥、ClickGuard 与独立复核）
zeroframe realtime "完成新手战斗并返回主界面" --provider gemini-live --window "MyGame"
```

---

## 4. 动作 DSL 速查表

所有绝对坐标默认采用目标窗口的 **`0..1000` 归一化坐标**（与窗口分辨率、Retina 2x、Windows DPI 缩放完全无关）：

| 指令 | 示例 | 说明 |
|---|---|---|
| `click` / `double` / `right` / `middle` | `click 500 620` | 鼠标点击（支持单击/双击/右键/中键） |
| `move` | `move 300 400` | 平滑移动光标 |
| `drag` | `drag 200 500 700 500 250` | 在指定毫秒内从起点拖拽到终点 |
| `aim` / `move_rel` | `aim 180 -20 10` | **3D 相对视角位移**（dx, dy, 分步数），不按左键 |
| `scroll` | `scroll down at 500 500` | 滚轮滚动（`up`/`down` 或整数格数） |
| `type` | `type "测试角色_01"` | 极速 Unicode / 中文输入 |
| `press` | `press esc`、`press ctrl+shift+r` | 单键或组合快捷键（前台模式下 Windows 走硬件 ScanCode） |
| `hold` | `hold w+shift 1500` | **持续按住单键或组合键 N 毫秒**（跑动/疾跑/蓄力） |
| `key_down` / `key_up` | `key_down w` / `key_up w` | 显式按下 / 抬起 |
| `wait` | `wait 500` / `wait 0.5s` | 等待。AI 闭环里，本轮回复还没发出任何输入前的等待可抵扣模型思考时间；输入之后的等待一律按实际时长 |
| `wait_change` | `wait_change 8000` | 等上一个输入真的让画面变了（如加载条结束/界面切换）；画面自己的背景动画不算，超时会明确报 `TIMED OUT` |
| `wait_stable` | `wait_stable 3000` | 等过场/弹窗动画播完；一直循环的背景动画视为已稳定 |
| `checkpoint` | `checkpoint "boss_room"` | 截取并保存带标签的 QA 关键帧；截不到或存不下图就算失败，不算到达 |
| `assert` | `assert "背包已打开"` | 只记录为「模型自述、未核验」，报告和 JUnit 里单独标出，**不算通过** |
| `fail` / `done` | `done "冒烟通过"` | 结束用例。AI 闭环里的 `done` 不能和输入写在同一回复；收到后把过程中的关键截图（每个不同页面至少一张，同一页面有明显状态变化、或回到同一页面时内容换了（如换了英雄）都留，放不下时先留流程后段的；检查点的截图优先；平时最多 9 张，页面多时最多 12 张，逐张描述的复核方式最多 20 张，重复画面合并，按时间编号）连同当前画面交给复核，每条前置条件、核对步骤和预期都要写明由哪几张截图证明、依据是什么，全部确认才算通过；`fail` 也一样要复核，不会直接算软件的错；没依据、没引用截图、前后矛盾、引用的几张图其实是同一画面、或步骤顺序颠倒都不算（离开又回到的同一页面，算它哪一次出现都行）。没通过就把缺的项写回历史继续（最多核对 3 次），结果分三种，见「[通过、失败、未能证实](#通过失败未能证实)」 |

---

## 5. 模型速查、边界说明与高频排查

### 5.1 常用模型与免 Key 配置速查

运行 `zeroframe providers` 可看全部 21+ 供应商；也可执行 `zeroframe init` 生成 `~/.config/zeroframe/config.toml`（模板见 [examples/config.toml](examples/config.toml)）。以下为实测最推荐的 6 种组合：

| 方案 | 环境变量 / 前置 | `--model` 参数示例 | 特点 |
|---|---|---|---|
| **阿里百炼（推荐·最快）** | `DASHSCOPE_API_KEY`（支持普通 `sk-` 与 Token Plan `sk-sp-` 自动路由） | `qwen:qwen3.8-flash` / `qwen:qwen3-vl-plus` | 实测 3 用例 `11.6–13.9 s`，自动关闭思考链 |
| **火山方舟豆包（推荐·最准）** | `ARK_API_KEY` | `doubao:doubao-seed-2-2-turbo-261215` | 实测 `0.2 px` 点击精度，自动关闭思考链 |
| **Google Gemini** | `GEMINI_API_KEY` | `gemini:gemini-3.8-flash` | 实测 `0.2 px` 精度，原生 `0..1000` 空间 |
| **Codex / Claude 个人订阅** | 本机已登录 `codex` 或 `claude` CLI | `codex-cli:default` / `claude-cli:sonnet` | **¥0 API 费**，直接复用现有订阅 |
| **本地 Ollama** | 启动 Ollama 并拉取视觉模型 | `ollama:qwen3-vl:8b` | 完全离线、数据不出内网 |
| **任意 OpenAI 兼容网关** | `ZEROFRAME_CUSTOM_BASE_URL` + `ZEROFRAME_CUSTOM_API_KEY` | `custom:你的模型名` | 接 vLLM / 企业网关 / 自建代理 |

### 5.2 后台运行、不抢焦点与重名窗口

- **会抢我的鼠标键盘吗？** 默认不会。ZeroFrame 默认是 **`auto` 模式（后台优先，按需降级）**：所有点击、按键、输入先走纯后台直达绑定窗口，鼠标光标不动、键盘焦点和当前窗口不变；只有当窗口在 2 秒内毫无反应、之前也从没对这类后台输入有过反应时，才自动降级为短突发前台模式——仅在注入动作的 ~200 ms 内短暂借用焦点，立刻归还你原来的窗口与鼠标位置，并在你移动鼠标超过 64 px 或切走窗口时立即让权。如需绝对禁止降级，可加 `--background`。
- **游戏窗口在后台能测吗？**
  - **被其他窗口挡住**：能，照常截图和操作。
  - **已最小化**：能。绑定时会在后台把它恢复出来，并放在你正在用的窗口后面，不会盖住你。
  - **在另一个桌面 / Space、或另一个空间里全屏**：系统不会渲染它，请先切回当前桌面。
- **窗口重名会串吗？** 不会。
  - 按标题绑定时：完全同名优先于部分匹配（不会误选标题里提到游戏名的浏览器页面）；仍有多个窗口命中时**直接报错并列出全部候选的 `window_id`**，绝不瞎猜。
  - 绑定后整个会话**锁定这一个窗口**（窗口 ID + 进程）：之后再开同名窗口不受影响；游戏自己重建窗口时只会跟随同一个进程；游戏退出则报「找不到窗口」，不会转去操作别的同名窗口。
  - 多开时用 `zeroframe windows` / `desktop_windows` 查 `window_id`，再用 `--window-id <id>` 或 `desktop_set_mode({ "window_id": <id> })` 绑定。
- **什么时候需要前台模式？** 有些软件只认真实的鼠标键盘，后台发送的输入它看不到：不少游戏（直接读硬件输入，或一失去焦点就自动暂停）、部分反作弊，以及 Windows 的一些新式应用（如自带计算器）。正式跑之前先试点一下，画面有反应再用后台。如果画面自己一直在动，分不清是不是点击起了作用，会返回 `screen_changed: null` 并说明，不会当成有反应。自动测试时如果从头到尾都没有反应，会停下并报「未能证实」，写明原因，不会当成游戏卡死。自己能打测试包的游戏，可以装上输入接口，照样在后台测（见下一条）。其他情况下 `desktop_act` 会返回 `screen_changed: false` 和提示，改用 `--foreground` 或 `desktop_set_mode({ "mode": "foreground" })`：它会接管真实鼠标键盘并把游戏切到前台，运行期间请不要动鼠标。
  - 前台模式每次输入前都会确认游戏窗口在最前、点击位置没被别的窗口挡住；系统拒绝切换或位置被挡时**不发送任何输入**，直接停下并报告（`Stopped for safety: input not sent …`），绝不会把按键打进别的程序。
- **自己的游戏不认后台输入，怎么在后台测？**（Windows）给测试包装上输入接口：Unity 项目把 [`connectors/unity/ZeroFrameInput.cs`](connectors/unity/ZeroFrameInput.cs) 放进去，打开发构建，用 `-zeroframe-input` 参数启动即可，ZeroFrame 会自动找到它，不用配置。点击和按键从游戏内部送入，窗口被挡住也行，和你的鼠标键盘互不影响。其他引擎可按 [输入接口协议](docs/input-connector.md) 自己接。正式包里不会有这个接口。

### 5.3 高频排查

- **macOS 抓屏报权限拒绝或点击没反应**：在「系统设置 → 隐私与安全性」里给终端（或宿主 Agent 应用）同时授予**屏幕录制**和**辅助功能**权限，然后重启应用。
- **Windows 游戏收不到按键或点击**：若游戏以管理员权限启动（受 UIPI 保护），请用**「以管理员身份运行」**打开 PowerShell 或宿主 Agent 再运行 `zeroframe.exe`。若游戏不是管理员启动、画面却始终没反应（`screen_changed: false`），说明它只读硬件输入，改用前台模式（见 5.2）。
- **提示「N windows match」**：有多个窗口同名，按提示里的 `window_id` 改用 `--window-id` 绑定。
- **想先无侵入预演流程**：CLI 加 `--dry-run`（仅规划不发真实键鼠）或 `--mock`（全内存模拟）；MCP 调 `desktop_set_mode({ "mode": "dry_run" })`。

---

## 开源许可

双许可：**MIT**（[LICENSE-MIT](LICENSE-MIT)）或 **Apache-2.0**（[LICENSE-APACHE](LICENSE-APACHE)）。
