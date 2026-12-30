<div align="center">

<img src="apps/swoop-desktop/assets/icons/swoop-butterfly.svg" width="80" height="80" alt="Swoop Logo" />

# Swoop

### 開源、本地優先的下一代桌面操控 AI 助手（Computer-Use Agent）

**開口說或打字下達意圖——Swoop 即時看懂你的螢幕，不搶滑鼠地精準操作桌面，用螢幕標註即時指引教學，並在本地硬安全策略守護下將視覺操控與 MCP 工具深度融合。**

[![Website](https://img.shields.io/badge/官方網站-swoop.autos-0EA5E9.svg)](https://swoop.autos/zh-tw/)
[![CI](https://github.com/LingWei888/Swoop/actions/workflows/ci.yml/badge.svg)](https://github.com/LingWei888/Swoop/actions/workflows/ci.yml)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-lightgrey.svg)](#快速開始)
[![Built with Rust](https://img.shields.io/badge/built%20with-Rust%202024%20%7C%20Direct2D%20%7C%20WebView2-orange.svg)](#架構設計)
[![License: MIT](https://img.shields.io/badge/License-MIT-green.svg)](LICENSE)

[English](README.md) | [简体中文](README_ZH.md) | 繁體中文 | [日本語](README_JA.md) | [한국어](README_KO.md) | [Türkçe](README_TR.md) | [Русский](README_RU.md) | [Deutsch](README_DE.md)

**[官網下載 (swoop.autos)](https://swoop.autos/zh-tw/#download) · [介面預覽](#介面預覽) · [為什麼選擇 Swoop？](#為什麼選擇-swoop) · [功能特性](#功能特性) · [架構設計](#架構設計) · [快速開始](#快速開始) · [安全與隱私](#安全與隱私) · [常見問題](#常見問題)**

<br />

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/overview-dark-zh.png" />
  <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/overview-light-zh.png" />
  <img src="docs/screenshots/overview-dark-zh.png" alt="Swoop 控制中心工作台" width="92%" />
</picture>

<sub>Swoop 桌面端控制中心（Native Rust + WebView2）——自動適配 GitHub 深色 / 淺色外觀</sub>

</div>

## 介面預覽

| **多模型通道與自動探測** | **語音辨識與 Live-WebRTC 即時協作** |
| :---: | :---: |
| ![多模型通道](docs/screenshots/providers-dark-zh.png) | ![語音與即時協作](docs/screenshots/voice-dark-zh.png) |
| 一鍵切換 ChatGPT OAuth、OpenAI、Claude、DeepSeek、Gemini 與本地 Ollama，金鑰以 Windows DPAPI 加密保存 | 內建免設定系統語音辨識，同時支援 Whisper 轉寫與 OpenAI Realtime WebRTC 即時看屏協作 |
| **混合 MCP 伺服器與 Skills** | **本地硬安全策略與隱私護欄** |
| ![Skills 與 MCP](docs/screenshots/skills-dark-zh.png) | ![安全護欄](docs/screenshots/policy-dark-zh.png) |
| 無縫掛載 Stdio / HTTP MCP 工具與聲明式 TOML Skills，確定性任務毫秒直達 | 程式碼層強制攔截密碼管理器、敏感視窗確認、高危指令攔截與工作階段預算上限 |

<details>
<summary><strong>展開更多截圖：工作階段記錄、30 天用量與脫敏稽核日誌</strong></summary>
<br />
<p align="center">
  <img src="docs/screenshots/sessions-dark-zh.png" alt="Swoop 工作階段與用量統計" width="90%" />
</p>
</details>

## 為什麼選擇 Swoop？

**Swoop** 從底層使用 Rust 打造，是一款**極速、可控、開源透明、跨平台**的桌面操控 AI 助手：

- **語音與文字雙控，中途隨時改口** — 純 Rust 本地 VAD（含 300ms 預緩衝）、Whisper 語音轉寫、7 語種急停/改口/確認短語，以及執行中即時改口（作廢舊佇列直接轉向）。
- **永不搶滑鼠，使用者主權第一** — 非搶佔式指標租約（Pointer Lease）僅在點擊瞬間借用游標並補償物理位移，支援懸停選單泊車；觸碰鍵鼠立即讓權暫停（支援停手自動續做），連按兩次 `Esc` 觸發 `<50ms` 硬體級急停。
- **自由拖曳懸浮球 + 草稿永不遺失** — 採用 `WDA_EXCLUDEFROMCAPTURE` 的多螢幕記憶懸浮球與 SQLite WAL 持久化輸入框，切換視窗絕不遺失草稿。
- **螢幕標註、教學模式與雙向 WebView2 控制中心** — 滑鼠穿透透明疊加層即時繪製目標高亮環與步驟氣泡（支援本地捲動追蹤）；內建雙向互動 WebView2 控制中心，可一鍵切換服務商、以 Windows DPAPI 封存 API Key 並執行 Auto-Probe 連線探測。
- **視覺為主，MCP 與 Skills 混合提速** — 結合多螢幕高 DPI 2x 精確放大、點擊前局部視覺核對、可選 Windows UIA 控制項吸附與 20 秒抗動態桌布彈窗快取，同時原生整合 Stdio/HTTP MCP 客戶端與聲明式 Skills 工作流。
- **模型無關，多服務商容災** — 支援 OpenAI（Chat Completions & Responses）、Anthropic Messages、DeepSeek、相容中轉站與本地 Ollama / vLLM，具備自動協議探測與熔斷容錯轉移路由。
- **縱深防禦與上傳前隱私脫敏** — `swoop-policy` 本地強制執行應用黑白名單與高危 GUI/MCP 工具確認，上傳前自動黑盒遮罩敏感視窗，搭配 OS 加密憑證庫與每日脫敏 JSONL 稽核日誌。

## 功能特性

| 子系統 | 核心能力 |
| --- | --- |
| **核心編排** (`swoop-core`) | 確定性狀態機、規劃 → 隱私遮罩 → 策略 → 視覺核對 → GUI/MCP 混合執行、中途改口、停手自動續做與 JSONL 稽核 |
| **硬安全策略** (`swoop-policy`) | 程序黑/白名單、敏感視窗與破壞性快捷鍵強確認、MCP/CLI 工具黑名單與危險參數攔截、步數與預算熔斷 |
| **視覺與隱私** (`swoop-vision`) | 多螢幕高 DPI 映射、模型網格自適應縮放、SIMD JPEG 編碼、2x 精確放大、點擊前核對、本地捲動追蹤、敏感視窗黑盒脫敏與 20 秒瞬時彈窗快取 |
| **語音與改口** (`swoop-voice`) | 7 語種急停/改口/確認短語、300ms 預緩衝本地 VAD、`cpal` 麥克風測音、Whisper 轉寫與中途改口控制器 |
| **多模型閘道** (`swoop-models`) | OpenAI / Anthropic / DeepSeek / Ollama 適配器、自動協議探測（`probe_provider`）與熔斷容災路由（`FailoverOperatorModel`） |
| **混合 MCP 與 Skills** (`swoop-tools`) | 統一 GUI/標註/MCP 動作協議、Stdio/HTTP JSON-RPC 2.0 MCP 客戶端、`ToolRegistry` 與聲明式 TOML `Skills` |
| **跨平台後端** (`swoop-platform`) | 原生 Windows（DXGI → GDI、指標租約、UIA、雙按 `Esc`）、macOS（`screencapture` / AppleScript）、Linux（Wayland/X11）與離線 `MockPlatform` |
| **持久化與憑證庫** (`swoop-storage`) | SQLite WAL（草稿/指令歷史/工作階段/偏好）、TOML 設定與 Windows DPAPI / macOS Keychain / Linux `0600` 憑證庫 |
| **桌面端與 CLI** (`apps/`) | 懸浮球、持久化輸入框、透明標註層、雙向 WebView2 控制中心、完整 `swoop` CLI 與 30 場景基準評測套件 |

## 架構設計

```text
Swoop/
├── apps/
│   ├── swoop-desktop/          # 懸浮球、持久化輸入框、透明標註層與雙向 WebView2 控制中心
│   └── swoop-cli/              # CLI（check / run / key / mic / probe / eval / skills / audit / history）
├── crates/
│   ├── swoop-core/             # 編排狀態機、中途改口、視覺核對、隱私脫敏與 MCP 混合迴圈
│   ├── swoop-policy/           # 本地安全策略引擎（GUI + MCP 工具級攔截與預算熔斷）
│   ├── swoop-models/           # OpenAI / Anthropic / 相容適配器、Auto-Probe 與容災路由
│   ├── swoop-tools/            # GUI/標註協議、Stdio/HTTP MCP 客戶端、ToolRegistry 與 Skills
│   ├── swoop-vision/           # 多螢幕 DPI、縮放、2x 放大、核對、捲動追蹤、脫敏與環形快取
│   ├── swoop-voice/            # 本地 VAD、cpal 測音、Whisper 轉寫與 7 語種短語偵測
│   ├── swoop-storage/          # SQLite WAL、TOML 設定與 DPAPI / Keychain / Unix 憑證庫
│   ├── swoop-telemetry/        # 結構化日誌、金鑰脫敏、每日 JSONL 稽核與 Crash Hook
│   └── swoop-platform/         # Windows / macOS / Linux 原生後端、指標租約與 MockPlatform
├── evals/                      # 30 場景離線桌面與安全基準評測集
└── scripts/                    # Windows 可攜版 Release 打包腳本（路徑脫敏 + SHA-256）
```

**核心技術棧**：Rust (Edition 2024, Tokio) · Win32 / Direct2D · WebView2 · SQLite (WAL) · MCP

## 快速開始

- **系統需求**：Windows 10 (2004+) / 11 x64（完整原生桌面體驗）；macOS 與 Linux 支援跨平台後端；原始碼建置需 Rust `1.89+`（Edition 2024）

```powershell
git clone https://github.com/LingWei888/Swoop.git
cd Swoop

cargo test --workspace --all-targets
cargo run -p swoop-cli -- eval
cargo run -p swoop-cli -- check
cargo run -p swoop-cli -- key set OPENAI_API_KEY sk-your-key
cargo run -p swoop-cli -- run --dry-run "幫我整理今天的會議紀要"
cargo run -p swoop-desktop

# 打包 Windows 綠色可攜版 ZIP（含 SHA256SUMS.txt）
.\scripts\package-windows.ps1
```

## 安全與隱私

> [!WARNING]
> 桌面操控 AI 助手會在本機執行真實鍵鼠動作，並將截圖或語音傳送至你自行設定的模型服務商。陌生流程建議先於 `--dry-run` 或 `--teach` 模式下測試。

- **本地優先、零遙測**：不設中心伺服器，不蒐集任何遙測資料。
- **硬性策略與隱私遮罩**：預設封鎖密碼管理器、高危視窗與破壞性 MCP 命令；截圖上傳前自動塗黑敏感視窗。
- **加密憑證與脫敏稽核**：金鑰封存於 OS 原生加密庫（DPAPI / Keychain / `0600`），JSONL 稽核與崩潰日誌自動脫敏。詳見 [SECURITY.md](SECURITY.md)。

## 常見問題

<details>
<summary><strong>Swoop 會和我搶滑鼠或鍵盤嗎？</strong></summary>

不會。非搶佔式指標租約僅在滑鼠靜止時借用並補償位移，觸碰鍵鼠立即讓權暫停，連按兩次 `Esc` 可在 `<50ms` 內硬體級急停並釋放所有按鍵。

</details>

<details>
<summary><strong>我的本地資料儲存在哪裡？</strong></summary>

全部保存在 `~/.swoop`（Windows 為 `%USERPROFILE%\.swoop`），包含 `config.toml`、`vault/`（加密金鑰）、`swoop.db`（草稿/工作階段/歷史）、`skills/` 與 `logs/`（每日脫敏 JSONL 稽核與崩潰日誌）。

</details>

<details>
<summary><strong>是否支援 macOS 與 Linux？</strong></summary>

支援。Windows 提供完整懸浮球、透明標註層與雙向 WebView2 控制中心；macOS 與 Linux 後端已於 `swoop-platform` 原生實作並納入三端 CI 驗證。

</details>

## 貢獻

歡迎提交 [GitHub Issues](https://github.com/LingWei888/Swoop/issues) 或 PR；安全漏洞請依 [SECURITY.md](SECURITY.md) 私下回報。

**技術棧**：Rust · Tokio · Win32 / Direct2D · WebView2 · SQLite · MCP

## Star History

[![Star History Chart](https://api.star-history.com/svg?repos=LingWei888/Swoop&type=Date)](https://www.star-history.com/#LingWei888/Swoop&Date)

## 授權條款

[MIT](LICENSE) © Swoop Contributors
