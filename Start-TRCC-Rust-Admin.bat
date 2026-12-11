@echo off
title TRCC Warframe RS (Admin - PawnIO CPU Temp)
cd /d "%~dp0"

set "EXE=%~dp0trcc-warframe-rs.exe"
if not exist "%EXE%" set "EXE=%~dp0target\release\trcc-warframe-rs.exe"
if not exist "%EXE%" (
    echo [ERROR] Khong tim thay trcc-warframe-rs.exe!
    pause
    exit /b 1
)

rem Chay quyen Admin: tu tat phien cu (ke ca phien Admin) roi khoi dong lai
powershell -NoProfile -Command "Start-Process -FilePath 'powershell.exe' -Verb RunAs -WindowStyle Hidden -ArgumentList '-NoProfile -WindowStyle Hidden -Command \"Get-Process trcc-gui,trcc,trcc-warframe-rs -EA 0 | Where-Object { $_.SessionId -ne 0 } | Stop-Process -Force -EA 0; Start-Sleep -Milliseconds 500; Start-Process -FilePath ''%EXE%'' -WorkingDirectory ''%~dp0'' -WindowStyle Hidden\"'"

timeout /t 2 /nobreak >nul
start "" "http://127.0.0.1:18420"
