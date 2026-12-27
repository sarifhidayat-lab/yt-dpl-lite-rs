param(
  [string]$ExtensionId = "",
  [string]$BinaryPath = ""
)

$ErrorActionPreference = "Stop"
$HostName = "com.shieldblock.ytdlp"
$RepoDir = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
if (-not $BinaryPath) {
  $BinaryPath = Join-Path $RepoDir "target\release\yt-native-host.exe"
}
$ManifestPath = Join-Path $RepoDir "$HostName.json"

Write-Host "`n=== ShieldBlock Rust Native Host Installer (Windows) ===" -ForegroundColor Cyan

if (-not (Test-Path $BinaryPath)) {
  Write-Host "Release binary not found at $BinaryPath. Building with cargo..." -ForegroundColor Yellow
  Push-Location $RepoDir
  try { cargo build --release } finally { Pop-Location }
}

if (-not (Test-Path $BinaryPath)) {
  Write-Error "Failed to locate or build $BinaryPath"
  exit 1
}

if (-not $ExtensionId) {
  Write-Host "`nOpen ShieldBlock -> YouTube Setup (or chrome://extensions) and paste your 32-char Extension ID:" -ForegroundColor Green
  $ExtensionId = (Read-Host "Extension ID").Trim()
}

if ($ExtensionId -notmatch '^[a-p]{32}$') {
  Write-Error "Invalid Chrome Extension ID '$ExtensionId'. Expected 32 lowercase letters (a-p)."
  exit 1
}

$manifestObj = [ordered]@{
  name            = $HostName
  description     = "ShieldBlock Rust native host for fast YouTube downloads"
  path            = $BinaryPath
  type            = "stdio"
  allowed_origins = @("chrome-extension://$ExtensionId/")
}

# Write UTF-8 WITHOUT BOM (PowerShell 5.1 Set-Content -Encoding UTF8 writes a BOM Chrome rejects)
$jsonText = $manifestObj | ConvertTo-Json -Depth 4
[System.IO.File]::WriteAllText($ManifestPath, $jsonText, [System.Text.UTF8Encoding]::new($false))

$regPaths = @(
  "HKCU:\Software\Google\Chrome\NativeMessagingHosts\$HostName",
  "HKCU:\Software\Microsoft\Edge\NativeMessagingHosts\$HostName"
)

foreach ($rp in $regPaths) {
  New-Item -Path $rp -Force | Out-Null
  Set-ItemProperty -Path $rp -Name "(default)" -Value $ManifestPath
}

Write-Host "`nInstalled successfully (BOM-free UTF-8 manifest)!" -ForegroundColor Green
Write-Host "  Binary:   $BinaryPath"
Write-Host "  Manifest: $ManifestPath"
Write-Host "  Allowed:  chrome-extension://$ExtensionId/"
