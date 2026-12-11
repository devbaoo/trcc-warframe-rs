<#
.SYNOPSIS
  Creates or removes a Windows Startup shortcut for trcc-warframe-rs.
#>
param(
    [switch]$Uninstall
)

$startupDir = [Environment]::GetFolderPath("Startup")
$lnkPath = Join-Path $startupDir "TRCC-Warframe-RS.lnk"

if ($Uninstall) {
    if (Test-Path $lnkPath) {
        Remove-Item $lnkPath -Force
        Write-Host "Removed startup shortcut: $lnkPath"
    } else {
        Write-Host "Startup shortcut not found."
    }
    exit 0
}

$exe = Join-Path $PSScriptRoot "target\release\trcc-warframe-rs.exe"
if (!(Test-Path $exe)) {
    Write-Error "Release binary not found: $exe"
    exit 1
}

$ws = New-Object -ComObject WScript.Shell
$sc = $ws.CreateShortcut($lnkPath)
$sc.TargetPath = $exe
$sc.WorkingDirectory = $PSScriptRoot
$sc.WindowStyle = 7 # Minimized / hidden
$sc.Description = "TRCC Warframe RS - Ultra-Light LCD Daemon"
$sc.Save()
Write-Host "Installed startup shortcut: $lnkPath"
