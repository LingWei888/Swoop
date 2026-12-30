<div align="center">

<img src="apps/swoop-desktop/assets/icons/swoop-butterfly.svg" width="80" height="80" alt="Swoop Logo" />

# Swoop

### Açık Kaynaklı, Yerel Öncelikli Masaüstü Kontrol Yapay Zeka Asistanı

**Konuşun veya yazın — Swoop ekranınızı gerçek zamanlı görür, farenizi elinizden almadan masaüstünüzü yönetir, canlı ekran içi işaretlerle yol gösterir ve katı yerel güvenlik politikaları altında görsel kontrolü MCP araçlarıyla birleştirir.**

[![Website](https://img.shields.io/badge/Website-swoop.autos-0EA5E9.svg)](https://swoop.autos)
[![CI](https://github.com/LingWei888/Swoop/actions/workflows/ci.yml/badge.svg)](https://github.com/LingWei888/Swoop/actions/workflows/ci.yml)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-lightgrey.svg)](#hızlı-başlangıç)
[![Built with Rust](https://img.shields.io/badge/built%20with-Rust%202024%20%7C%20Direct2D%20%7C%20WebView2-orange.svg)](#mimari)
[![License: MIT](https://img.shields.io/badge/License-MIT-green.svg)](LICENSE)

[English](README.md) | [简体中文](README_ZH.md) | [繁體中文](README_ZH-TW.md) | [日本語](README_JA.md) | [한국어](README_KO.md) | Türkçe | [Русский](README_RU.md) | [Deutsch](README_DE.md)

**[İndir (swoop.autos)](https://swoop.autos/#download) · [Ekran Görüntüleri](#ekran-görüntüleri) · [Neden Swoop?](#neden-swoop) · [Özellikler](#özellikler) · [Mimari](#mimari) · [Hızlı Başlangıç](#hızlı-başlangıç) · [Güvenlik ve Gizlilik](#güvenlik-ve-gizlilik) · [SSS](#sss)**

<br />

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/overview-dark-en.png" />
  <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/overview-light-en.png" />
  <img src="docs/screenshots/overview-dark-en.png" alt="Swoop Control Center" width="92%" />
</picture>

</div>

## Ekran Görüntüleri

| **Model Kanalları & Auto-Probe** | **Ses & Live-WebRTC İş Birliği** |
| :---: | :---: |
| ![Model Channels](docs/screenshots/providers-dark-en.png) | ![Voice & Live Collaboration](docs/screenshots/voice-dark-en.png) |
| **Hibrit MCP & Skills** | **Yerel Güvenlik Politikaları** |
| ![Skills & MCP](docs/screenshots/skills-dark-en.png) | ![Security Policy](docs/screenshots/policy-dark-en.png) |

<details>
<summary><strong>Daha Fazlası: Oturumlar, 30 Günlük Kullanım ve Denetim Kaydı</strong></summary>
<br />
<p align="center">
  <img src="docs/screenshots/sessions-dark-en.png" alt="Swoop Sessions & Usage" width="90%" />
</p>
</details>

## Neden Swoop?

**Swoop**, hızlı, şeffaf, modelden bağımsız ve çok platformlu bir masaüstü yardımcı pilotu olarak Rust ile sıfırdan inşa edilmiştir:

- **Ses & Metin, Çalışırken Yönlendirme** — 300ms ön tamponlu saf Rust yerel VAD, Whisper dökümü, 7 dilde durdurma/düzeltme/onay ifadeleri ve sıradaki adımları anında güncelleyen Mid-Turn Steering.
- **Farenizi Asla Çalmaz** — İmleç Kiralama (Pointer Lease) yalnızca tıklama anında imleci ödünç alır ve hareket farkınızı korur; kullanıcı müdahalesinde anında durur (isteğe bağlı otomatik devam) ve `<50ms` çift `Esc` donanım acil durdurması sunar.
- **Sürüklenebilir Yüzen Küre & Kaybolmayan Taslaklar** — Ekran görüntülerinde görünmeyen (`WDA_EXCLUDEFROMCAPTURE`) çoklu ekran yüzen küre ve SQLite WAL destekli kalıcı komut kutusu.
- **Canlı Ekran İşaretleri & Çift Yönlü WebView2 Kontrol Merkezi** — Yerel kaydırma takipli tıklama-geçirgen şeffaf katman, Teach modu ve tek tıkla sağlayıcı değiştirme, DPAPI anahtar şifreleme ile canlı Auto-Probe sunan gömülü WebView2 Kontrol Merkezi.
- **Görsel Öncelikli + MCP & Skills Hibrit Gücü** — Çoklu ekran 2x hassas yakınlaştırma, tıklama öncesi görsel doğrulama, isteğe bağlı UIA hizalama ve 20 saniyelik açılır pencere tamponunun yanında yerel Stdio/HTTP MCP istemcileri ve bildirimsel Skills.
- **Modelden Bağımsız ve Dayanıklı** — OpenAI (Chat Completions & Responses), Anthropic Messages, DeepSeek, uyumlu geçitler ve yerel Ollama/vLLM desteği; otomatik protokol algılama ve devre kesicili yedekleme (Failover).
- **Katmanlı Yerel Güvenlik & Yükleme Öncesi Maskeleme** — `swoop-policy` şifre yöneticilerini ve riskli GUI/MCP komutlarını engeller, hassas pencereleri gönderim öncesi karartır, OS şifreli kasa (DPAPI / Keychain / Linux `0600`) ve günlük JSONL denetim kayıtları tutar.

## Özellikler

| Alt Sistem | Yetenekler |
| --- | --- |
| **Çekirdek Orkestrasyon** (`swoop-core`) | Durum makinesi, Planla → Maskele → Politika → Doğrula → GUI/MCP Yürüt döngüsü, çalışma ortası yönlendirme, otomatik devam, döngü koruma ve JSONL denetim |
| **Yerel Güvenlik Politikası** (`swoop-policy`) | Süreç engelleme/izin listeleri, hassas pencere ve yıkıcı kısayol onayı, MCP/CLI tehlikeli komut koruması, adım ve bütçe limitleri |
| **Görüntü ve Gizlilik** (`swoop-vision`) | Çoklu ekran DPI eşleme, modele göre ölçekleme, SIMD JPEG, 2x hassas yakınlaştırma, tıklama öncesi doğrulama, yerel kaydırma takibi, hassas pencere maskeleme ve 20sn halka tampon |
| **Ses ve Yönlendirme** (`swoop-voice`) | 7 dilde durdurma/düzeltme/onay, 300ms ön tamponlu VAD, `cpal` mikrofon ölçümü, Whisper istemcisi ve `SteeringController` |
| **Model Geçidi** (`swoop-models`) | OpenAI / Anthropic / DeepSeek / Ollama bağdaştırıcıları, otomatik algılama (`probe_provider`) ve devre kesicili `FailoverOperatorModel` |
| **Hibrit MCP & Skills** (`swoop-tools`) | GUI/İşaret/MCP şeması, Stdio/HTTP JSON-RPC 2.0 MCP istemcileri, `ToolRegistry` ve bildirimsel TOML `Skills` |
| **Çapraz Platform** (`swoop-platform`) | Yerel Windows (DXGI → GDI, Pointer Lease, UIA, çift `Esc`), macOS (`screencapture` / AppleScript), Linux (Wayland/X11) ve `MockPlatform` |
| **Depolama ve Kasa** (`swoop-storage`) | SQLite WAL (taslaklar/geçmiş/oturumlar/tercihler), TOML yapılandırma ve DPAPI / Keychain / Linux `0600` kasa |
| **Masaüstü & CLI** (`apps/`) | Yüzen küre, kalıcı giriş kutusu, şeffaf katman, çift yönlü WebView2 Kontrol Merkezi, tam `swoop` CLI ve 30 senaryolu değerlendirme paketi |

## Mimari

```text
Swoop/
├── apps/
│   ├── swoop-desktop/          # Yüzen küre, şeffaf işaret katmanı ve çift yönlü WebView2 Kontrol Merkezi
│   └── swoop-cli/              # CLI (check / run / key / mic / probe / eval / skills / audit / history)
├── crates/
│   ├── swoop-core/             # Durum makinesi, yönlendirme, görsel doğrulama, maskeleme ve MCP döngüsü
│   ├── swoop-policy/           # Yerel güvenlik politikası (GUI + MCP araç koruması ve bütçe sınırı)
│   ├── swoop-models/           # OpenAI / Anthropic bağdaştırıcıları, Auto-Probe ve Failover yönlendirici
│   ├── swoop-tools/            # GUI/İşaret şeması, Stdio/HTTP MCP istemcileri, ToolRegistry ve Skills
│   ├── swoop-vision/           # Çoklu ekran DPI, 2x yakınlaştırma, doğrulama, takip, maskeleme, halka tampon
│   ├── swoop-voice/            # Yerel VAD, cpal ölçümü, Whisper istemcisi ve 7 dilli ifade algılama
│   ├── swoop-storage/          # SQLite WAL, TOML ayarları ve DPAPI / Keychain / Unix kasası
│   ├── swoop-telemetry/        # Yapılandırılmış günlük, gizli veri temizleme, günlük JSONL ve çökme kancası
│   └── swoop-platform/         # Windows / macOS / Linux arka uçları, Pointer Lease ve MockPlatform
├── evals/                      # 30 senaryolu çevrimdışı masaüstü ve güvenlik ölçüm paketi
└── scripts/                    # Windows taşınabilir sürüm paketleyici (yol temizleme + SHA-256)
```

**Temel Teknoloji Yığını**: Rust (Edition 2024, Tokio) · Win32 / Direct2D · WebView2 · SQLite (WAL) · MCP

## Hızlı Başlangıç

- **Sistem Gereksinimleri**: Windows 10 (2004+) / 11 x64 (tam masaüstü arayüzü), macOS ve Linux arka uç desteği; kaynaktan derleme için Rust `1.89+` (Edition 2024)

```powershell
git clone https://github.com/LingWei888/Swoop.git
cd Swoop

cargo test --workspace --all-targets
cargo run -p swoop-cli -- eval
cargo run -p swoop-cli -- check
cargo run -p swoop-cli -- key set OPENAI_API_KEY sk-your-key
cargo run -p swoop-cli -- run --dry-run "Bugünkü toplantı notlarını düzenle"
cargo run -p swoop-desktop

# Taşınabilir Windows ZIP sürümü oluştur (SHA256SUMS.txt ile)
.\scripts\package-windows.ps1
```

## Güvenlik ve Gizlilik

> [!WARNING]
> Masaüstü kontrol ajanları gerçek fare ve klavye eylemleri gerçekleştirebilir ve yapılandırdığınız sağlayıcılara ekran görüntüsü/ses gönderebilir. Yeni iş akışlarını önce `--dry-run` veya `--teach` modunda deneyin.

- **Yerel Öncelikli, Sıfır Telemetri**: Merkezi sunucu veya veri toplama yoktur.
- **Sert Yerel Politika & Maskeleme**: Şifre yöneticileri ve tehlikeli GUI/MCP komutları engellenir; hassas pencereler yükleme öncesi karartılır.
- **Şifreli Kasa & Temizlenmiş Günlükler**: Anahtarlar DPAPI / Keychain / `0600` içinde saklanır; JSONL denetim ve çökme günlükleri anahtarları otomatik maskeler. Bkz. [SECURITY.md](SECURITY.md).

## SSS

<details>
<summary><strong>Swoop fare veya klavye kontrolü için benimle çatışır mı?</strong></summary>

Hayır. Pointer Lease yalnızca fareniz durduğunda imleci ödünç alır, hareket farkınızı korur ve müdahale ettiğinizde anında durur. İki kez `Esc` basmak `<50ms` içinde tüm işlemi keser ve tuşları serbest bırakır.

</details>

<details>
<summary><strong>Yerel verilerim nerede saklanır?</strong></summary>

Tüm veriler `~/.swoop` (Windows'ta `%USERPROFILE%\.swoop`) altındadır: `config.toml`, `vault/`, `swoop.db`, `skills/` ve `logs/` (günlük JSONL denetim ve `crashes.jsonl`).

</details>

<details>
<summary><strong>macOS ve Linux destekleniyor mu?</strong></summary>

Evet. Windows tam masaüstü arayüzü sunarken, macOS ve Linux arka uçları `swoop-platform` altında yerel olarak desteklenir ve CI üzerinde doğrulanır.

</details>

## Katkıda Bulunma

Hata bildirimleri ve öneriler için [GitHub Issues](https://github.com/LingWei888/Swoop/issues) sayfasını kullanabilirsiniz; güvenlik açıklarını [SECURITY.md](SECURITY.md) üzerinden özel olarak bildirin.

**Teknoloji Yığını**: Rust · Tokio · Win32 / Direct2D · WebView2 · SQLite · MCP

## Star History

[![Star History Chart](https://api.star-history.com/svg?repos=LingWei888/Swoop&type=Date)](https://www.star-history.com/#LingWei888/Swoop&Date)

## Lisans

[MIT](LICENSE) © Swoop Contributors
