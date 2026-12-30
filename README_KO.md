<div align="center">

<img src="apps/swoop-desktop/assets/icons/swoop-butterfly.svg" width="80" height="80" alt="Swoop Logo" />

# Swoop

### 오픈소스 · 로컬 우선 차세대 데스크톱 제어 AI 어시스턴트

**말하거나 입력하기만 하세요 — Swoop이 화면을 실시간으로 이해하고, 마우스를 빼앗지 않고 데스크톱을 조작하며, 화면 주석으로 안내하고, 엄격한 로컬 보안 정책 아래 시각 제어와 MCP 도구를 결합합니다.**

[![Website](https://img.shields.io/badge/Website-swoop.autos-0EA5E9.svg)](https://swoop.autos)
[![CI](https://github.com/LingWei888/Swoop/actions/workflows/ci.yml/badge.svg)](https://github.com/LingWei888/Swoop/actions/workflows/ci.yml)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-lightgrey.svg)](#빠른-시작)
[![Built with Rust](https://img.shields.io/badge/built%20with-Rust%202024%20%7C%20Direct2D%20%7C%20WebView2-orange.svg)](#아키텍처)
[![License: MIT](https://img.shields.io/badge/License-MIT-green.svg)](LICENSE)

[English](README.md) | [简体中文](README_ZH.md) | [繁體中文](README_ZH-TW.md) | [日本語](README_JA.md) | 한국어 | [Türkçe](README_TR.md) | [Русский](README_RU.md) | [Deutsch](README_DE.md)

**[다운로드 (swoop.autos)](https://swoop.autos/#download) · [스크린샷](#스크린샷) · [왜 Swoop인가요?](#왜-swoop인가요) · [주요 기능](#주요-기능) · [아키텍처](#아키텍처) · [빠른 시작](#빠른-시작) · [보안 및 개인정보](#보안-및-개인정보) · [FAQ](#faq)**

<br />

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/overview-dark-en.png" />
  <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/overview-light-en.png" />
  <img src="docs/screenshots/overview-dark-en.png" alt="Swoop Control Center" width="92%" />
</picture>

</div>

## 스크린샷

| **모델 채널 & 자동 프로브** | **음성 인식 & Live-WebRTC 협업** |
| :---: | :---: |
| ![Model Channels](docs/screenshots/providers-dark-en.png) | ![Voice & Live Collaboration](docs/screenshots/voice-dark-en.png) |
| **하이브리드 MCP & Skills** | **로컬 보안 정책 가드레일** |
| ![Skills & MCP](docs/screenshots/skills-dark-en.png) | ![Security Policy](docs/screenshots/policy-dark-en.png) |

<details>
<summary><strong>더 보기: 세션 기록, 30일 사용량 및 감사 로그</strong></summary>
<br />
<p align="center">
  <img src="docs/screenshots/sessions-dark-en.png" alt="Swoop Sessions & Usage" width="90%" />
</p>
</details>

## 왜 Swoop인가요?

**Swoop**은 Rust로 처음부터 구축된 빠르고 안전하며 모델 독립적인 크로스 플랫폼 데스크톱 AI 코파일럿입니다:

- **음성 & 텍스트 제어, 실행 중 실시간 수정** — 300ms 프리롤 버퍼가 내장된 순수 Rust 로컬 VAD, Whisper 전사, 7개 언어 정지/수정/확인 구문 인식, 실행 도중 대기열을 무효화하고 방향을 바꾸는 Mid-Turn Steering 지원.
- **마우스를 빼앗지 않는 포인터 리스** — 클릭하는 순간에만 커서를 빌려 이동 변위를 완벽히 보정하며, 호버 파킹, 사용자 입력 시 즉시 양보 및 자동 재개, `<50ms` `Esc` 두 번 누르기 하드웨어 비상 정지를 제공합니다.
- **자유 이동 플로팅 볼 & 초안 영구 보존** — 화면 캡처에서 제외되는(`WDA_EXCLUDEFROMCAPTURE`) 멀티 모니터 플로팅 볼과 SQLite WAL 기반 영구 명령 입력창.
- **실시간 화면 주석 & 양방향 WebView2 컨트롤 센터** — 클릭 투과 투명 오버레이로 대상 강조 및 티치 모드 안내(로컬 스크롤 추적 지원); 내장 WebView2 컨트롤 센터에서 공급자 전환, Windows DPAPI 키 암호화 저장 및 원클릭 Auto-Probe 가능.
- **비전 우선 + MCP & Skills 하이브리드** — 멀티 모니터 고 DPI 2x 정밀 줌, 클릭 전 시각 검증, 선택적 UIA 스냅, 20초 팝업 링 버퍼에 더해 Stdio/HTTP MCP 클라이언트와 선언적 Skills를 네이티브 통합.
- **모델 독립성 & 자동 장애 조치** — OpenAI(Chat Completions / Responses), Anthropic Messages, DeepSeek, 호환 게이트웨이, 로컬 Ollama/vLLM 지원, 자동 프로토콜 감지 및 서킷 브레이커 기반 Failover 제공.
- **심층 방어 로컬 보안 & 업로드 전 프라이버시 마스킹** — `swoop-policy`가 비밀번호 관리자와 위험 GUI/MCP 명령을 로컬에서 강제 차단하고 업로드 전 민감 창을 자동 마스킹하며, OS 암호화 금고와 일별 JSONL 감사 로그를 기록합니다.

## 주요 기능

| 서브시스템 | 핵심 기능 |
| --- | --- |
| **코어 오케스트레이션** (`swoop-core`) | 상태 머신, 계획 → 마스킹 → 정책 → 시각 검증 → GUI/MCP 하이브리드 실행, 중도 수정, 자동 재개, 루프 방지, JSONL 감사 |
| **로컬 보안 정책** (`swoop-policy`) | 프로세스 차단/허용 목록, 민감 창·파괴적 단축키 확인, MCP/CLI 위험 명령 감지, 스텝·예산 한도 |
| **비전 및 프라이버시** (`swoop-vision`) | 멀티 모니터 고 DPI 매핑, 모델별 해상도 스케일링, SIMD JPEG, 2x 정밀 줌, 클릭 전 검증, 로컬 스크롤 추적, 민감 창 자동 마스킹, 20초 링 버퍼 |
| **음성 및 스티어링** (`swoop-voice`) | 7개 언어 정지/수정/확인 구문, 300ms 프리롤 로컬 VAD, `cpal` 마이크 레벨 측정, Whisper 클라이언트, `SteeringController` |
| **모델 게이트웨이** (`swoop-models`) | OpenAI / Anthropic / DeepSeek / Ollama 어댑터, 자동 프로토콜 프로브(`probe_provider`), 서킷 브레이커 `FailoverOperatorModel` |
| **하이브리드 MCP & Skills** (`swoop-tools`) | GUI·주석·MCP 통합 스키마, Stdio/HTTP JSON-RPC 2.0 MCP 클라이언트, `ToolRegistry`, 선언적 TOML `Skills` |
| **크로스 플랫폼 백엔드** (`swoop-platform`) | 네이티브 Windows(DXGI → GDI, 포인터 리스, UIA, 더블 `Esc`), macOS(`screencapture` / AppleScript), Linux(Wayland/X11), `MockPlatform` |
| **저장소 및 금고** (`swoop-storage`) | SQLite WAL(초안·명령 기록·세션·UI 설정), TOML 설정, Windows DPAPI / macOS Keychain / Linux `0600` 금고 |
| **데스크톱 앱 & CLI** (`apps/`) | 플로팅 볼, 영구 입력창, 투명 주석 오버레이, 양방향 WebView2 컨트롤 센터, 전체 `swoop` CLI, 30개 시나리오 벤치마크 |

## 아키텍처

```text
Swoop/
├── apps/
│   ├── swoop-desktop/          # 플로팅 볼, 투명 주석 오버레이, 양방향 WebView2 컨트롤 센터
│   └── swoop-cli/              # CLI (check / run / key / mic / probe / eval / skills / audit / history)
├── crates/
│   ├── swoop-core/             # 상태 머신, 중도 수정, 시각 검증, 프라이버시 마스킹, MCP 통합
│   ├── swoop-policy/           # 로컬 보안 정책 (GUI + MCP 도구 보호 및 예산 제한)
│   ├── swoop-models/           # OpenAI / Anthropic 어댑터, Auto-Probe, 장애 조치 라우터
│   ├── swoop-tools/            # GUI/주석 스키마, Stdio/HTTP MCP 클라이언트, Skills
│   ├── swoop-vision/           # 멀티 모니터 DPI, 2x 줌, 검증, 추적, 마스킹, 링 버퍼
│   ├── swoop-voice/            # 로컬 VAD, cpal 측정, Whisper, 7개 언어 구문 감지
│   ├── swoop-storage/          # SQLite WAL, TOML 설정, DPAPI / Keychain / Unix 금고
│   ├── swoop-telemetry/        # 구조화 로깅, 비밀 마스킹, 일별 JSONL 감사, 크래시 훅
│   └── swoop-platform/         # Windows / macOS / Linux 백엔드, 포인터 리스, Mock
├── evals/                      # 30개 시나리오 오프라인 데스크톱 & 보안 벤치마크
└── scripts/                    # Windows 포터블 릴리스 패키징 스크립트 (경로 익명화 + SHA-256)
```

**핵심 기술 스택**: Rust (Edition 2024, Tokio) · Win32 / Direct2D · WebView2 · SQLite (WAL) · MCP

## 빠른 시작

- **시스템 요구 사항**: Windows 10 (2004+) / 11 x64(전체 네이티브 UI), macOS / Linux 백엔드 지원; 소스 빌드 시 Rust `1.89+` (Edition 2024) 필요

```powershell
git clone https://github.com/LingWei888/Swoop.git
cd Swoop

cargo test --workspace --all-targets
cargo run -p swoop-cli -- eval
cargo run -p swoop-cli -- check
cargo run -p swoop-cli -- key set OPENAI_API_KEY sk-your-key
cargo run -p swoop-cli -- run --dry-run "오늘 회의록을 정리해 줘"
cargo run -p swoop-desktop

# Windows 포터블 릴리스 ZIP 패키징 (SHA256SUMS.txt 포함)
.\scripts\package-windows.ps1
```

## 보안 및 개인정보

> [!WARNING]
> 데스크톱 제어 AI는 실제 마우스 및 키보드 입력을 실행하며 설정된 공급자에게 화면이나 오디오를 전송할 수 있습니다. 낯선 작업은 먼저 `--dry-run` 또는 `--teach` 모드로 확인하세요.

- **로컬 우선 · 텔레메트리 없음**: 중앙 서버가 없으며 사용 데이터를 수집하지 않습니다.
- **확정적 정책 & 자동 프라이버시 마스킹**: 비밀번호 관리자와 위험 GUI/MCP 명령을 차단하고, 업로드 전 민감 창을 자동 마스킹합니다.
- **OS 암호화 금고 & 감사 로그**: 키는 DPAPI / Keychain / `0600`에 암호화 저장되며 JSONL 감사 및 크래시 로그에서 비밀 값이 자동 마스킹됩니다. 자세한 내용은 [SECURITY.md](SECURITY.md)를 참고하세요.

## FAQ

<details>
<summary><strong>마우스나 키보드 제어권을 놓고 충돌하지 않나요?</strong></summary>

아니요. 포인터 리스로 유휴 순간에만 커서를 빌려 이동 변위를 복원하며, 사용자 입력 시 즉시 양보합니다. `Esc` 두 번 누르기로 `<50ms` 내에 즉시 중단하고 모든 키를 해제합니다.

</details>

<details>
<summary><strong>로컬 데이터는 어디에 저장되나요?</strong></summary>

모든 데이터는 `~/.swoop`(Windows: `%USERPROFILE%\.swoop`)에 저장됩니다: `config.toml`, `vault/`, `swoop.db`, `skills/`, `logs/`(일별 JSONL 감사 및 `crashes.jsonl`).

</details>

<details>
<summary><strong>macOS와 Linux도 지원하나요?</strong></summary>

네. Windows는 플로팅 볼, 투명 주석, 양방향 WebView2 컨트롤 센터를 포함한 전체 UI를 제공하며, macOS 및 Linux 백엔드도 `swoop-platform`에 네이티브 구현되어 CI에서 검증됩니다.

</details>

## 기여하기

버그 제보 및 기능 제안은 [GitHub Issues](https://github.com/LingWei888/Swoop/issues)로, 보안 취약점은 [SECURITY.md](SECURITY.md)를 통해 비공개로 제보해 주세요.

**기술 스택**: Rust · Tokio · Win32 / Direct2D · WebView2 · SQLite · MCP

## Star History

[![Star History Chart](https://api.star-history.com/svg?repos=LingWei888/Swoop&type=Date)](https://www.star-history.com/#LingWei888/Swoop&Date)

## 라이선스

[MIT](LICENSE) © Swoop Contributors
