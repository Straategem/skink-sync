# Start Skink Sync against the fake licence server, for testing on this PC.
#
#   powershell -ExecutionPolicy Bypass -File scripts\test-licence.ps1
#
# Starts licence-proxy\dev-server.mjs in its own window (if it isn't running yet), closes any
# running Skink Sync, then starts dist\Skink Sync.exe pointed at the fake server.
# Activate with any key of 8+ characters, e.g. SKNK-TEST-0001.

$root = Split-Path -Parent $PSScriptRoot
$api  = "http://127.0.0.1:8787"

$up = $false
try { Invoke-RestMethod "$api/" -TimeoutSec 2 | Out-Null; $up = $true } catch {}
if (-not $up) {
    Start-Process node -ArgumentList "`"$root\licence-proxy\dev-server.mjs`"" -WorkingDirectory $root
    Start-Sleep -Seconds 1
}

Get-Process | Where-Object { $_.ProcessName -eq "Skink Sync" } | Stop-Process
Start-Sleep -Seconds 1

$env:SKINK_LICENCE_API = $api
Start-Process "$root\dist\Skink Sync.exe"
Write-Host "Skink Sync started with the fake licence server ($api). Admin page: $api/"
