# kage redeploy — one command: stop → rebuild release → relaunch watchdog.
#
# Use this to restart kage *with the latest code*. (`/restart` in TG only
# respawns the same binary; it can't rebuild because the running exe is
# locked.) Run from anywhere:
#
#   pwsh -NoProfile -ExecutionPolicy Bypass -File scripts\redeploy.ps1
#
# A build failure aborts before relaunch, so the last-good binary keeps
# running until you fix the build.

$ErrorActionPreference = 'Continue'
$repo = Split-Path -Parent $PSScriptRoot          # scripts\ -> repo root
$watchdog = Join-Path $PSScriptRoot 'kage-watchdog.ps1'

Write-Host "[redeploy] stopping watchdog + kage + codex..."
# Match the watchdog by its -File arg only, so this script (and your own
# shell) are never caught by the filter.
Get-CimInstance Win32_Process -Filter "Name='pwsh.exe'" |
    Where-Object { $_.CommandLine -match '-File\s+\S*kage-watchdog' } |
    ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
Stop-Process -Name kage, codex -Force -ErrorAction SilentlyContinue
Start-Sleep -Seconds 2

Write-Host "[redeploy] building release (binary now unlocked)..."
Push-Location $repo
cargo build --release
$buildOk = ($LASTEXITCODE -eq 0)
Pop-Location
if (-not $buildOk) {
    Write-Error "[redeploy] build FAILED — not relaunching; previous binary stays put."
    exit 1
}

Write-Host "[redeploy] launching watchdog (detached, hidden)..."
Start-Process pwsh -ArgumentList @(
    '-NoProfile', '-WindowStyle', 'Hidden', '-ExecutionPolicy', 'Bypass', '-File', $watchdog
)
Start-Sleep -Seconds 4
$up = [bool](Get-Process kage -ErrorAction SilentlyContinue)
Write-Host "[redeploy] done. kage running: $up"
