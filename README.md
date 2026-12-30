<div align="center">

<img src="apps/swoop-desktop/assets/icons/swoop-butterfly.svg" width="80" height="80" alt="Swoop Logo" />

# Swoop

### The Open-Source, Local-First Desktop Computer-Use AI Assistant

**Speak or type what you want — Swoop sees your screen in real time, operates your desktop without stealing your mouse, guides you with live on-screen annotations, and pairs visual control with MCP tools under a hard local safety policy.**

[![Website](https://img.shields.io/badge/Website-swoop.autos-0EA5E9.svg)](https://swoop.autos)
[![CI](https://github.com/LingWei888/Swoop/actions/workflows/ci.yml/badge.svg)](https://github.com/LingWei888/Swoop/actions/workflows/ci.yml)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-lightgrey.svg)](#quick-start)
[![Built with Rust](https://img.shields.io/badge/built%20with-Rust%202024%20%7C%20Direct2D%20%7C%20WebView2-orange.svg)](#architecture)
[![License: MIT](https://img.shields.io/badge/License-MIT-green.svg)](LICENSE)

English | [简体中文](README_ZH.md) | [繁體中文](README_ZH-TW.md) | [日本語](README_JA.md) | [한국어](README_KO.md) | [Türkçe](README_TR.md) | [Русский](README_RU.md) | [Deutsch](README_DE.md)

**[Download (swoop.autos)](https://swoop.autos/#download) · [Screenshots](#screenshots) · [Why Swoop?](#why-swoop) · [Features](#features) · [Architecture](#architecture) · [Quick Start](#quick-start) · [Safety & Privacy](#safety--privacy) · [FAQ](#faq)**

<br />

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/overview-dark-en.png" />
  <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/overview-light-en.png" />
  <img src="docs/screenshots/overview-dark-en.png" alt="Swoop Control Center Workbench" width="92%" />
</picture>

<sub>Swoop Desktop Control Center (Native Rust + WebView2) — automatically adapts to your GitHub Dark / Light theme</sub>

</div>

## Screenshots

| **Model Channels & Auto-Probe** | **Voice & Live-WebRTC Collaboration** |
| :---: | :---: |
| ![Model Channels](docs/screenshots/providers-dark-en.png) | ![Voice & Live Collaboration](docs/screenshots/voice-dark-en.png) |
| One-click switching across ChatGPT OAuth, OpenAI, Claude, DeepSeek, Gemini & local Ollama with DPAPI key sealing | Zero-config OS speech recognition, Whisper ASR & OpenAI Realtime WebRTC screen collaboration |
| **Hybrid MCP Servers & Skills** | **Hard Local Safety Guardrails** |
| ![Skills & MCP](docs/screenshots/skills-dark-en.png) | ![Security Policy](docs/screenshots/policy-dark-en.png) |
| Mount Stdio / HTTP MCP tools and declarative TOML Skills for millisecond deterministic execution | Code-enforced process blocklists, sensitive title confirmations, destructive command guards & budget limits |

<details>
<summary><strong>More Screenshot: Sessions, 30-Day Usage & Redacted Audit Trail</strong></summary>
<br />
<p align="center">
  <img src="docs/screenshots/sessions-dark-en.png" alt="Swoop Sessions & Usage Analytics" width="90%" />
</p>
</details>

## Why Swoop?

Interactive desktop AI assistants have proven that multimodal models can see your screen and operate software like a human. Yet existing solutions force painful trade-offs: closed-source tools lock you into one cloud vendor; vision-only tools click slowly through tasks a deterministic API or MCP tool could finish in milliseconds; and prompt-only safety rules offer no real technical boundary.

**Swoop** is engineered from the ground up in Rust to deliver a fast, transparent, and fully controllable desktop co-pilot:

- **Voice & Text, Steerable Mid-Turn** — Pure-Rust local VAD with 300ms pre-roll buffering, Whisper transcription, 7-language stop/correction/confirmation phrases, and live mid-turn steering that discards stale queued actions immediately when you redirect.
- **Never Steals Your Mouse** — Non-intrusive Pointer Lease borrows the OS cursor only for the click instant, preserves your physical mouse movement delta, supports hover-menu parking, yields on user input (with optional idle auto-resume), and includes a `<50ms` hardware double-`Esc` kill switch.
- **Draggable Floating Ball & Zero-Loss Drafts** — A lightweight, capture-excluded (`WDA_EXCLUDEFROMCAPTURE`) floating orb that remembers its position across monitors, paired with a persistent command box backed by SQLite WAL so switching windows never wipes unsent text.
- **Live On-Screen Annotations & Teach Mode** — Click-through transparent overlay renders target highlight rings and step callouts with pure-local scroll tracking, plus a Teach / Dry-Run mode that guides you visually without clicking.
- **Vision-First, Hybrid with MCP & Skills** — Combines multi-monitor high-DPI precision zoom, pre-action visual verification, optional Windows UIA control snapping, and a 20-second anti-wallpaper popup ring buffer with native Stdio/HTTP MCP clients and reusable declarative Skills.
- **Model-Agnostic & Resilient** — Supports OpenAI (Chat Completions & Responses), Anthropic Messages, DeepSeek, custom compatible relays, and local Ollama/vLLM, complete with automatic protocol probing (`swoop probe`) and multi-provider circuit-breaker failover.
- **Defense-in-Depth Local Safety** — Deterministic `swoop-policy` enforces app allow/deny lists, high-risk GUI & MCP tool confirmations, pre-upload sensitive window privacy masking, OS-native encrypted vaults (Windows DPAPI / macOS Keychain / Linux `0600`), and redacted daily JSONL audit trails.

## Features

### Capability Overview

| Subsystem | Capabilities |
| --- | --- |
| **Core Orchestration** (`swoop-core`) | Deterministic state machine, Plan → Mask → Policy → Verify → Execute loop, mid-turn steering, pre-action visual verification, user-takeover auto-resume, loop breaker & JSONL audit persistence |
| **Hard Safety Policy** (`swoop-policy`) | Process blocklist/allowlist, sensitive window title confirmation, destructive hotkey guard, MCP/CLI tool blocklist & dangerous command pattern guards, step & session budget circuit breakers |
| **Vision & Privacy** (`swoop-vision`) | Multi-monitor high-DPI mapping, model-aware resolution scaling (`OpenAI` / `Anthropic 1568px` / `DeepSeek 42×42` / `Economy`), SIMD JPEG encoding, 2x Precision Zoom crop, pre-action patch verification, local scroll tracker, pre-upload sensitive window masking & 20s transient popup ring buffer |
| **Voice & Steering** (`swoop-voice`) | 7-language stop/correction/confirmation phrase recognition, pure-Rust local VAD with 300ms pre-roll, `cpal` microphone discovery & RMS metering, Whisper HTTP client & `SteeringController` |
| **Multi-Model Gateway** (`swoop-models`) | OpenAI Chat Completions & Responses API, Anthropic Messages API, DeepSeek / Ollama / custom compatible adapters, automatic protocol & capability probing (`probe_provider`) & circuit-breaker `FailoverOperatorModel` |
| **Hybrid MCP & Skills** (`swoop-tools`) | Unified GUI + Annotation + MCP action schema, JSON-RPC 2.0 `StdioMcpClient` & `HttpMcpClient`, `ToolRegistry` & declarative TOML `Skills` auto-matching |
| **Cross-Platform Backend** (`swoop-platform`) | Native **Windows** (Per-Monitor v2 DPI, DXGI → GDI fallback capture, `SendInput` + safe IME clipboard paste, Pointer Lease, UIA control snapping, `EnumWindows` privacy scan, double-`Esc` kill hook), **macOS** (`screencapture` / AppleScript / System Events), **Linux** (Wayland `grim` / X11 `scrot` / `xrandr` / `xdotool` / `wmctrl`) & offline `MockPlatform` |
| **Storage & Vault** (`swoop-storage`) | SQLite WAL persistence (crash-safe input drafts, command history, sessions, UI preferences), TOML config & OS encrypted vaults (Windows DPAPI / macOS Keychain / Linux `0600`) |
| **Telemetry & Audit** (`swoop-telemetry`) | Structured tracing, secret/API-key redaction, daily-rotated JSONL audit logs (`audit-YYYY-MM-DD.jsonl`) & redacted panic crash hook (`crashes.jsonl`) |
| **Desktop App & CLI** (`apps/`) | Draggable floating ball, persistent-draft input box, transparent click-through annotation overlay, bidirectional embedded **WebView2 Control Center**, full `swoop` CLI & 30-scenario benchmark suite (`evals/`) |

### Desktop Experience & Bidirectional Control Center

- **Floating Ball & Tray**: 7 clear state colors (`Idle`, `Listening`, `Planning`, `Acting`, `WaitingConfirm`, `Paused`, `Error`), drag anywhere across multi-monitor layouts with persistent position memory, and quick right-click switching for Dry-Run, Teach Mode, Stop, and Control Center.
- **Persistent Command Input**: Losing focus saves your draft and caret position automatically to SQLite; `Esc` hides while keeping your draft; `↑`/`↓` recalls recent commands; submitting while a task is already running steers or stops the active task mid-turn.
- **Embedded WebView2 Control Center**: Switch active providers in one click, add or edit custom providers, seal API keys directly into Windows DPAPI (never written to `config.toml`), run live Auto-Probe connectivity checks, and inspect safety rules, loaded Skills, sessions, and spend.

### Hybrid GUI + MCP + Skills

- **Deterministic Speed When Available**: Connect local Stdio or HTTP MCP servers via `ToolRegistry` so file, Git, calendar, or terminal tasks finish in milliseconds instead of slow UI clicks—while seamlessly falling back to vision-based desktop control for any GUI app.
- **Reusable Skills**: Built-in and custom TOML Skills (`~/.swoop/skills/*.toml`) automatically augment instructions with structured SOP guidance and preferred MCP tools when trigger phrases match.

## Architecture

Swoop is built as a modular **Rust Cargo Workspace** isolating core orchestration from OS-specific backends, enabling cross-platform support and full offline simulation testing:

```text
Swoop/
├── Cargo.toml                  # Workspace root configuration
├── apps/
│   ├── swoop-desktop/          # Floating ball, persistent input, annotation overlay & WebView2 Control Center
│   └── swoop-cli/              # CLI (check / run / key / mic / probe / eval / skills / audit / history)
├── crates/
│   ├── swoop-core/             # Agent state machine, steering, visual verify, privacy mask & MCP loop
│   ├── swoop-policy/           # Local safety policy engine (GUI + MCP tool guards & budget limits)
│   ├── swoop-models/           # OpenAI/Anthropic/compatible adapters, Auto-Probe & Failover router
│   ├── swoop-tools/            # GUI/Annotate schema, Stdio/HTTP MCP clients, ToolRegistry & Skills
│   ├── swoop-vision/           # Multi-monitor DPI, scaling, zoom, verify, scroll tracker, mask & ring buffer
│   ├── swoop-voice/            # Local VAD, cpal mic metering, Whisper client & 7-lang steering phrases
│   ├── swoop-storage/          # SQLite WAL store, TOML config & DPAPI/Keychain/Unix secret vaults
│   ├── swoop-telemetry/        # Structured logging, secret redaction, daily JSONL audit & crash hook
│   └── swoop-platform/         # Windows / macOS / Linux native backends, Pointer Lease & MockPlatform
├── evals/                      # 30-scenario offline desktop & safety benchmark suite
└── scripts/                    # Windows portable release packaging script (sanitized paths + SHA-256)
```

**Core Tech Stack**: Rust (Edition 2024, Tokio) · Win32 / Direct2D · Embedded WebView2 · SQLite (WAL) · MCP (JSON-RPC 2.0)

## Quick Start

### System Requirements

- **Windows**: Windows 10 (2004+) / Windows 11 x64 (primary full-UI desktop experience with WebView2)
- **macOS / Linux**: Supported via native CLI platform backends (Linux audio builds require `libasound2-dev` and `pkg-config`)
- **Build Toolchain**: Rust stable `1.89+` (Edition 2024)

### Build & Run from Source

```powershell
# Clone the repository
git clone https://github.com/LingWei888/Swoop.git
cd Swoop

# Run all 36 workspace unit & offline integration tests
cargo test --workspace --all-targets

# Run the 30-scenario offline desktop & safety benchmark suite
cargo run -p swoop-cli -- eval

# Inspect displays, microphones, visible-window privacy scan, skills & providers
cargo run -p swoop-cli -- check

# Store an API key securely in the OS vault (Windows DPAPI / macOS Keychain)
cargo run -p swoop-cli -- key set OPENAI_API_KEY sk-your-key

# Auto-detect protocol & capabilities for any OpenAI/Anthropic-compatible endpoint
cargo run -p swoop-cli -- probe https://api.openai.com/v1 gpt-4.1 OPENAI_API_KEY

# Preview a task safely (--dry-run or --teach), or run live with --execute
cargo run -p swoop-cli -- run --dry-run "Organize today's meeting notes"

# Launch the desktop floating ball, annotation overlay & WebView2 Control Center
cargo run -p swoop-desktop
```

### Package a Portable Windows Release

```powershell
# Builds sanitized --release binaries (swoop.exe + swoop-desktop.exe), docs, evals & SHA256SUMS.txt
.\scripts\package-windows.ps1
```

### CLI Commands

| Command | Description |
| --- | --- |
| `swoop check [--mock]` | Inspect displays, DPI, microphones, foreground window, privacy mask count, Skills & providers |
| `swoop run [--dry-run \| --execute \| --teach] [--provider <name>] <prompt>` | Run a desktop task safely in dry-run/teach preview or live execution |
| `swoop key <set \| status \| delete> <NAME> [VALUE]` | Manage encrypted API keys in Windows DPAPI / macOS Keychain / Linux `0600` vault |
| `swoop mic` | List microphones and measure live default microphone RMS level |
| `swoop probe <url> <model> <key_or_vault>` | Auto-probe OpenAI Chat, OpenAI Responses, or Anthropic Messages compatibility |
| `swoop eval [scenarios.json]` | Execute the 30-scenario offline benchmark & safety verification scorecard |
| `swoop skills` | List built-in and custom declarative Skills (`~/.swoop/skills/*.toml`) |
| `swoop audit [limit]` | Inspect recent redacted JSONL audit trail events |
| `swoop history [limit]` | Browse recent SQLite session summaries and estimated spend |
| `swoop update [--json]` | Check `https://swoop.autos/latest.json` for new releases and SHA-256 checksums |

## Safety & Privacy

> [!WARNING]
> Desktop computer-use agents can execute real mouse and keyboard actions on your machine and transmit screenshots or audio to the model providers you configure. Test unfamiliar workflows in `--dry-run` or `--teach` mode first.

- **Local-First, Zero Telemetry**: Swoop runs no central server and collects no usage analytics. Requests go strictly to the providers and MCP servers you configure.
- **Hard Deterministic Policy**: Password managers (`1Password`, `Bitwarden`, `KeePass`) are blocked by default; payment/deletion titles, destructive hotkeys, and high-risk MCP commands (`rm -rf`, `Remove-Item`, `git push --force`, `delete*`, `send*`) trigger mandatory confirmation.
- **Pre-Upload Privacy Masking**: Visible sensitive windows (password managers, incognito/private browsers, banking portals) are automatically blacked out in `RawBgra` frames before JPEG encoding or upload.
- **Prompt Injection Isolation**: Screen observations are isolated as untrusted data and can never alter user preferences, security policies, or MCP registrations.
- **Encrypted Credentials & Redacted Logs**: Keys are sealed in OS-native storage (Windows DPAPI / macOS Keychain / Linux `0600`); audit logs (`audit-YYYY-MM-DD.jsonl`) and crash reports (`crashes.jsonl`) automatically redact secrets.

Read [SECURITY.md](SECURITY.md) for the full security architecture and private vulnerability disclosure process.

## FAQ

<details>
<summary><strong>How is Swoop different from closed-source desktop AI assistants?</strong></summary>

Swoop delivers the same live, hands-on desktop workflow—real-time screen understanding, voice/text steering, on-screen annotations, and instant user override—while remaining **open-source, model-agnostic, and local-first**. You can pair visual GUI control with fast MCP tools and Skills, choose any cloud or local model with automatic failover, and rely on deterministic local code for safety and privacy masking.

</details>

<details>
<summary><strong>Will Swoop fight me for mouse or keyboard control?</strong></summary>

No. Swoop's Pointer Lease borrows the OS cursor only while your mouse is idle, compensates for any movement delta during a click, and immediately yields control when you touch your mouse or keyboard (optionally resuming smoothly once you pause). Double-tapping `Esc` triggers a `<50ms` hardware-level stop that halts execution and releases all held keys.

</details>

<details>
<summary><strong>Which AI models and local LLMs are supported?</strong></summary>

Swoop natively supports OpenAI (Chat Completions & Responses API), Anthropic Messages API, DeepSeek, Google Gemini / Qwen / Doubao / OpenRouter via compatible endpoints, and local Ollama / vLLM servers. Use `swoop probe` or the WebView2 Control Center's **Probe** button to verify any custom endpoint automatically.

</details>

<details>
<summary><strong>Why combine GUI vision with MCP tools instead of using vision alone?</strong></summary>

Pure visual clicking works on any legacy app without APIs, but clicking through repetitive file, Git, calendar, or terminal workflows is slow and expensive. Swoop's hybrid runtime invokes deterministic MCP tools in milliseconds when registered and falls back seamlessly to visual GUI actions everywhere else.

</details>

<details>
<summary><strong>Where is my local data stored?</strong></summary>

Everything lives locally in `~/.swoop` (`%USERPROFILE%\.swoop` on Windows):

- `config.toml` — provider endpoints and preferences (never stores plaintext API keys)
- `vault/` — OS-encrypted API keys (Windows DPAPI `.dat` / macOS Keychain / Linux `0600`)
- `swoop.db` — SQLite WAL database for persistent input drafts, command history, sessions, and UI geometry
- `skills/` — custom declarative `.toml` workflow Skills
- `logs/` — daily redacted JSONL audit trails (`audit-YYYY-MM-DD.jsonl`) and crash logs (`crashes.jsonl`)

</details>

<details>
<summary><strong>Does Swoop support macOS and Linux?</strong></summary>

Yes. Windows 10/11 x64 provides the full native floating-ball, Direct2D/Win32 annotation overlay, and embedded WebView2 Control Center experience, while macOS (`screencapture` / AppleScript / Keychain) and Linux (Wayland `grim` / X11 `scrot` / `xrandr` / `xdotool` / `wmctrl`) are supported natively behind `swoop-platform` and verified in CI.

</details>

## Contributing

Issues, architectural discussions, and pull requests are welcome! Before working on a large change, please open an issue to align on design.

- Report bugs or propose features via [GitHub Issues](https://github.com/LingWei888/Swoop/issues)
- Report security issues privately via [SECURITY.md](SECURITY.md)

**Tech stack**: Rust · Tokio · Win32 / Direct2D · WebView2 · SQLite · MCP

## Star History

[![Star History Chart](https://api.star-history.com/svg?repos=LingWei888/Swoop&type=Date)](https://www.star-history.com/#LingWei888/Swoop&Date)

## License

[MIT](LICENSE) © Swoop Contributors
