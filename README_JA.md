<div align="center">

<img src="apps/swoop-desktop/assets/icons/swoop-butterfly.svg" width="80" height="80" alt="Swoop Logo" />

# Swoop

### オープンソース・ローカルファーストの次世代デスクトップ操作 AI アシスタント

**声やテキストで指示するだけ — Swoop が画面をリアルタイムに認識し、マウスを奪わずにデスクトップを操作。画面上のライブ注釈でガイドし、ローカルの厳格な安全ポリシーのもとで視覚操作と MCP ツールを融合します。**

[![Website](https://img.shields.io/badge/公式サイト-swoop.autos-0EA5E9.svg)](https://swoop.autos/ja/)
[![CI](https://github.com/LingWei888/Swoop/actions/workflows/ci.yml/badge.svg)](https://github.com/LingWei888/Swoop/actions/workflows/ci.yml)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-lightgrey.svg)](#クイックスタート)
[![Built with Rust](https://img.shields.io/badge/built%20with-Rust%202024%20%7C%20Direct2D%20%7C%20WebView2-orange.svg)](#アーキテクチャ)
[![License: MIT](https://img.shields.io/badge/License-MIT-green.svg)](LICENSE)

[English](README.md) | [简体中文](README_ZH.md) | [繁體中文](README_ZH-TW.md) | 日本語 | [한국어](README_KO.md) | [Türkçe](README_TR.md) | [Русский](README_RU.md) | [Deutsch](README_DE.md)

**[ダウンロード (swoop.autos)](https://swoop.autos/ja/#download) · [画面プレビュー](#画面プレビュー) · [なぜ Swoop？](#なぜ-swoop) · [機能一覧](#機能一覧) · [アーキテクチャ](#アーキテクチャ) · [クイックスタート](#クイックスタート) · [安全性とプライバシー](#安全性とプライバシー) · [FAQ](#faq)**

<br />

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/overview-dark-en.png" />
  <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/overview-light-en.png" />
  <img src="docs/screenshots/overview-dark-en.png" alt="Swoop Control Center" width="92%" />
</picture>

<sub>Swoop デスクトップ コントロールセンター（Native Rust + WebView2）— GitHub のダーク／ライトテーマに自動対応</sub>

</div>

## 画面プレビュー

| **モデルチャネル＆自動検出** | **音声認識＆Live-WebRTC リアルタイム協調** |
| :---: | :---: |
| ![Model Channels](docs/screenshots/providers-dark-en.png) | ![Voice & Live Collaboration](docs/screenshots/voice-dark-en.png) |
| ChatGPT OAuth・OpenAI・Claude・DeepSeek・Gemini・ローカル Ollama をワンクリック切替（DPAPI 暗号化保護） | 設定不要の OS 標準音声認識、Whisper 文字起こし、OpenAI Realtime WebRTC に対応 |
| **ハイブリッド MCP ＆ Skills** | **ローカル強制安全ポリシー** |
| ![Skills & MCP](docs/screenshots/skills-dark-en.png) | ![Security Policy](docs/screenshots/policy-dark-en.png) |
| Stdio / HTTP MCP サーバーと宣言的 TOML Skills を統合し定型作業をミリ秒で実行 | パスワード管理アプリの遮断、決済・削除確認、危険コマンドブロック、予算上限をコード層で強制 |

<details>
<summary><strong>さらに見る：セッション履歴・30 日間トークン利用量・監査ログ</strong></summary>
<br />
<p align="center">
  <img src="docs/screenshots/sessions-dark-en.png" alt="Swoop Sessions & Usage" width="90%" />
</p>
</details>

## なぜ Swoop？

**Swoop** は Rust でゼロから設計された、高速・安全・モデル非依存のクロスプラットフォーム・デスクトップ AI 副操縦士です：

- **音声・テキスト両対応＆実行中の軌道修正** — 300ms プリロール付き純 Rust ローカル VAD、Whisper 文字起こし、7 言語の急停止・訂正・確認フレーズ検出、実行中の即座な方向転換（Mid-Turn Steering）に対応。
- **マウスを奪わないポインターリース** — クリックの一瞬だけカーソルを借用し物理移動量を正確に補正。ホバーメニュー待機、ユーザー操作時の即時一時停止＆自動再開、`<50ms` の `Esc` 2 回押しハードウェア緊急停止を備えます。
- **自由移動フローティングボール＆下書き永続化** — 画面キャプチャに映り込まない（`WDA_EXCLUDEFROMCAPTURE`）マルチモニター対応フローティングボールと、SQLite WAL でフォーカス移動時も絶対に入力を失わないコマンドボックス。
- **ライブ画面注釈＆双方向 WebView2 コントロールセンター** — クリック透過オーバーレイでターゲット強調とステップガイドを表示（ローカルスクロール追従対応）。WebView2 コントロールセンターからプロバイダ切替、DPAPI 暗号化キー保存、ワンクリック Auto-Probe が可能です。
- **ビジョン＋MCP＋Skills ハイブリッド実行** — 高 DPI 2x 精密ズーム、クリック前視覚検証、オプション UIA スナップ、20 秒ポップアップリングバッファに加え、Stdio/HTTP MCP クライアントと宣言的 Skills をネイティブ統合。
- **モデル非依存＆自動フェイルオーバー** — OpenAI（Chat Completions / Responses）、Anthropic Messages、DeepSeek、カスタム中継 API、ローカル Ollama/vLLM に対応し、自動プロトコル検出とサーキットブレーカー付きフェイルオーバーを提供。
- **ローカル多層防御＆アップロード前プライバシーマスク** — `swoop-policy` がパスワードマネージャーや危険な GUI/MCP コマンドをローカルで遮断し、機密ウィンドウを送信前に自動黒塗りマスク。OS ネイティブ暗号化ボルト（DPAPI / Keychain / Linux `0600`）と日次 JSONL 監査ログを搭載。

## 機能一覧

| サブシステム | 主な機能 |
| --- | --- |
| **コアオーケストレーション** (`swoop-core`) | 状態機械、計画 → マスク → ポリシー → 視覚検証 → GUI/MCP ハイブリッド実行、途中軌道修正、自動再開、ループ検知、JSONL 監査 |
| **ローカル安全ポリシー** (`swoop-policy`) | プロセス拒否/許可リスト、高リスク画面・破壊的ショートカット確認、MCP/CLI 危険コマンド検出、ステップ・予算上限 |
| **視覚・プライバシー** (`swoop-vision`) | マルチモニター DPI マッピング、モデル最適解像度スケーリング、SIMD JPEG、2x 精密ズーム、クリック前検証、スクロール追従、機密ウィンドウ自動マスク、20 秒リングバッファ |
| **音声・ステアリング** (`swoop-voice`) | 7 言語ストップ/訂正/確認語検知、300ms プリロール VAD、`cpal` マイク計測、Whisper クライアント、`SteeringController` |
| **モデルゲートウェイ** (`swoop-models`) | OpenAI / Anthropic / DeepSeek / Ollama アダプタ、自動プロトコル検出（`probe_provider`）、サーキットブレーカー付き `FailoverOperatorModel` |
| **ハイブリッド MCP＆Skills** (`swoop-tools`) | GUI・注釈・MCP 統一スキーマ、Stdio/HTTP JSON-RPC 2.0 MCP クライアント、`ToolRegistry`、宣言的 TOML `Skills` |
| **クロスプラットフォーム** (`swoop-platform`) | ネイティブ Windows（DXGI → GDI、ポインターリース、UIA、`Esc` 2 回押し）、macOS（`screencapture` / AppleScript）、Linux（Wayland/X11）、`MockPlatform` |
| **保存・認証ボルト** (`swoop-storage`) | SQLite WAL（下書き・履歴・セッション・UI 設定）、TOML 設定、DPAPI / Keychain / Linux `0600` ボルト |
| **デスクトップ＆CLI** (`apps/`) | フローティングボール、永続入力ボックス、透過注釈オーバーレイ、双方向 WebView2 コントロールセンター、フル機能 `swoop` CLI、30 シナリオベンチマーク |

## アーキテクチャ

```text
Swoop/
├── apps/
│   ├── swoop-desktop/          # フローティングボール・透過注釈・双方向 WebView2 コントロールセンター
│   └── swoop-cli/              # CLI（check / run / key / mic / probe / eval / skills / audit / history）
├── crates/
│   ├── swoop-core/             # 状態機械・軌道修正・視覚検証・プライバシーマスク・MCP 統合
│   ├── swoop-policy/           # ローカル安全ポリシー（GUI + MCP ツール保護＆予算制限）
│   ├── swoop-models/           # OpenAI / Anthropic アダプタ・Auto-Probe・フェイルオーバー
│   ├── swoop-tools/            # GUI/注釈スキーマ・Stdio/HTTP MCP クライアント・Skills
│   ├── swoop-vision/           # マルチモニター DPI・2x ズーム・検証・追従・マスク・リングバッファ
│   ├── swoop-voice/            # ローカル VAD・cpal 計測・Whisper・7 言語フレーズ検知
│   ├── swoop-storage/          # SQLite WAL・TOML 設定・DPAPI / Keychain / Unix ボルト
│   ├── swoop-telemetry/        # 構造化ログ・秘匿マスク・日次 JSONL 監査・クラッシュフック
│   └── swoop-platform/         # Windows / macOS / Linux バックエンド・ポインターリース・Mock
├── evals/                      # 30 シナリオ オフラインベンチマーク＆安全検証スイート
└── scripts/                    # Windows ポータブル版パッケージャ（パス匿名化＋SHA-256）
```

**技術スタック**：Rust (Edition 2024, Tokio) · Win32 / Direct2D · WebView2 · SQLite (WAL) · MCP

## クイックスタート

- **動作環境**：Windows 10 (2004+) / 11 x64（フル GUI 体験）、macOS / Linux ネイティブバックエンド対応；ソースビルドには Rust `1.89+`（Edition 2024）が必要

```powershell
git clone https://github.com/LingWei888/Swoop.git
cd Swoop

cargo test --workspace --all-targets
cargo run -p swoop-cli -- eval
cargo run -p swoop-cli -- check
cargo run -p swoop-cli -- key set OPENAI_API_KEY sk-your-key
cargo run -p swoop-cli -- run --dry-run "今日の議事録を整理して"
cargo run -p swoop-desktop

# Windows ポータブル版 ZIP をビルド（SHA256SUMS.txt 付き）
.\scripts\package-windows.ps1
```

## 安全性とプライバシー

> [!WARNING]
> デスクトップ操作 AI は実際にマウスやキーボードを操作し、設定されたプロバイダへ画面や音声を送信します。初めてのワークフローは必ず `--dry-run` または `--teach` で確認してください。

- **ローカルファースト・ゼロテレメトリ**：中央サーバーや利用データ収集は一切ありません。
- **強制ポリシー＆自動プライバシーマスク**：パスワードマネージャーや危険な GUI/MCP 操作を遮断し、機密ウィンドウを送信前に自動黒塗りします。
- **OS 暗号化ボルト＆監査ログ**：キーは DPAPI / Keychain / `0600` に保存し、JSONL 監査ログとクラッシュログから秘匿情報を自動マスクします。詳細は [SECURITY.md](SECURITY.md) をご覧ください。

## FAQ

<details>
<summary><strong>マウスやキーボードを奪われませんか？</strong></summary>

いいえ。ポインターリースにより静止時のみカーソルを借用して移動差分を補正し、ユーザー操作で即座に一時停止します。`Esc` 2 回押しで `<50ms` 以内に完全停止・キー解放を行います。

</details>

<details>
<summary><strong>ローカルデータはどこに保存されますか？</strong></summary>

すべて `~/.swoop`（Windows は `%USERPROFILE%\.swoop`）に保存されます：`config.toml`、`vault/`、`swoop.db`、`skills/`、`logs/`（日次 JSONL 監査ログおよび `crashes.jsonl`）。

</details>

<details>
<summary><strong>macOS や Linux でも使えますか？</strong></summary>

はい。Windows ではフル機能のフローティングボール・透過注釈・WebView2 コントロールセンターを提供し、macOS / Linux バックエンドも `swoop-platform` に実装され CI で検証されています。

</details>

## コントリビュート

バグ報告や提案は [GitHub Issues](https://github.com/LingWei888/Swoop/issues) へ、脆弱性の報告は [SECURITY.md](SECURITY.md) に従って非公開でご連絡ください。

**技術スタック**：Rust · Tokio · Win32 / Direct2D · WebView2 · SQLite · MCP

## Star History

[![Star History Chart](https://api.star-history.com/svg?repos=LingWei888/Swoop&type=Date)](https://www.star-history.com/#LingWei888/Swoop&Date)

## ライセンス

[MIT](LICENSE) © Swoop Contributors
