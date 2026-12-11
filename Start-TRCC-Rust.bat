@echo off
title TRCC Warframe RS
cd /d "%~dp0"

set "EXE=%~dp0trcc-warframe-rs.exe"
if not exist "%EXE%" set "EXE=%~dp0target\release\trcc-warframe-rs.exe"
if not exist "%EXE%" (
    echo [ERROR] Khong tim thay trcc-warframe-rs.exe!
    echo Hay giai nen toan bo file ZIP hoac build bang: cargo build --release
    pause
    exit /b 1
)

rem Dung ban TRCC cu / phien cu de nhuong cong WinUSB (0416:5302)
taskkill /F /IM trcc-gui.exe >nul 2>&1
taskkill /F /IM trcc.exe >nul 2>&1
taskkill /F /IM trcc-warframe-rs.exe >nul 2>&1
timeout /t 1 /nobreak >nul

rem Chay ngam trong System Tray (khong hien cua so den)
powershell -NoProfile -WindowStyle Hidden -Command "Start-Process -FilePath '%EXE%' -WorkingDirectory '%~dp0' -WindowStyle Hidden"

rem Mo giao dien dieu khien web
timeout /t 1 /nobreak >nul
start "" "http://127.0.0.1:18420"
