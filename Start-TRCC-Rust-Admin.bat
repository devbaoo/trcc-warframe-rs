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

taskkill /F /IM trcc-gui.exe >nul 2>&1
taskkill /F /IM trcc.exe >nul 2>&1
taskkill /F /IM trcc-warframe-rs.exe >nul 2>&1
timeout /t 1 /nobreak >nul

powershell -NoProfile -Command "Start-Process -FilePath '%EXE%' -WorkingDirectory '%~dp0' -Verb RunAs -WindowStyle Hidden"
timeout /t 2 /nobreak >nul
start "" "http://127.0.0.1:18420"
