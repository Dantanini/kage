# kage watchdog — respawns the kage daemon when it exits.
#
# Usage (one-shot in foreground):
#   pwsh -NoProfile -ExecutionPolicy Bypass -File scripts\kage-watchdog.ps1
#
# Recommended (boot-time, headless): register with Task Scheduler
#   schtasks /Create /SC ONLOGON /TN kage-watchdog `
#     /TR "pwsh.exe -NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass `
#     -File C:\path\to\kage\scripts\kage-watchdog.ps1" /RL HIGHEST
#
# The script reads its environment from <data_dir>/.env (same file
# kage reads). Override `KAGE_V3_DATA_DIR` / `KAGE_BIN` via the env
# before launching the watchdog if your layout differs.
#
# A `/restart` TG admin command makes kage exit cleanly (code 0);
# the watchdog respawns it ~3s later. Crashes (non-zero exit) are
# handled the same way but with a 10s backoff so an unstable build
# doesn't pin a core at 100%.

param(
    [string]$DataDir = $env:KAGE_V3_DATA_DIR,
    [string]$KageBin = $env:KAGE_BIN
)

if (-not $DataDir) {
    $DataDir = "$env:USERPROFILE\kage-data"
    Write-Host "[watchdog] KAGE_V3_DATA_DIR unset, defaulting to $DataDir"
}

if (-not $KageBin) {
    $KageBin = "$PSScriptRoot\..\target\release\kage.exe"
    Write-Host "[watchdog] KAGE_BIN unset, defaulting to $KageBin"
}

if (-not (Test-Path $KageBin)) {
    Write-Error "[watchdog] kage binary not found at $KageBin"
    exit 1
}
if (-not (Test-Path $DataDir)) {
    Write-Error "[watchdog] data dir not found at $DataDir"
    exit 1
}

$env:KAGE_V3_DATA_DIR = $DataDir
# Tell kage it is supervised. On /restart it then exits cleanly and lets
# THIS loop respawn it, instead of self-spawning a replacement (which
# would collide with our respawn → two daemons → Telegram 409).
$env:KAGE_WATCHDOG = '1'
$LogPath = Join-Path $DataDir "kage.log"

# Backoff escalation — successive failures within 30s push the wait
# up so a crash loop doesn't busy-spin.
$LastStart = Get-Date
$Backoff = 3

while ($true) {
    Write-Host ("[watchdog] {0} starting kage..." -f (Get-Date -Format o))
    $proc = Start-Process -FilePath $KageBin `
        -NoNewWindow `
        -RedirectStandardOutput $LogPath `
        -RedirectStandardError "$LogPath.err" `
        -PassThru
    $proc.WaitForExit()
    $code = $proc.ExitCode
    $elapsed = (Get-Date) - $LastStart
    Write-Host ("[watchdog] {0} kage exited code={1} after {2:N1}s" `
        -f (Get-Date -Format o), $code, $elapsed.TotalSeconds)

    if ($elapsed.TotalSeconds -lt 30) {
        $Backoff = [Math]::Min($Backoff * 2, 60)
        Write-Host "[watchdog] short-lived; backoff = $Backoff s"
    } else {
        $Backoff = 3
    }

    Start-Sleep -Seconds $Backoff
    $LastStart = Get-Date
}
