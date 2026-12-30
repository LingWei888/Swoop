<div align="center">

<img src="apps/swoop-desktop/assets/icons/swoop-butterfly.svg" width="80" height="80" alt="Swoop Logo" />

# Swoop

### Der quelloffene, Local-First Desktop Computer-Use KI-Assistent

**Sprechen oder tippen Sie einfach, was Sie möchten — Swoop erkennt Ihren Bildschirm in Echtzeit, steuert Ihren Desktop ohne Ihnen die Maus wegzunehmen, führt Sie mit Live-Annotationen und verbindet visuelle Steuerung mit MCP-Tools unter einer harten lokalen Sicherheitsrichtlinie.**

[![Website](https://img.shields.io/badge/Website-swoop.autos-0EA5E9.svg)](https://swoop.autos)
[![CI](https://github.com/LingWei888/Swoop/actions/workflows/ci.yml/badge.svg)](https://github.com/LingWei888/Swoop/actions/workflows/ci.yml)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-lightgrey.svg)](#schnellstart)
[![Built with Rust](https://img.shields.io/badge/built%20with-Rust%202024%20%7C%20Direct2D%20%7C%20WebView2-orange.svg)](#architektur)
[![License: MIT](https://img.shields.io/badge/License-MIT-green.svg)](LICENSE)

[English](README.md) | [简体中文](README_ZH.md) | [繁體中文](README_ZH-TW.md) | [日本語](README_JA.md) | [한국어](README_KO.md) | [Türkçe](README_TR.md) | [Русский](README_RU.md) | Deutsch

**[Download (swoop.autos)](https://swoop.autos/#download) · [Screenshots](#screenshots) · [Warum Swoop?](#warum-swoop) · [Funktionen](#funktionen) · [Architektur](#architektur) · [Schnellstart](#schnellstart) · [Sicherheit & Datenschutz](#sicherheit--datenschutz) · [FAQ](#faq)**

<br />

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/overview-dark-en.png" />
  <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/overview-light-en.png" />
  <img src="docs/screenshots/overview-dark-en.png" alt="Swoop Control Center" width="92%" />
</picture>

</div>

## Screenshots

| **Modellkanäle & Auto-Probe** | **Sprache & Live-WebRTC** |
| :---: | :---: |
| ![Model Channels](docs/screenshots/providers-dark-en.png) | ![Voice & Live Collaboration](docs/screenshots/voice-dark-en.png) |
| **Hybrid MCP & Skills** | **Lokale Sicherheitsrichtlinien** |
| ![Skills & MCP](docs/screenshots/skills-dark-en.png) | ![Security Policy](docs/screenshots/policy-dark-en.png) |

<details>
<summary><strong>Mehr: Sitzungen, 30-Tage-Nutzung & Audit-Protokoll</strong></summary>
<br />
<p align="center">
  <img src="docs/screenshots/sessions-dark-en.png" alt="Swoop Sessions & Usage" width="90%" />
</p>
</details>

## Warum Swoop?

**Swoop** ist von Grund auf in Rust entwickelt — als schneller, transparenter, modellunabhängiger und plattformübergreifender Desktop-KI-Copilot:

- **Sprache & Text, live umsteuerbar** — Reines Rust-VAD mit 300ms Pre-Roll, Whisper-Transkription, Stopp-/Korrektur-/Bestätigungsphrasen in 7 Sprachen sowie Mid-Turn Steering zur sofortigen Neuplanung.
- **Nimmt Ihnen niemals die Maus weg** — Nicht-invasives Pointer Lease leiht den Cursor nur für den Klick-Moment aus, kompensiert Ihre Bewegungsdifferenz, unterstützt Hover-Parken, pausiert sofort bei Benutzereingabe (optional mit Auto-Resume) und stoppt per doppeltem `Esc` in `<50ms`.
- **Frei bewegliche Floating-Kugel & verlustfreie Entwürfe** — Capture-ausgeschlossene (`WDA_EXCLUDEFROMCAPTURE`) Multi-Monitor-Kugel kombiniert mit einem SQLite-WAL-Eingabefeld, das bei Fokuswechsel nie Text verliert.
- **Live-Annotationen & bidirektionales WebView2-Kontrollzentrum** — Klickdurchlässiges Overlay mit lokalem Scroll-Tracking und Teach-Modus sowie eingebettetem WebView2-Kontrollzentrum für Provider-Wechsel, DPAPI-Schlüsselverschlüsselung und Live-Auto-Probe.
- **Vision-First, Hybrid mit MCP & Skills** — Verbindet Multi-Monitor-High-DPI-2x-Präzisions-Zoom, Vorab-Bildprüfung, optionales UIA-Snapping und 20-Sekunden-Popup-Ringpuffer mit nativen Stdio-/HTTP-MCP-Clients und deklarativen Skills.
- **Modellunabhängig & ausfallsicher** — Unterstützt OpenAI (Chat Completions & Responses), Anthropic Messages, DeepSeek, kompatible Gateways und lokales Ollama/vLLM mit Auto-Probe (`swoop probe`) und Circuit-Breaker-Failover.
- **Defense-in-Depth & Pre-Upload-Maskierung** — `swoop-policy` blockiert Passwortmanager und gefährliche GUI-/MCP-Befehle lokal, schwärzt sensible Fenster vor dem Upload und protokolliert bereinigte tägliche JSONL-Audit-Logs.

## Funktionen

| Subsystem | Fähigkeiten |
| --- | --- |
| **Core-Orchestrierung** (`swoop-core`) | Zustandsmaschine, Plan → Mask → Policy → Verify → GUI/MCP-Schleife, Mid-Turn Steering, Auto-Resume, Schleifenschutz & JSONL-Audit |
| **Lokale Policy-Engine** (`swoop-policy`) | Prozess-Block-/Allowlists, Bestätigung kritischer Fenster & Hotkeys, MCP-/CLI-Schutz vor destruktiven Befehlen, Schritt- & Budgetlimits |
| **Vision & Datenschutz** (`swoop-vision`) | Multi-Monitor-DPI-Mapping, modellgerechte Skalierung, SIMD-JPEG, 2x-Präzisions-Zoom, Vorab-Prüfung, Scroll-Tracking, Fenstermaskierung & 20s-Ringpuffer |
| **Sprache & Steering** (`swoop-voice`) | 7-Sprachen-Stopp-/Korrektur-/Bestätigungsphrasen, lokales 300ms-VAD, `cpal`-Mikrofonmessung, Whisper-Client & `SteeringController` |
| **Model-Gateway** (`swoop-models`) | OpenAI / Anthropic / DeepSeek / Ollama Adapter, automatisches Probing (`probe_provider`) & `FailoverOperatorModel` |
| **Hybrid-MCP & Skills** (`swoop-tools`) | GUI-/Annotations-/MCP-Schema, JSON-RPC 2.0 `StdioMcpClient` & `HttpMcpClient`, `ToolRegistry` & deklarative TOML-`Skills` |
| **Plattform-Backends** (`swoop-platform`) | Natives Windows (DXGI → GDI, Pointer Lease, UIA, Doppel-`Esc`), macOS (`screencapture` / AppleScript), Linux (Wayland/X11) & `MockPlatform` |
| **Speicher & Vault** (`swoop-storage`) | SQLite WAL (Entwürfe, Verlauf, Sitzungen, Präferenzen), TOML-Konfiguration & DPAPI / Keychain / Linux `0600` Vault |
| **Desktop & CLI** (`apps/`) | Floating-Kugel, Eingabefeld, transparentes Overlay, bidirektionales WebView2-Kontrollzentrum, `swoop` CLI & 30-Szenarien-Benchmark |

## Architektur

```text
Swoop/
├── apps/
│   ├── swoop-desktop/          # Floating-Kugel, Overlay & bidirektionales WebView2-Kontrollzentrum
│   └── swoop-cli/              # CLI (check / run / key / mic / probe / eval / skills / audit / history)
├── crates/
│   ├── swoop-core/             # Zustandsmaschine, Steering, Prüfung, Maskierung & MCP-Schleife
│   ├── swoop-policy/           # Lokale Sicherheitsrichtlinien (GUI + MCP-Tool-Schutz & Budget)
│   ├── swoop-models/           # OpenAI / Anthropic Adapter, Auto-Probe & Failover-Router
│   ├── swoop-tools/            # GUI-/Annotations-Schema, Stdio/HTTP MCP-Clients, Skills
│   ├── swoop-vision/           # Multi-Monitor-DPI, 2x-Zoom, Verify, Tracking, Masking, Ringpuffer
│   ├── swoop-voice/            # Lokales VAD, cpal-Messung, Whisper & 7-Sprachen-Phrasen
│   ├── swoop-storage/          # SQLite WAL, TOML & DPAPI / Keychain / Unix Secret Vault
│   ├── swoop-telemetry/        # Strukturiertes Logging, Secret-Redaction, JSONL-Audit & Crash-Hook
│   └── swoop-platform/         # Windows / macOS / Linux Backends, Pointer Lease & MockPlatform
├── evals/                      # 30-Szenarien-Offline-Desktop- & Sicherheits-Benchmark
└── scripts/                    # Windows-Portable-Release-Packager (Pfadbereinigung + SHA-256)
```

**Technologie-Stack**: Rust (Edition 2024, Tokio) · Win32 / Direct2D · WebView2 · SQLite (WAL) · MCP

## Schnellstart

- **Systemanforderungen**: Windows 10 (2004+) / 11 x64 (vollständige Desktop-UI), macOS- & Linux-Backends; Build aus dem Quellcode erfordert Rust `1.89+` (Edition 2024)

```powershell
git clone https://github.com/LingWei888/Swoop.git
cd Swoop

cargo test --workspace --all-targets
cargo run -p swoop-cli -- eval
cargo run -p swoop-cli -- check
cargo run -p swoop-cli -- key set OPENAI_API_KEY sk-your-key
cargo run -p swoop-cli -- run --dry-run "Fasse die heutigen Besprechungsnotizen zusammen"
cargo run -p swoop-desktop

# Portables Windows-ZIP-Release bauen (inkl. SHA256SUMS.txt)
.\scripts\package-windows.ps1
```

## Sicherheit & Datenschutz

> [!WARNING]
> Desktop-Agenten können echte Maus- und Tastatureingaben ausführen und Screenshots/Audio an konfigurierte Modellanbieter senden. Prüfen Sie neue Abläufe zuerst im `--dry-run`- oder `--teach`-Modus.

- **Local-First, keine Telemetrie**: Kein zentraler Server, keine Nutzungsdatenerfassung.
- **Deterministische Durchsetzung & Maskierung**: Passwortmanager und gefährliche GUI-/MCP-Befehle werden abgefangen; sensible Fenster werden vor dem Upload geschwärzt.
- **Verschlüsselte Zugangsdaten & bereinigte Logs**: Schlüssel liegen in DPAPI / Keychain / `0600`; JSONL-Audit- und Crash-Logs schwärzen Geheimnisse automatisch. Details in [SECURITY.md](SECURITY.md).

## FAQ

<details>
<summary><strong>Kämpft Swoop mit mir um die Maus oder Tastatur?</strong></summary>

Nein. Pointer Lease leiht den Cursor nur im Leerlauf aus, kompensiert Ihre Bewegungsdifferenz und pausiert sofort bei Eingriffen. Zweimaliges `Esc` stoppt alles in `<50ms` und gibt alle Tasten frei.

</details>

<details>
<summary><strong>Wo werden meine lokalen Daten gespeichert?</strong></summary>

Alles liegt lokal in `~/.swoop` (unter Windows `%USERPROFILE%\.swoop`): `config.toml`, `vault/`, `swoop.db`, `skills/` sowie `logs/` (tägliche JSONL-Audits und `crashes.jsonl`).

</details>

<details>
<summary><strong>Unterstützt Swoop macOS und Linux?</strong></summary>

Ja. Windows bietet die volle native Oberfläche (Floating-Kugel, Overlay, bidirektionales WebView2-Kontrollzentrum), während macOS- und Linux-Backends nativ in `swoop-platform` implementiert und per CI geprüft sind.

</details>

## Mitwirken

Fehlerberichte und Vorschläge sind über [GitHub Issues](https://github.com/LingWei888/Swoop/issues) willkommen; Sicherheitslücken melden Sie bitte privat gemäß [SECURITY.md](SECURITY.md).

**Tech-Stack**: Rust · Tokio · Win32 / Direct2D · WebView2 · SQLite · MCP

## Star History

[![Star History Chart](https://api.star-history.com/svg?repos=LingWei888/Swoop&type=Date)](https://www.star-history.com/#LingWei888/Swoop&Date)

## Lizenz

[MIT](LICENSE) © Swoop Contributors
