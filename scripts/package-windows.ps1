<#
.SYNOPSIS
    Build and package Swoop Windows x64 Portable Release ZIP with sanitized binary paths and SHA-256 checksums.
.EXAMPLE
    .\scripts\package-windows.ps1
    .\scripts\package-windows.ps1 -Toolchain "+1.95"
    .\scripts\package-windows.ps1 -Toolchain "+1.95" -LiveWebRtc
#>
param(
    [string]$Toolchain = "",
    [switch]$LiveWebRtc,
    [switch]$SkipBuild
)

$ErrorActionPreference = "Stop"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
Set-Location $RepoRoot

# Extract workspace version from Cargo.toml
$CargoToml = Get-Content (Join-Path $RepoRoot "Cargo.toml") -Raw
if ($CargoToml -match 'version\s*=\s*"([^"]+)"') {
    $Version = $Matches[1]
} else {
    throw "Could not parse workspace version from Cargo.toml"
}

$EditionSuffix = if ($LiveWebRtc) { "-Live-WebRTC" } else { "" }
$ArtifactName = "Swoop-v$Version-Windows-x64$EditionSuffix-Portable"
$DistDir = Join-Path $RepoRoot "dist"
$StageDir = Join-Path $DistDir $ArtifactName
$ZipPath = Join-Path $DistDir "$ArtifactName.zip"

if (-not $SkipBuild) {
    $CargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE ".cargo" }
    $RemapFlags = "--remap-path-prefix=$RepoRoot=/swoop --remap-path-prefix=$CargoHome=/cargo"
    $env:RUSTFLAGS = if ($env:RUSTFLAGS) { "$env:RUSTFLAGS $RemapFlags" } else { $RemapFlags }

    $CargoArgs = @()
    if ($Toolchain) { $CargoArgs += $Toolchain }
    if ($LiveWebRtc) {
        $CargoArgs += @("build", "--release", "-p", "swoop-cli", "-p", "swoop-desktop", "--features", "swoop-desktop/live-webrtc")
        Write-Host "Building Swoop v$Version Live-WebRTC release binaries (sanitized paths)..." -ForegroundColor Cyan
    } else {
        $CargoArgs += @("build", "--workspace", "--release")
        Write-Host "Building Swoop v$Version release binaries (sanitized paths)..." -ForegroundColor Cyan
    }
    & cargo @CargoArgs
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build --release failed with exit code $LASTEXITCODE"
    }
}

$ReleaseDir = Join-Path $RepoRoot "target\release"
$RequiredBins = @("swoop.exe", "swoop-desktop.exe")
foreach ($bin in $RequiredBins) {
    $p = Join-Path $ReleaseDir $bin
    if (-not (Test-Path $p)) {
        throw "Expected release binary not found: $p"
    }
}

if (Test-Path $StageDir) {
    Get-ChildItem -Force $StageDir | Remove-Item -Recurse -Force
}
if (Test-Path $ZipPath) { Remove-Item -Force $ZipPath }
if (-not (Test-Path $StageDir)) {
    New-Item -ItemType Directory -Force -Path $StageDir | Out-Null
}
New-Item -ItemType Directory -Force -Path (Join-Path $StageDir "evals") | Out-Null

foreach ($bin in $RequiredBins) {
    Copy-Item (Join-Path $ReleaseDir $bin) (Join-Path $StageDir $bin)
}
foreach ($doc in @("LICENSE", "SECURITY.md", "README.md", "README_ZH.md")) {
    $src = Join-Path $RepoRoot $doc
    if (Test-Path $src) {
        Copy-Item $src (Join-Path $StageDir $doc)
    }
}
Copy-Item (Join-Path $RepoRoot "evals\scenarios.json") (Join-Path $StageDir "evals\scenarios.json")

# Generate SHA256SUMS.txt
$HashLines = @()
Get-ChildItem -File -Recurse $StageDir | Sort-Object FullName | ForEach-Object {
    $hash = (Get-FileHash -Algorithm SHA256 $_.FullName).Hash.ToLower()
    $rel = $_.FullName.Substring($StageDir.Length + 1).Replace('\', '/')
    $HashLines += "$hash  $rel"
}
Set-Content -Path (Join-Path $StageDir "SHA256SUMS.txt") -Value $HashLines -Encoding UTF8

Write-Host "Compressing $ZipPath ..." -ForegroundColor Cyan
Compress-Archive -Path "$StageDir\*" -DestinationPath $ZipPath -CompressionLevel Optimal

$ZipHash = (Get-FileHash -Algorithm SHA256 $ZipPath).Hash.ToLower()
Write-Host "Release package ready:" -ForegroundColor Green
Write-Host "  ZIP    : $ZipPath"
Write-Host "  SHA256 : $ZipHash"
