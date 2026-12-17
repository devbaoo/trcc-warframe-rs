@echo off
setlocal
set "INSTALL_DIR=C:\ProgramData\TRCC-Warframe-RS"

net session >nul 2>&1
if %errorlevel% neq 0 (
    if not exist "%INSTALL_DIR%" mkdir "%INSTALL_DIR%" >nul 2>&1
    echo %APPDATA%\Microsoft\Windows\Start Menu\Programs\Startup> "%INSTALL_DIR%\uninstall_env.txt"
    powershell -NoProfile -Command "Start-Process -FilePath '%~f0' -Verb RunAs"
    exit /b
)

set "USER_STARTUP=%APPDATA%\Microsoft\Windows\Start Menu\Programs\Startup"
if exist "%INSTALL_DIR%\uninstall_env.txt" (
    set /p USER_STARTUP=<"%INSTALL_DIR%\uninstall_env.txt"
    del /F /Q "%INSTALL_DIR%\uninstall_env.txt" >nul 2>&1
)

schtasks /End /TN "TRCC-Warframe-RS-Boot" >nul 2>&1
schtasks /Delete /TN "TRCC-Warframe-RS-Boot" /F >nul 2>&1
taskkill /F /IM trcc-warframe-rs.exe >nul 2>&1
if exist "%USER_STARTUP%\TRCC-Warframe-RS-Tray.lnk" del /F /Q "%USER_STARTUP%\TRCC-Warframe-RS-Tray.lnk" >nul 2>&1
if exist "%USER_STARTUP%\TRCC-Warframe-RS.lnk" del /F /Q "%USER_STARTUP%\TRCC-Warframe-RS.lnk" >nul 2>&1

echo Da go bo Boot Task TRCC-Warframe-RS-Boot!
pause
