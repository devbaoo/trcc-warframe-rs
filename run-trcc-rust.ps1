<#
.SYNOPSIS
  Stops Python TRCC (if running) so WinUSB releases 0416:5302, then launches trcc-warframe-rs.
#>
param(
    [switch]$OpenWebUI,
    [switch]$Admin
)

$exe = Join-Path $PSScriptRoot "target\release\trcc-warframe-rs.exe"
if (!(Test-Path $exe)) {
    Write-Error "Binary not found at $exe. Run 'cargo build --release' first."
    exit 1
}

# Stop existing Python TRCC or previous trcc-warframe-rs instances (WinUSB allows only 1 owner)
Get-Process -Name "trcc-gui", "trcc", "trcc-warframe-rs" -ErrorAction SilentlyContinue | Where-Object { $_.SessionId -ne 0 } | ForEach-Object {
    try { Stop-Process -Id $_.Id -Force -ErrorAction Stop } catch {}
}
Start-Sleep -Milliseconds 400

if ($Admin) {
    Start-Process -FilePath $exe -Verb RunAs
} else {
    Start-Process -FilePath $exe -WindowStyle Hidden
}

if ($OpenWebUI) {
    Start-Sleep -Milliseconds 900
    Start-Process "http://127.0.0.1:18420"
}
