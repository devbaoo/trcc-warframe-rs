@echo off
setlocal
cd /d "%~dp0"

rem Tu dong nang quyen Administrator (de tat duoc phien Admin cu va doc PawnIO CPU temp)
net session >nul 2>&1
if %errorlevel% neq 0 (
    powershell -NoProfile -Command "Start-Process -FilePath 'cmd.exe' -Verb RunAs -ArgumentList '/c \"\"%~f0\"\"'"
    exit /b
)

set "EXE=%~dp0trcc-warframe-rs.exe"
if not exist "%EXE%" set "EXE=%~dp0target\release\trcc-warframe-rs.exe"
if not exist "%EXE%" (
    echo [ERROR] Khong tim thay trcc-warframe-rs.exe!
    pause
    exit /b 1
)

rem Tat phien cu (ke ca phien dang chay quyen Admin)
taskkill /F /IM trcc-warframe-rs.exe >nul 2>&1
powershell -NoProfile -Command "Get-Process trcc-gui,trcc -ErrorAction SilentlyContinue | Where-Object { $_.SessionId -ne 0 } | Stop-Process -Force -ErrorAction SilentlyContinue"
timeout /t 1 /nobreak >nul

rem Khoi chay ngam trong System Tray
powershell -NoProfile -Command "Start-Process -FilePath '%EXE%' -WorkingDirectory '%~dp0' -WindowStyle Hidden"

timeout /t 2 /nobreak >nul
start "" "http://127.0.0.1:18420"
