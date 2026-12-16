@echo off
setlocal
set "USER_STARTUP=%APPDATA%\Microsoft\Windows\Start Menu\Programs\Startup"

net session >nul 2>&1
if %errorlevel% neq 0 (
    powershell -NoProfile -Command "Start-Process -FilePath 'cmd.exe' -Verb RunAs -ArgumentList '/c \"\"%~f0\"\" \"\"%USER_STARTUP%\"\"'"
    exit /b
)

if not "%~1"=="" set "USER_STARTUP=%~1"

schtasks /End /TN "TRCC-Warframe-RS-Boot" >nul 2>&1
schtasks /Delete /TN "TRCC-Warframe-RS-Boot" /F >nul 2>&1
taskkill /F /IM trcc-warframe-rs.exe >nul 2>&1
if exist "%USER_STARTUP%\TRCC-Warframe-RS-Tray.lnk" del /F /Q "%USER_STARTUP%\TRCC-Warframe-RS-Tray.lnk" >nul 2>&1
if exist "%USER_STARTUP%\TRCC-Warframe-RS.lnk" del /F /Q "%USER_STARTUP%\TRCC-Warframe-RS.lnk" >nul 2>&1

echo Da go bo Boot Task TRCC-Warframe-RS-Boot!
pause
