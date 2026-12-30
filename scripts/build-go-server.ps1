#requires -Version 7.0
<#
.SYNOPSIS
    Fast pure-Go cross-compilation of shiguang-server for Linux x86_64 (static, zero CGO).
.EXAMPLE
    pwsh -File scripts/build-go-server.ps1
    pwsh -File scripts/build-go-server.ps1 -SkipWebBuild
    pwsh -File scripts/build-go-server.ps1 -TargetOS windows -TargetArch amd64
#>
[CmdletBinding()]
param(
    [string]$TargetOS = 'linux',
    [string]$TargetArch = 'amd64',
    [switch]$SkipWebBuild,
    [string]$OutFile = ''
)

$ErrorActionPreference = 'Stop'
$sw = [Diagnostics.Stopwatch]::StartNew()
$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$goDir = Join-Path $repoRoot 'server/go-server'
$webDist = Join-Path $repoRoot 'server/shiguang-server/web-dist'
$embedDist = Join-Path $goDir 'internal/webassets/dist'

if (-not $SkipWebBuild) {
    Write-Host '[1/3] Building Web console (vite.web.config.ts)...'
    Push-Location $repoRoot
    try {
        & npm run web:build
        if ($LASTEXITCODE -ne 0) { throw 'npm run web:build failed' }
    } finally { Pop-Location }
}

Write-Host '[2/3] Syncing web-dist into Go embed directory...'
if (Test-Path -LiteralPath $embedDist) {
    Remove-Item -LiteralPath $embedDist -Recurse -Force
}
New-Item -ItemType Directory -Force -Path $embedDist | Out-Null
Copy-Item -Path (Join-Path $webDist '*') -Destination $embedDist -Recurse -Force

if ([string]::IsNullOrWhiteSpace($OutFile)) {
    $ext = if ($TargetOS -eq 'windows') { '.exe' } else { '' }
    $OutFile = Join-Path $goDir "dist/shiguang-server-$TargetOS-$TargetArch$ext"
}
New-Item -ItemType Directory -Force -Path (Split-Path -Parent $OutFile) | Out-Null

Write-Host "[3/3] Cross-compiling shiguang-server ($TargetOS/$TargetArch, CGO_ENABLED=0)..."
$prevGOOS = $env:GOOS
$prevGOARCH = $env:GOARCH
$prevCGO = $env:CGO_ENABLED
$prevToolchain = $env:GOTOOLCHAIN
Push-Location $goDir
try {
    $env:GOOS = $TargetOS
    $env:GOARCH = $TargetArch
    $env:CGO_ENABLED = '0'
    $env:GOTOOLCHAIN = 'local'
    & go build -trimpath -ldflags '-s -w' -o $OutFile ./cmd/shiguang-server
    if ($LASTEXITCODE -ne 0) { throw 'go build failed' }
} finally {
    Pop-Location
    $env:GOOS = $prevGOOS
    $env:GOARCH = $prevGOARCH
    $env:CGO_ENABLED = $prevCGO
    $env:GOTOOLCHAIN = $prevToolchain
}

$sw.Stop()
$item = Get-Item -LiteralPath $OutFile
$hash = (Get-FileHash -LiteralPath $OutFile -Algorithm SHA256).Hash.ToLowerInvariant()
$sizeMB = [Math]::Round($item.Length / 1MB, 2)
Write-Host "Built $OutFile ($sizeMB MB, sha256=$hash) in $([Math]::Round($sw.Elapsed.TotalSeconds, 2))s"
