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
    [ValidatePattern('^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$')]
    [string]$DeviceVersion = '0.1.0',
    [switch]$SignUpdate,
    [string]$OutDir = (Join-Path $PSScriptRoot '../release/current')
)

$ErrorActionPreference = 'Stop'
if ($Mode -eq 'embedded' -and ([string]::IsNullOrWhiteSpace($ServerUrl) -or [string]::IsNullOrWhiteSpace($BootstrapToken))) {
    throw "Mode 'embedded' requires both -ServerUrl and -BootstrapToken."
}

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path

# Ensure YY-Thunks is available so shiguang-device.exe runs on Windows Server 2008/2008 R2/2012/Win7+
$yyDir = Join-Path $env:LOCALAPPDATA 'sg-build\yy-thunks'
$yyObj = Join-Path $yyDir 'build\native\objs\x64\YY_Thunks_for_Vista.obj'
if (-not (Test-Path -LiteralPath $yyObj)) {
    New-Item -ItemType Directory -Force -Path $yyDir | Out-Null
    $pkg = Join-Path $yyDir 'YY-Thunks.nupkg.zip'
    Write-Host "Downloading YY-Thunks for Windows Server 2008/2008 R2/Win7 compatibility..."
    & curl.exe -fsSL 'https://www.nuget.org/api/v2/package/YY-Thunks' -o $pkg
    if ($LASTEXITCODE -ne 0) { throw 'Failed to download YY-Thunks package' }
    Expand-Archive -LiteralPath $pkg -DestinationPath $yyDir -Force
    if (-not (Test-Path -LiteralPath $yyObj)) { throw "YY-Thunks obj missing after extract: $yyObj" }
}

if ($SignUpdate -and ($Mode -ne 'custom' -or $ServerUrl -or $BootstrapToken)) { throw 'Sign only generic custom updates without embedded server credentials.' }
$prevVersion = $env:SHIGUANG_DEVICE_VERSION
$prevMode = $env:SHIGUANG_DEVICE_MODE
$prevUrl = $env:SHIGUANG_DEVICE_DEFAULT_URL
$prevTok = $env:SHIGUANG_DEVICE_BOOTSTRAP_TOKEN
$prevThunk = $env:SHIGUANG_YY_THUNKS_OBJ
$prevRustflags = $env:RUSTFLAGS
try {
    $env:SHIGUANG_DEVICE_VERSION = $DeviceVersion
    $env:SHIGUANG_DEVICE_MODE = $Mode
    $env:SHIGUANG_DEVICE_DEFAULT_URL = $ServerUrl.Trim().TrimEnd('/')
    $env:SHIGUANG_DEVICE_BOOTSTRAP_TOKEN = $BootstrapToken.Trim()
    $env:SHIGUANG_YY_THUNKS_OBJ = $yyObj
    # Statically link MSVC CRT so target Windows Server machines do not require VC++ Redistributable.
    $env:RUSTFLAGS = if ([string]::IsNullOrWhiteSpace($prevRustflags)) {
        '-C target-feature=+crt-static'
    } else {
        "$prevRustflags -C target-feature=+crt-static"
    }
    cargo build --manifest-path (Join-Path $repoRoot 'server/Cargo.toml') --locked --release --bin shiguang-device
    if ($LASTEXITCODE -ne 0) { throw 'cargo build shiguang-device failed' }
    $src = Join-Path $repoRoot 'server/target/release/shiguang-device.exe'
    New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
    $dest = Join-Path (Resolve-Path $OutDir).Path 'shiguang-device.exe'
    Copy-Item -LiteralPath $src -Destination $dest -Force
    $hash = (Get-FileHash -LiteralPath $dest -Algorithm SHA256).Hash
    if ($SignUpdate) {
        $manifest = [ordered]@{ product = 'shiguang-device-windows-x86_64'; version = $DeviceVersion; size = (Get-Item -LiteralPath $dest).Length; sha256 = $hash.ToLowerInvariant() } | ConvertTo-Json -Compress
        [IO.File]::WriteAllText("$dest.json", $manifest, [Text.UTF8Encoding]::new($false))
        Push-Location $repoRoot
        try {
            & npx --no-install tauri signer sign "$dest.json"
            if ($LASTEXITCODE -ne 0) { throw 'Device manifest signing failed' }
        } finally { Pop-Location }
    }
    Write-Host "Built shiguang-device.exe (mode=$Mode, win-compat=Vista/Server2008+, crt=static) -> $dest ($((Get-Item $dest).Length) bytes, sha256=$hash)"
} finally {
    $env:SHIGUANG_DEVICE_VERSION = $prevVersion
    $env:SHIGUANG_DEVICE_MODE = $prevMode
    $env:SHIGUANG_DEVICE_DEFAULT_URL = $prevUrl
    $env:SHIGUANG_DEVICE_BOOTSTRAP_TOKEN = $prevTok
    $env:SHIGUANG_YY_THUNKS_OBJ = $prevThunk
    $env:RUSTFLAGS = $prevRustflags
}
