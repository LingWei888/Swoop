<#
.SYNOPSIS
    Generate latest.json, releases/manifest.json, SHA256SUMS.txt from dist/ ZIPs and optionally deploy to swoop.autos.
.EXAMPLE
    powershell -ExecutionPolicy Bypass -File .\scripts\publish-release.ps1 -NotesZh "新增自动更新检测" -NotesEn "Added automatic update check"
#>
param(
    [string]$Version = "",
    [string]$NotesZh = "初始正式发布：支持语音与文字双控中途改口、非抢占式指针租约、视觉+MCP 混合执行、屏幕标注教学模式、上传前隐私脱敏以及内置 swoop.autos 自动版本更新检测。",
    [string]$NotesEn = "Initial release: voice & text mid-turn steering, non-preemptive pointer lease, Vision + MCP hybrid execution, Teach Mode screen annotations, pre-upload privacy masking, and built-in swoop.autos update detection.",
    [string]$NotesZhTw = "初始正式發布：支援語音與文字雙控中途改口、非搶佔式指標租約、視覺+MCP 混合執行、螢幕標註教學模式、上傳前隱私遮罩，以及內建 swoop.autos 自動版本更新偵測。",
    [string]$NotesJa = "初回正式リリース：音声＆テキスト途中変更、マウスを奪わない Pointer Lease、視覚＋MCP ハイブリッド実行、透過オーバーレイ＆ティーチモード、送信前プライバシーマスク、swoop.autos 連動アップデート検出を搭載。",
    [string]$WebsiteDir = "",
    [string]$BaseUrl = "https://swoop.autos",
    [switch]$Mandatory
)

$ErrorActionPreference = "Stop"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
if (-not $WebsiteDir) {
    $WebsiteDir = (Resolve-Path (Join-Path $RepoRoot "..\website")).Path
}

if (-not $Version) {
    $CargoToml = Get-Content (Join-Path $RepoRoot "Cargo.toml") -Raw
    if ($CargoToml -match 'version\s*=\s*"([^"]+)"') {
        $Version = $Matches[1]
    } else {
        throw "Could not parse workspace version from Cargo.toml"
    }
}

$Tag = "v$Version"
$DistDir = Join-Path $RepoRoot "dist"
$ReleaseSubDir = Join-Path $WebsiteDir "releases\download\$Tag"
New-Item -ItemType Directory -Force -Path $ReleaseSubDir | Out-Null

$LiveZipName = "Swoop-$Tag-Windows-x64-Live-WebRTC-Portable.zip"
$StdZipName  = "Swoop-$Tag-Windows-x64-Portable.zip"

$Artifacts = [ordered]@{}
$ShaLines = @()

foreach ($pair in @(
    @{ Key = "windows-x64-live-webrtc"; Name = $LiveZipName },
    @{ Key = "windows-x64-portable";    Name = $StdZipName }
)) {
    $src = Join-Path $DistDir $pair.Name
    if (Test-Path $src) {
        $dst = Join-Path $ReleaseSubDir $pair.Name
        Copy-Item $src $dst -Force
        $hash = (Get-FileHash -Algorithm SHA256 $dst).Hash.ToLower()
        $size = (Get-Item $dst).Length
        $Artifacts[$pair.Key] = [ordered]@{
            filename   = $pair.Name
            url        = "$BaseUrl/releases/download/$Tag/$($pair.Name)"
            sha256     = $hash
            size_bytes = $size
        }
        $ShaLines += "$hash  releases/download/$Tag/$($pair.Name)"
    }
}

if ($Artifacts.Count -eq 0) {
    throw "No release ZIPs found in $DistDir for $Tag. Run scripts\package-windows.ps1 first."
}

$PubDate = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ")
$ReleaseEntry = [ordered]@{
    version               = $Version
    tag                   = $Tag
    pub_date              = $PubDate
    release_page          = "$BaseUrl/#download"
    changelog_url         = "$BaseUrl/#changelog"
    notes                 = [ordered]@{
        "zh-CN" = $NotesZh
        "en-US" = $NotesEn
        "zh-TW" = $NotesZhTw
        "ja-JP" = $NotesJa
    }
    min_supported_version = "0.1.0"
    mandatory             = [bool]$Mandatory
    artifacts             = $Artifacts
}

$Utf8NoBom = [System.Text.UTF8Encoding]::new($false)

# Write latest.json (UTF-8 without BOM for strict JSON parsers)
$LatestPath = Join-Path $WebsiteDir "latest.json"
[System.IO.File]::WriteAllText($LatestPath, ($ReleaseEntry | ConvertTo-Json -Depth 6), $Utf8NoBom)

# Write SHA256SUMS.txt
$ShaPath = Join-Path $WebsiteDir "SHA256SUMS.txt"
[System.IO.File]::WriteAllText($ShaPath, ($ShaLines -join "`n") + "`n", $Utf8NoBom)

# Merge into releases/manifest.json
$ManifestPath = Join-Path $WebsiteDir "releases\manifest.json"
$ExistingReleases = @()
if (Test-Path $ManifestPath) {
    try {
        $prev = Get-Content $ManifestPath -Raw | ConvertFrom-Json
        if ($prev.releases) {
            $ExistingReleases = @($prev.releases | Where-Object { $_.version -ne $Version })
        }
    } catch {}
}
$AllReleases = @($ReleaseEntry) + $ExistingReleases
$ManifestObj = [ordered]@{
    updated_at = $PubDate
    latest     = $Version
    releases   = $AllReleases
}
[System.IO.File]::WriteAllText($ManifestPath, ($ManifestObj | ConvertTo-Json -Depth 8), $Utf8NoBom)

Write-Host "Release metadata generated for $Tag :" -ForegroundColor Green
Write-Host "  latest.json   : $LatestPath"
Write-Host "  manifest.json : $ManifestPath"
Write-Host "  SHA256SUMS    : $ShaPath"
