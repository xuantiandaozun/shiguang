param(
    [Parameter(Mandatory = $true)]
    [string]$ServerUrl,
    [Parameter(Mandatory = $true)]
    [string]$Token,
    [int]$VersionCode = 0,
    [string]$VersionName = "",
    [string]$Notes = "修复与体验优化",
    [string]$ApkPath = "mobile\android\app\build\outputs\apk\debug\app-debug.apk",
    [switch]$ForceUpdate
)

$ErrorActionPreference = "Stop"
$gradleFile = Join-Path $PSScriptRoot "..\mobile\android\app\build.gradle.kts"
$gradleText = Get-Content $gradleFile -Raw -Encoding UTF8

if ($VersionCode -le 0) {
    if ($gradleText -match 'versionCode\s*=\s*(\d+)') {
        $VersionCode = [int]$Matches[1]
    } else {
        throw "无法从 build.gradle.kts 读取 versionCode"
    }
}
if ([string]::IsNullOrWhiteSpace($VersionName)) {
    if ($gradleText -match 'versionName\s*=\s*"([^"]+)"') {
        $VersionName = $Matches[1]
    } else {
        throw "无法从 build.gradle.kts 读取 versionName"
    }
}

$fullApk = Resolve-Path (Join-Path $PSScriptRoot "..\$ApkPath")
$base = $ServerUrl.TrimEnd('/')
$encodedNotes = [Uri]::EscapeDataString($Notes)
$encodedVer = [Uri]::EscapeDataString($VersionName)
$forceStr = if ($ForceUpdate) { "true" } else { "false" }
$url = "$base/api/v1/android/release/upload?version_code=$VersionCode&version_name=$encodedVer&notes=$encodedNotes&force_update=$forceStr"

Write-Host "Uploading $fullApk -> $url"
$resp = Invoke-RestMethod -Uri $url -Method Post -Headers @{ Authorization = "Bearer $Token" } -InFile $fullApk -ContentType "application/octet-stream"
$resp | ConvertTo-Json -Depth 5
