# Start-StreaDLNA.ps1 — launch both DLNA hosts reliably.
#   StreaMonitor : port 8200 (recordings: F:\StripChat, F:\Stripchat VR, Desktop\StreaMonitor)
#   Movies       : port 8201 (whatever folders you add in its web UI)
# Each host has its own web UI for managing folders:
#   http://<this-pc>:8200/   and   http://<this-pc>:8201/
# Re-running this script restarts both cleanly.

$ErrorActionPreference = 'SilentlyContinue'
$root = Split-Path -Parent $MyInvocation.MyCommand.Path
$exe  = Join-Path $root 'bin\Release\net8.0\StreaDLNA.exe'
if (-not (Test-Path $exe)) { Write-Host "Build first: dotnet build -c Release" -ForegroundColor Red; exit 1 }

$logDir = Join-Path $root 'logs'
New-Item -ItemType Directory -Force -Path $logDir | Out-Null

# Firewall: allow the exe + the two HTTP ports + SSDP (UDP 1900). Idempotent.
New-NetFirewallRule -DisplayName 'StreaDLNA (app)'  -Direction Inbound -Program $exe -Action Allow -Profile Any -ErrorAction SilentlyContinue | Out-Null
New-NetFirewallRule -DisplayName 'StreaDLNA 8200'    -Direction Inbound -Protocol TCP -LocalPort 8200 -Action Allow -Profile Any -ErrorAction SilentlyContinue | Out-Null
New-NetFirewallRule -DisplayName 'StreaDLNA 8201'    -Direction Inbound -Protocol TCP -LocalPort 8201 -Action Allow -Profile Any -ErrorAction SilentlyContinue | Out-Null
New-NetFirewallRule -DisplayName 'StreaDLNA SSDP'    -Direction Inbound -Protocol UDP -LocalPort 1900 -Action Allow -Profile Any -ErrorAction SilentlyContinue | Out-Null

# Stop any running instances so we start fresh.
Get-Process StreaDLNA -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 400

function Start-Host($name, $port) {
    $out = Join-Path $logDir "$name.log"
    Start-Process -FilePath $exe -ArgumentList @('--name', $name, '--port', "$port") `
        -WorkingDirectory $root -WindowStyle Hidden `
        -RedirectStandardOutput $out -RedirectStandardError (Join-Path $logDir "$name.err.log")
    Write-Host ("  {0,-12} -> http://localhost:{1}/   (log: {2})" -f $name, $port, $out)
}

Write-Host "Starting StreaDLNA hosts:" -ForegroundColor Cyan
Start-Host 'StreaMonitor' 8200
Start-Host 'Movies'       8201
Start-Sleep -Seconds 2
Write-Host "Done. Add folders via the web UIs above; they appear in SKYBOX -> Network." -ForegroundColor Green
