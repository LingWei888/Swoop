<div align="center">

<img src="apps/swoop-desktop/assets/icons/swoop-butterfly.svg" width="80" height="80" alt="Swoop Logo" />

# Swoop

### 开源、本地优先的下一代桌面操控 AI 助手（Computer-Use Agent）

**开口说或打字下达意图——Swoop 实时看懂你的屏幕，不抢鼠标地精准操作桌面，用屏幕标注实时指引教学，并在本地硬安全策略守护下将视觉操控与 MCP 工具深度融合。**

[![Website](https://img.shields.io/badge/官方网站-swoop.autos-0EA5E9.svg)](https://swoop.autos/zh/)
[![CI](https://github.com/LingWei888/Swoop/actions/workflows/ci.yml/badge.svg)](https://github.com/LingWei888/Swoop/actions/workflows/ci.yml)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-lightgrey.svg)](#快速开始)
[![Built with Rust](https://img.shields.io/badge/built%20with-Rust%202024%20%7C%20Direct2D%20%7C%20WebView2-orange.svg)](#架构设计)
[![License: MIT](https://img.shields.io/badge/License-MIT-green.svg)](LICENSE)

[English](README.md) | 简体中文 | [繁體中文](README_ZH-TW.md) | [日本語](README_JA.md) | [한국어](README_KO.md) | [Türkçe](README_TR.md) | [Русский](README_RU.md) | [Deutsch](README_DE.md)

**[官网下载 (swoop.autos)](https://swoop.autos/zh/#download) · [界面预览](#界面预览) · [为什么选择 Swoop？](#为什么选择-swoop) · [功能特性](#功能特性) · [架构设计](#架构设计) · [快速开始](#快速开始) · [安全与隐私](#安全与隐私) · [常见问题](#常见问题)**

<br />

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/overview-dark-zh.png" />
  <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/overview-light-zh.png" />
  <img src="docs/screenshots/overview-dark-zh.png" alt="Swoop 控制中心工作台" width="92%" />
</picture>

<sub>Swoop 桌面端控制中心（Native Rust + WebView2）——自动适配 GitHub 深色 / 浅色外观</sub>

</div>

## 界面预览

| **多模型通道与自动探测** | **语音识别与 Live-WebRTC 实时协作** |
| :---: | :---: |
| ![多模型通道](docs/screenshots/providers-dark-zh.png) | ![语音与实时协作](docs/screenshots/voice-dark-zh.png) |
| 一键切换 ChatGPT OAuth、OpenAI、Claude、DeepSeek、Gemini 与本地 Ollama，密钥经 Windows DPAPI 加密封存 | 内置系统免配置语音识别，同时支持 Whisper 转写与 OpenAI Realtime WebRTC 实时看屏协作 |
| **混合 MCP 服务器与 Skills** | **本地硬安全策略与隐私护栏** |
| ![Skills 与 MCP](docs/screenshots/skills-dark-zh.png) | ![安全护栏](docs/screenshots/policy-dark-zh.png) |
| 无缝挂载 Stdio / HTTP MCP 工具并编写声明式 TOML Skills，确定性任务百毫秒直达 | 代码层强制拦截密码管理器、敏感窗口强确认、高危命令拦截与单会话费用预算上限 |

<details>
<summary><strong>展开更多截图：会话记录、30 天用量与脱敏审计日志</strong></summary>
<br />
<p align="center">
  <img src="docs/screenshots/sessions-dark-zh.png" alt="Swoop 会话与用量统计" width="90%" />
</p>
</details>

## 为什么选择 Swoop？

实时交互式桌面 AI 助手已经证明了多模态模型可以像人一样看懂屏幕并操作各类软件。但现有方案往往迫使用户做出妥协：闭源工具把你锁死在单一云厂商；纯视觉点击面对一条 API 或 MCP 就能毫秒级完成的任务却慢吞吞地反复点鼠标；仅靠提示词“删除前先询问”也缺乏真正的技术安全边界。

**Swoop** 从底层使用 Rust 打造，提供一款**极速、可控、开源透明**的桌面操控助手：

- **语音与文字双控，中途随时改口** — 纯 Rust 本地 VAD（含 300ms 开口前预缓冲）、Whisper 语音转写、7 语种急停/改口/确认短语识别，以及中途改口机制（新指令到来瞬间作废旧动作队列并转向）。
- **永不抢鼠标，用户主权第一** — 非抢占式指针租约（Pointer Lease）仅在点击瞬间借用光标并完整补偿物理位移，支持悬停菜单泊车；用户一动键鼠立刻让权暂停（支持停手自动续做），连按两次 `Esc` 触发 `<50ms` 硬件级紧急制动。
- **自由拖拽悬浮球 + 草稿永不丢失** — 设置 `WDA_EXCLUDEFROMCAPTURE`（截屏永不自拍）的轻量悬浮球，支持多屏自由拖拽与位置记忆；输入框接入 SQLite WAL 持久化，切窗失焦或意外重启绝不丢字。
- **屏幕标注与教学模式** — 鼠标穿透透明叠加层实时绘制目标高亮环与步骤气泡，内置纯本地滚动追踪器；支持只标不点的教学 / 演练（Teach / Dry-Run）模式。
- **视觉为主，MCP 与 Skills 混合提速** — 融合多屏高 DPI 2x 精确放大、点击前局部视觉核对、可选 Windows UIA 控件吸附与 20 秒抗动态壁纸瞬时弹窗缓存，同时原生集成 Stdio / HTTP MCP 客户端与声明式 Skills 工作流。
- **模型无关，多服务商容灾** — 原生支持 OpenAI（Chat Completions & Responses）、Anthropic Messages、DeepSeek、兼容中转站及本地 Ollama / vLLM，内置协议自动探测（`swoop probe`）与熔断故障转移路由器。
- **纵深防御与上传前隐私脱敏** — `swoop-policy` 本地强制执行应用黑白名单、高危 GUI 与 MCP 工具强确认、截屏上传前敏感窗口黑盒遮罩、OS 原生加密凭据库（Windows DPAPI / macOS Keychain / Linux `0600`）与每日脱敏 JSONL 审计日志。

## 功能特性

### 核心子系统能力一览

| 子系统 | 核心能力 |
| --- | --- |
| **核心编排** (`swoop-core`) | 确定性状态机、规划 → 隐私脱敏 → 策略 → 视觉核对 → GUI/MCP 混合执行循环、中途改口重规划、人工接管停手自动续做、防死循环与 JSONL 审计落盘 |
| **硬安全策略** (`swoop-policy`) | 进程黑/白名单、敏感窗口标题强确认、破坏性热键拦截、MCP/CLI 工具黑名单与高危命令参数拦截（`rm -rf` / `Remove-Item` / `git push --force` 等）、步数与会话预算熔断 |
| **视觉与隐私** (`swoop-vision`) | 多屏异构 DPI 坐标映射、模型网格自适应缩放（`OpenAI` / `Anthropic 1568px` / `DeepSeek 42×42` / `Economy`）、SIMD JPEG 编码、2x 精确放大裁剪、点击前局部视觉核对、本地边缘特征滚动追踪、上传前敏感窗口黑盒遮罩与 20 秒抗动态壁纸瞬时弹窗缓存 |
| **语音与改口** (`swoop-voice`) | 7 语种急停/改口/确认短语识别、带 300ms 预缓冲的纯 Rust 本地 VAD、`cpal` 麦克风枚举与实时测音、Whisper HTTP 转写客户端与 `SteeringController` |
| **多模型网关** (`swoop-models`) | OpenAI Chat Completions & Responses、Anthropic Messages、DeepSeek / Ollama / 自定义兼容适配器、自动协议与能力探测（`probe_provider`）及熔断故障转移路由（`FailoverOperatorModel`） |
| **混合 MCP 与 Skills** (`swoop-tools`) | 统一 GUI + 标注 + MCP 动作协议、JSON-RPC 2.0 `StdioMcpClient` 与 `HttpMcpClient`、`ToolRegistry` 与声明式 TOML `Skills` 自动匹配 |
| **跨平台后端** (`swoop-platform`) | 原生 **Windows**（Per-Monitor v2 DPI、DXGI → GDI 降级截屏、`SendInput` + 安全中文剪贴板输入、指针租约、UIA 控件吸附、`EnumWindows` 隐私扫描、双按 `Esc` 急停钩子）、**macOS**（`screencapture` / AppleScript / System Events）、**Linux**（Wayland `grim` / X11 `scrot` / `xrandr` / `xdotool` / `wmctrl`）与离线 `MockPlatform` |
| **持久化与凭据库** (`swoop-storage`) | SQLite WAL 存储（草稿不丢、历史命令、会话记录、UI 偏好）、TOML 配置与 OS 加密凭据库（Windows DPAPI / macOS Keychain / Linux `0600`） |
| **可观测与审计** (`swoop-telemetry`) | 结构化日志、API Key 自动脱敏、按日轮转 JSONL 审计日志（`audit-YYYY-MM-DD.jsonl`）与防泄露 Crash Panic Hook（`crashes.jsonl`） |
| **桌面端与 CLI** (`apps/`) | 可拖拽多屏悬浮球、失焦留草稿输入框、透明穿透视觉标注层、双向交互嵌入式 **WebView2 控制中心**、完整 `swoop` CLI 与 30 场景基准评测套件（`evals/`） |

### 桌面端交互与双向控制中心

- **悬浮球与系统托盘**：清晰呈现 7 种状态色（空闲 / 聆听 / 规划 / 执行 / 待确认 / 暂停 / 异常），任意拖拽并跨多屏记忆坐标；右键菜单一键切换演练模式、教学模式、停止任务与打开控制中心。
- **零丢失命令输入框**：切窗失焦自动将草稿与光标位置写入 SQLite；按 `Esc` 收起同时保留草稿；`↑`/`↓` 翻阅历史指令；任务运行中再次提交内容自动转为中途改口（Mid-Turn Steering）或急停。
- **嵌入式 WebView2 控制中心**：支持界面内一键切换激活服务商、新增/编辑自定义服务商、将 API Key 直接加密封存进 Windows DPAPI（绝不落盘至 `config.toml`）、一键执行 Auto-Probe 连通探测，并实时查看安全策略、Skills、会话记录与费用估算。

### GUI + MCP + Skills 混合执行

- **确定性任务百毫秒直达**：通过 `ToolRegistry` 挂载 Stdio 或 HTTP MCP 服务器，文件整理、Git 状态、日程与终端操作直接由确定性工具高速完成，无 API 的桌面软件无缝回退纯视觉操控。
- **可复用 Skills 工作流**：内置并支持在 `~/.swoop/skills/*.toml` 扩展声明式技能，命中触发词自动注入 SOP 步骤与首选 MCP 工具。

## 架构设计

Swoop 采用模块化 **Rust Cargo Workspace** 架构，严格隔离核心编排与操作系统底层实现，兼顾跨平台演进与全离线自动化评测：

```text
Swoop/
├── Cargo.toml                  # Workspace 根配置
├── apps/
│   ├── swoop-desktop/          # 悬浮球、持久化输入框、透明标注层与双向 WebView2 控制中心
│   └── swoop-cli/              # CLI 工具（check / run / key / mic / probe / eval / skills / audit / history）
├── crates/
│   ├── swoop-core/             # Agent 状态机、中途改口、视觉核对、隐私脱敏与 MCP 混合循环
│   ├── swoop-policy/           # 本地安全策略引擎（GUI + MCP 工具级拦截与预算熔断）
│   ├── swoop-models/           # OpenAI / Anthropic / 兼容适配器、Auto-Probe 与容灾路由器
│   ├── swoop-tools/            # GUI/标注协议、Stdio/HTTP MCP 客户端、ToolRegistry 与 Skills
│   ├── swoop-vision/           # 多屏 DPI、自适应缩放、2x 放大、核对、滚动追踪、脱敏与环形缓存
│   ├── swoop-voice/            # 本地 VAD、cpal 测音、Whisper 转写与 7 语种急停/改口短语
│   ├── swoop-storage/          # SQLite WAL 存储、TOML 配置与 DPAPI / Keychain / Unix 凭据库
│   ├── swoop-telemetry/        # 结构化日志、密钥脱敏、每日 JSONL 审计与 Crash Hook
│   └── swoop-platform/         # Windows / macOS / Linux 原生后端、指针租约与 MockPlatform
├── evals/                      # 30 场景离线桌面与安全基准评测集
└── scripts/                    # Windows 便携版 Release 打包脚本（路径脱敏 + SHA-256 校验）
```

**核心技术栈**：Rust (Edition 2024, Tokio) · Win32 / Direct2D · 嵌入式 WebView2 · SQLite (WAL) · MCP (JSON-RPC 2.0)

## 快速开始

### 环境要求

- **Windows**：Windows 10 (2004+) / Windows 11 x64（提供完整悬浮球、透明标注层与 WebView2 控制中心体验）
- **macOS / Linux**：原生支持命令行与跨平台后端（Linux 构建音频依赖需安装 `libasound2-dev` 与 `pkg-config`）
- **源码构建环境**：Rust stable `1.89+`（Edition 2024）

### 从源码构建与运行

```powershell
# 克隆仓库
git clone https://github.com/LingWei888/Swoop.git
cd Swoop

# 运行全量 36 项单元与离线集成测试
cargo test --workspace --all-targets

# 运行 30 场景离线桌面与安全基准评测
cargo run -p swoop-cli -- eval

# 检查显示器、麦克风、可见窗口隐私脱敏状态、Skills 与服务商配置
cargo run -p swoop-cli -- check

# 将 API Key 加密存入系统凭据库（Windows DPAPI / macOS Keychain）
cargo run -p swoop-cli -- key set OPENAI_API_KEY sk-你的Key

# 自动探测任意兼容端点的协议格式与识图/工具能力
cargo run -p swoop-cli -- probe https://api.openai.com/v1 gpt-4.1 OPENAI_API_KEY

# 先用安全演练（--dry-run）或教学模式（--teach）验证，确认后再加 --execute 真实执行
cargo run -p swoop-cli -- run --dry-run "帮我整理今天的会议纪要"

# 启动桌面悬浮球、透明标注层与 WebView2 控制中心
cargo run -p swoop-desktop
```

### 构建 Windows 绿色便携版安装包

```powershell
# 自动以路径脱敏参数编译 Release 二进制，附带文档、评测集与 SHA256SUMS.txt 打包至 dist/
.\scripts\package-windows.ps1
```

### 常用 CLI 命令

| 命令 | 说明 |
| --- | --- |
| `swoop check [--mock]` | 检查多屏 DPI、麦克风、前台窗口、隐私遮罩计数、Skills 与模型 Key 状态 |
| `swoop run [--dry-run \| --execute \| --teach] [--provider <名>] <指令>` | 以演练、教学标注或真实执行模式运行桌面任务 |
| `swoop key <set \| status \| delete> <名称> [值]` | 管理 Windows DPAPI / macOS Keychain / Linux `0600` 加密凭据 |
| `swoop mic` | 列出所有麦克风并实时采样默认麦克风 RMS 音量 |
| `swoop probe <地址> <模型> <Key或凭据名>` | 自动探测 OpenAI Chat / Responses 或 Anthropic Messages 兼容性 |
| `swoop eval [scenarios.json]` | 运行 30 场景离线基准与安全防线评分 |
| `swoop skills` | 查看内置与自定义声明式 Skills（`~/.swoop/skills/*.toml`） |
| `swoop audit [数量]` | 查看近期已脱敏的 JSONL 审计日志 |
| `swoop history [数量]` | 浏览 SQLite 中记录的历史会话与预估费用 |
| `swoop update [--json]` | 连接 `https://swoop.autos/latest.json` 检测最新版本与 SHA-256 校验值 |

## 安全与隐私

> [!WARNING]
> 桌面操控类 AI 助手会在本机执行真实的键鼠操作，并将屏幕截图或语音发送至你自行配置的模型服务商。陌生流程请务必先在 `--dry-run` 或 `--teach` 模式下验证。

- **本地优先、零遥测**：不设中心服务器，不收集任何使用遥测，请求仅直连你显式配置的模型服务商与 MCP 服务器。
- **确定性本地强拦截**：默认屏蔽 `1Password`、`Bitwarden`、`KeePass` 等密码管理器；付款/删除窗口、破坏性热键及高危 MCP 命令（`rm -rf`、`Remove-Item`、`git push --force`、`delete*`、`send*`）强制触发人工确认。
- **上传前隐私脱敏**：截屏编码上传前自动扫描可见窗口，将密码管理器、无痕/隐私浏览器与网银窗口直接涂黑遮罩。
- **防 Prompt Injection 隔离**：屏幕画面严格作为不可信观察数据隔离，绝不允许被页面文字篡改用户偏好、安全策略或 MCP 配置。
- **加密凭据与脱敏审计**：密钥通过 OS 原生机制加密保存；每日审计日志（`audit-YYYY-MM-DD.jsonl`）与崩溃报告（`crashes.jsonl`）自动执行密钥脱敏。

完整的安全架构与私密漏洞报告流程请参阅 [SECURITY.md](SECURITY.md)。

## 常见问题

<details>
<summary><strong>Swoop 与闭源桌面 AI 助手有什么不同？</strong></summary>

Swoop 提供同样流畅的实时看屏操控、语音/文字中途改口、屏幕标注教学与瞬时人工接管体验，同时坚持**完全开源、模型无关与本地优先**。你可以把视觉操控与高速 MCP/Skills 工具无缝混合，自由组合云端或本地模型并配置自动容灾，且所有安全拦截与隐私遮罩均在本地代码中硬性执行。

</details>

<details>
<summary><strong>Swoop 会不会和我抢鼠标或键盘？</strong></summary>

不会。非抢占式指针租约（Pointer Lease）仅在鼠标静止时借用光标并补偿物理位移；你一触碰鼠标或键盘 Swoop 立即让权暂停（可选停手后自动重拍续做）；任何时候连按两次 `Esc` 都会在 `<50ms` 内硬件级急停并释放全部按下的修饰键。

</details>

<details>
<summary><strong>支持哪些云端大模型与本地模型？</strong></summary>

原生支持 OpenAI（Chat Completions & Responses API）、Anthropic Messages API、DeepSeek、兼容接口的 Gemini / 通义千问 / 豆包 / OpenRouter，以及本地 Ollama / vLLM。通过 `swoop probe` 或 WebView2 控制中心的 **Probe** 按钮即可一键自动探测任意自定义端点。

</details>

<details>
<summary><strong>为什么要采用“视觉 + MCP”混合架构？</strong></summary>

纯视觉点鼠标通用性极强（能操作任何没有 API 的软件），但在批量文件、Git、日程或终端任务中效率较低。混合架构让 Agent 优先用确定性 MCP 工具毫秒级直达结果，其余桌面应用无缝回退视觉操控，兼顾速度与通用性。

</details>

<details>
<summary><strong>我的本地数据保存在哪里？</strong></summary>

全部保存在用户主目录的 `~/.swoop`（Windows 为 `%USERPROFILE%\.swoop`）：

- `config.toml` — 服务商端点与偏好配置（绝不存放明文 API Key）
- `vault/` — OS 加密凭据（Windows DPAPI `.dat` / macOS Keychain / Linux `0600`）
- `swoop.db` — SQLite WAL 数据库（持久化输入草稿、指令历史、会话记录与悬浮球位置）
- `skills/` — 自定义声明式 `.toml` 工作流技能
- `logs/` — 按日轮转脱敏 JSONL 审计日志（`audit-YYYY-MM-DD.jsonl`）与崩溃日志（`crashes.jsonl`）

</details>

<details>
<summary><strong>是否支持 macOS 和 Linux？</strong></summary>

支持。Windows 10/11 x64 提供完整的悬浮球、透明标注层与嵌入式 WebView2 控制中心体验；macOS（`screencapture` / AppleScript / Keychain）与 Linux（Wayland `grim` / X11 `scrot` / `xrandr` / `xdotool` / `wmctrl`）均已在 `swoop-platform` 原生适配并接入三端 CI 验证。

</details>

## 贡献

欢迎提交 Issue 讨论想法与架构，或直接发起 PR！开发较大功能前建议先开 Issue 对齐设计。

- 问题反馈与建议：[GitHub Issues](https://github.com/LingWei888/Swoop/issues)
- 安全漏洞私密报告：请参阅 [SECURITY.md](SECURITY.md)

**技术栈**：Rust · Tokio · Win32 / Direct2D · WebView2 · SQLite · MCP

## Star History

[![Star History Chart](https://api.star-history.com/svg?repos=LingWei888/Swoop&type=Date)](https://www.star-history.com/#LingWei888/Swoop&Date)

## 许可证

[MIT](LICENSE) © Swoop Contributors
