#requires -Version 7.0
<#
.SYNOPSIS
    Build shiguang-device.exe in either 'embedded' (pre-configured, hides URL & credential inputs)
    or 'custom' (manual setup) packaging mode. Secrets are passed via compile-time env vars only.
.EXAMPLE
    # Embedded pre-configured build (hides domain & credential inputs, auto-connects & autostart)
    pwsh -File scripts/build-device-exe.ps1 -Mode embedded -ServerUrl https://your-server.example/shiguang -BootstrapToken sg_xxx

    # General custom build (shows URL & credential inputs)
    pwsh -File scripts/build-device-exe.ps1 -Mode custom
#>
[CmdletBinding()]
param(
    [ValidateSet('embedded', 'custom')]
    [string]$Mode = 'embedded',
    [string]$ServerUrl = '',
    [string]$BootstrapToken = '',
    [string]$OutDir = (Join-Path $PSScriptRoot '../release/current')
)

$ErrorActionPreference = 'Stop'
if ($Mode -eq 'embedded' -and ([string]::IsNullOrWhiteSpace($ServerUrl) -or [string]::IsNullOrWhiteSpace($BootstrapToken))) {
    throw "Mode 'embedded' requires both -ServerUrl and -BootstrapToken."
}

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$prevMode = $env:SHIGUANG_DEVICE_MODE
$prevUrl = $env:SHIGUANG_DEVICE_DEFAULT_URL
$prevTok = $env:SHIGUANG_DEVICE_BOOTSTRAP_TOKEN
try {
    $env:SHIGUANG_DEVICE_MODE = $Mode
    $env:SHIGUANG_DEVICE_DEFAULT_URL = $ServerUrl.Trim().TrimEnd('/')
    $env:SHIGUANG_DEVICE_BOOTSTRAP_TOKEN = $BootstrapToken.Trim()
    cargo build --manifest-path (Join-Path $repoRoot 'server/Cargo.toml') --locked --release --bin shiguang-device
    if ($LASTEXITCODE -ne 0) { throw 'cargo build shiguang-device failed' }
    $src = Join-Path $repoRoot 'server/target/release/shiguang-device.exe'
    New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
    $dest = Join-Path (Resolve-Path $OutDir).Path 'shiguang-device.exe'
    Copy-Item -LiteralPath $src -Destination $dest -Force
    $hash = (Get-FileHash -LiteralPath $dest -Algorithm SHA256).Hash
    Write-Host "Built shiguang-device.exe (mode=$Mode) -> $dest ($((Get-Item $dest).Length) bytes, sha256=$hash)"
} finally {
    $env:SHIGUANG_DEVICE_MODE = $prevMode
    $env:SHIGUANG_DEVICE_DEFAULT_URL = $prevUrl
    $env:SHIGUANG_DEVICE_BOOTSTRAP_TOKEN = $prevTok
}
