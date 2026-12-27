$HostName = "com.shieldblock.ytdlp"
$RepoDir = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
$ManifestPath = Join-Path $RepoDir "$HostName.json"

foreach ($rp in @(
  "HKCU:\Software\Google\Chrome\NativeMessagingHosts\$HostName",
  "HKCU:\Software\Microsoft\Edge\NativeMessagingHosts\$HostName"
)) {
  if (Test-Path $rp) {
    Remove-Item -Path $rp -Recurse -Force
    Write-Host "Removed $rp"
  }
}

if (Test-Path $ManifestPath) {
  Remove-Item -Path $ManifestPath -Force
  Write-Host "Removed $ManifestPath"
}

Write-Host "ShieldBlock Rust Native Host uninstalled." -ForegroundColor Green
