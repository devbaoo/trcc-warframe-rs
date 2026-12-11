@echo off
cd /d "%~dp0"
set "EXE=%~dp0trcc-warframe-rs.exe"
if not exist "%EXE%" set "EXE=%~dp0target\release\trcc-warframe-rs.exe"
if not exist "%EXE%" (
    echo [ERROR] Khong tim thay trcc-warframe-rs.exe!
    pause
    exit /b 1
)

powershell -NoProfile -ExecutionPolicy Bypass -Command ^
  "$s = Join-Path ([Environment]::GetFolderPath('Startup')) 'TRCC-Warframe-RS.lnk';" ^
  "$ws = New-Object -ComObject WScript.Shell;" ^
  "$sc = $ws.CreateShortcut($s);" ^
  "$sc.TargetPath = '%EXE%';" ^
  "$sc.WorkingDirectory = '%~dp0';" ^
  "$sc.WindowStyle = 7;" ^
  "$sc.Description = 'TRCC Warframe RS - Ultra-Light LCD Controller';" ^
  "$sc.Save();" ^
  "Write-Host 'Da cai dat tu dong khoi dong cung Windows:' $s"
pause
