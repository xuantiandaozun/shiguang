#requires -Version 7.0
# Load the current user's Windows-protected relay credential into the child only.
[CmdletBinding()]
param(
    [string]$ServerExe = (Join-Path $PSScriptRoot '../server/target/debug/shiguang-server.exe'),
    [string]$KeyFile = (Join-Path $env:LOCALAPPDATA 'ShiGuangServer/device-relay-oss.dpapi'),
    [string]$Bind = '127.0.0.1:18790',
    [string]$DataDir = (Join-Path $env:LOCALAPPDATA 'ShiGuangServer/data')
)
$ErrorActionPreference = 'Stop'
$key = ConvertFrom-SecureString (ConvertTo-SecureString ([IO.File]::ReadAllText($KeyFile))) -AsPlainText | ConvertFrom-Json
if (!$key.id -or !$key.secret) { throw '无法读取当前 Windows 用户的 OSS 中转凭证。' }
$start = [Diagnostics.ProcessStartInfo]::new((Resolve-Path -LiteralPath $ServerExe).Path)
$start.UseShellExecute = $false
$start.Environment['SHIGUANG_BIND'] = $Bind
$start.Environment['SHIGUANG_DATA_DIR'] = $DataDir
$start.Environment['SHIGUANG_OSS_ACCESS_KEY_ID'] = $key.id
$start.Environment['SHIGUANG_OSS_ACCESS_KEY_SECRET'] = $key.secret
$process = [Diagnostics.Process]::Start($start)
try { $process.WaitForExit(); exit $process.ExitCode }
finally { if (!$process.HasExited) { $process.Kill() }; $process.Dispose() }
