<div align="center">

<img src="apps/swoop-desktop/assets/icons/swoop-butterfly.svg" width="80" height="80" alt="Swoop Logo" />

# Swoop

### Открытый локальный ИИ-ассистент нового поколения для управления рабочим столом

**Скажите или напишите, что нужно сделать — Swoop видит экран в реальном времени, управляет компьютером не перехватывая вашу мышь, подсказывает прямо поверх интерфейса и объединяет визуальный контроль с MCP-инструментами под жёсткой локальной политикой безопасности.**

[![Website](https://img.shields.io/badge/Website-swoop.autos-0EA5E9.svg)](https://swoop.autos)
[![CI](https://github.com/LingWei888/Swoop/actions/workflows/ci.yml/badge.svg)](https://github.com/LingWei888/Swoop/actions/workflows/ci.yml)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-lightgrey.svg)](#быстрый-старт)
[![Built with Rust](https://img.shields.io/badge/built%20with-Rust%202024%20%7C%20Direct2D%20%7C%20WebView2-orange.svg)](#архитектура)
[![License: MIT](https://img.shields.io/badge/License-MIT-green.svg)](LICENSE)

[English](README.md) | [简体中文](README_ZH.md) | [繁體中文](README_ZH-TW.md) | [日本語](README_JA.md) | [한국어](README_KO.md) | [Türkçe](README_TR.md) | Русский | [Deutsch](README_DE.md)

**[Скачать (swoop.autos)](https://swoop.autos/#download) · [Скриншоты](#скриншоты) · [Почему Swoop?](#почему-swoop) · [Возможности](#возможности) · [Архитектура](#архитектура) · [Быстрый старт](#быстрый-старт) · [Безопасность и приватность](#безопасность-и-приватность) · [FAQ](#faq)**

<br />

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/overview-dark-en.png" />
  <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/overview-light-en.png" />
  <img src="docs/screenshots/overview-dark-en.png" alt="Swoop Control Center" width="92%" />
</picture>

</div>

## Скриншоты

| **Каналы моделей и Auto-Probe** | **Голос и Live-WebRTC** |
| :---: | :---: |
| ![Model Channels](docs/screenshots/providers-dark-en.png) | ![Voice & Live Collaboration](docs/screenshots/voice-dark-en.png) |
| **Гибридные MCP и Skills** | **Локальная политика безопасности** |
| ![Skills & MCP](docs/screenshots/skills-dark-en.png) | ![Security Policy](docs/screenshots/policy-dark-en.png) |

<details>
<summary><strong>Ещё: история сессий, аналитика за 30 дней и журнал аудита</strong></summary>
<br />
<p align="center">
  <img src="docs/screenshots/sessions-dark-en.png" alt="Swoop Sessions & Usage" width="90%" />
</p>
</details>

## Почему Swoop?

**Swoop** создан с нуля на Rust как быстрый, прозрачный, независимый от моделей и кроссплатформенный ассистент рабочего стола:

- **Голос и текст с корректировкой на лету** — локальный VAD на чистом Rust с предбуфером 300ms, транскрибация Whisper, распознавание фраз остановки/коррекции/подтверждения на 7 языках и мгновенное перенаправление (Mid-Turn Steering).
- **Не отбирает мышь** — Pointer Lease одалживает курсор лишь на момент клика с компенсацией вашего смещения, поддерживает парковку при наведении, мгновенно уступает при вмешательстве пользователя (с опциональным автопродолжением) и гарантирует аппаратную остановку за `<50ms` по двойному `Esc`.
- **Свободный плавающий виджет и сохранность черновиков** — невидимый для скриншотов (`WDA_EXCLUDEFROMCAPTURE`) виджет с памятью позиции на нескольких мониторах и поле ввода на SQLite WAL, не теряющее текст при потере фокуса.
- **Экранные аннотации и двусторонний Центр управления WebView2** — прозрачный слой с локальным отслеживанием прокрутки и режимом Teach, а также встроенный центр управления WebView2 с переключением провайдеров, шифрованием ключей через DPAPI и кнопкой Auto-Probe.
- **Визуальный контроль + MCP и Skills** — мультимониторный 2x точный зум, визуальная проверка перед кликом, опциональная привязка UIA и 20-секундный буфер всплывающих окон в связке с нативными Stdio/HTTP MCP-клиентами и декларативными Skills.
- **Свобода моделей и отказоустойчивость** — OpenAI (Chat Completions & Responses), Anthropic Messages, DeepSeek, совместимые шлюзы и локальный Ollama/vLLM с авто-пробингом (`swoop probe`) и автоматическим Failover с circuit breaker.
- **Эшелонированная безопасность и маскирование до отправки** — `swoop-policy` блокирует менеджеры паролей и опасные GUI/MCP команды, закрашивает чувствительные окна перед загрузкой, шифрует ключи в системном хранилище (DPAPI / Keychain / Linux `0600`) и ведёт ежедневный журнал аудита JSONL.

## Возможности

| Подсистема | Возможности |
| --- | --- |
| **Ядро оркестрации** (`swoop-core`) | Конечный автомат, цикл План → Маскирование → Политика → Проверка → GUI/MCP, правка на лету, автопродолжение, защита от зацикливания и аудит JSONL |
| **Локальная политика** (`swoop-policy`) | Чёрный/белый список процессов, подтверждение опасных окон и горячих клавиш, защита MCP/CLI от разрушительных команд, лимиты шагов и бюджета |
| **Зрение и приватность** (`swoop-vision`) | Мультимониторный DPI, адаптивное масштабирование, SIMD JPEG, 2x зум, проверка перед кликом, трекинг прокрутки, маскирование окон и 20-сек кольцевой буфер |
| **Голос и управление** (`swoop-voice`) | Фразы на 7 языках, локальный VAD (300ms), замер микрофона `cpal`, клиент Whisper и `SteeringController` |
| **Шлюз моделей** (`swoop-models`) | OpenAI / Anthropic / DeepSeek / Ollama адаптеры, авто-пробинг (`probe_provider`) и отказоустойчивый `FailoverOperatorModel` |
| **Гибридный MCP и Skills** (`swoop-tools`) | Схема GUI/Аннотации/MCP, JSON-RPC 2.0 `StdioMcpClient` и `HttpMcpClient`, `ToolRegistry` и декларативные TOML `Skills` |
| **Кроссплатформенность** (`swoop-platform`) | Windows (DXGI → GDI, Pointer Lease, UIA, двойной `Esc`), macOS (`screencapture` / AppleScript), Linux (Wayland/X11) и `MockPlatform` |
| **Хранилище и секреты** (`swoop-storage`) | SQLite WAL (черновики, история, сессии, настройки), TOML и DPAPI / Keychain / Linux `0600` |
| **Десктоп и CLI** (`apps/`) | Плавающий виджет, поле ввода, прозрачный оверлей, двусторонний WebView2-центр, полный `swoop` CLI и 30 сценариев бенчмарка |

## Архитектура

```text
Swoop/
├── apps/
│   ├── swoop-desktop/          # Виджет, прозрачный оверлей и двусторонний центр управления WebView2
│   └── swoop-cli/              # CLI (check / run / key / mic / probe / eval / skills / audit / history)
├── crates/
│   ├── swoop-core/             # Конечный автомат, корректировка, проверка, маскирование и цикл MCP
│   ├── swoop-policy/           # Движок безопасности (GUI + MCP инструменты и контроль бюджета)
│   ├── swoop-models/           # OpenAI / Anthropic адаптеры, Auto-Probe и Failover-маршрутизатор
│   ├── swoop-tools/            # Схема GUI/Аннотации, Stdio/HTTP MCP-клиенты, ToolRegistry и Skills
│   ├── swoop-vision/           # Мультимониторный DPI, 2x зум, проверка, трекинг, маскирование, буфер
│   ├── swoop-voice/            # Локальный VAD, cpal, Whisper и детектор фраз на 7 языках
│   ├── swoop-storage/          # SQLite WAL, TOML и DPAPI / Keychain / Unix хранилище
│   ├── swoop-telemetry/        # Логирование, очистка секретов, ежедневный JSONL и crash-хук
│   └── swoop-platform/         # Бэкенды Windows / macOS / Linux, Pointer Lease и MockPlatform
├── evals/                      # 30 офлайн-сценариев тестирования и проверки безопасности
└── scripts/                    # Скрипт сборки портативной версии Windows (очистка путей + SHA-256)
```

**Стек технологий**: Rust (Edition 2024, Tokio) · Win32 / Direct2D · WebView2 · SQLite (WAL) · MCP

## Быстрый старт

- **Требования**: Windows 10 (2004+) / 11 x64 (полный нативный интерфейс), бэкенды macOS и Linux; для сборки из исходников нужен Rust `1.89+` (Edition 2024)

```powershell
git clone https://github.com/LingWei888/Swoop.git
cd Swoop

cargo test --workspace --all-targets
cargo run -p swoop-cli -- eval
cargo run -p swoop-cli -- check
cargo run -p swoop-cli -- key set OPENAI_API_KEY sk-your-key
cargo run -p swoop-cli -- run --dry-run "Систематизируй заметки сегодняшней встречи"
cargo run -p swoop-desktop

# Собрать портативный Windows ZIP-релиз (с SHA256SUMS.txt)
.\scripts\package-windows.ps1
```

## Безопасность и приватность

> [!WARNING]
> Десктопные ИИ-агенты выполняют реальные действия мышью и клавиатурой и отправляют скриншоты/аудио настроенным вами провайдерам. Проверяйте незнакомые сценарии в режиме `--dry-run` или `--teach`.

- **Локальный приоритет и ноль телеметрии**: никаких центральных серверов и сбора аналитики.
- **Жёсткие правила и маскирование**: менеджеры паролей и опасные GUI/MCP команды блокируются; чувствительные окна закрашиваются перед отправкой.
- **Шифрованное хранилище и аудит**: ключи хранятся через DPAPI / Keychain / `0600`; логи аудита JSONL и отчёты о сбоях автоматически очищают секреты. Подробнее — в [SECURITY.md](SECURITY.md).

## FAQ

<details>
<summary><strong>Будет ли Swoop бороться со мной за мышь или клавиатуру?</strong></summary>

Нет. Pointer Lease одалживает курсор лишь в момент простоя мыши с компенсацией вашего смещения, мгновенно уступает при вашем вмешательстве, а двойной `Esc` прерывает работу менее чем за `50ms` и отпускает все клавиши.

</details>

<details>
<summary><strong>Где хранятся локальные данные?</strong></summary>

Всё хранится в `~/.swoop` (на Windows — `%USERPROFILE%\.swoop`): `config.toml`, `vault/`, `swoop.db`, `skills/` и `logs/` (ежедневный JSONL аудит и `crashes.jsonl`).

</details>

<details>
<summary><strong>Поддерживаются ли macOS и Linux?</strong></summary>

Да. Windows предоставляет полный графический интерфейс (виджет, прозрачные аннотации, WebView2-центр), а бэкенды macOS и Linux реализованы в `swoop-platform` и проверяются в CI.

</details>

## Участие в разработке

Сообщайте об ошибках и идеях через [GitHub Issues](https://github.com/LingWei888/Swoop/issues); о проблемах безопасности сообщайте приватно согласно [SECURITY.md](SECURITY.md).

**Стек**: Rust · Tokio · Win32 / Direct2D · WebView2 · SQLite · MCP

## Star History

[![Star History Chart](https://api.star-history.com/svg?repos=LingWei888/Swoop&type=Date)](https://www.star-history.com/#LingWei888/Swoop&Date)

## Лицензия

[MIT](LICENSE) © Swoop Contributors
