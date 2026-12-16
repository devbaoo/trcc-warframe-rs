@echo off
setlocal
cd /d "%~dp0"

rem Capture current user's APPDATA BEFORE elevating to Administrator/SYSTEM
set "USER_DATA_DIR=%APPDATA%\trcc-warframe-rs"
set "USER_STARTUP=%APPDATA%\Microsoft\Windows\Start Menu\Programs\Startup"
set "USER_FFMPEG=%USERPROFILE%\.local\bin\ffmpeg.exe"

net session >nul 2>&1
if %errorlevel% neq 0 (
    powershell -NoProfile -Command "Start-Process -FilePath 'cmd.exe' -Verb RunAs -ArgumentList '/c \"\"%~f0\"\" \"\"%USER_DATA_DIR%\"\" \"\"%USER_STARTUP%\"\" \"\"%USER_FFMPEG%\"\"'"
    exit /b
)

if not "%~1"=="" set "USER_DATA_DIR=%~1"
if not "%~2"=="" set "USER_STARTUP=%~2"
if not "%~3"=="" set "USER_FFMPEG=%~3"

set "SRC_DIR=%~dp0"
set "SRC_EXE=%SRC_DIR%trcc-warframe-rs.exe"
if not exist "%SRC_EXE%" (
    set "SRC_DIR=%~dp0target\release\"
    set "SRC_EXE=%~dp0target\release\trcc-warframe-rs.exe"
)
if not exist "%SRC_EXE%" (
    echo [ERROR] Khong tim thay trcc-warframe-rs.exe!
    pause
    exit /b 1
)

set "INSTALL_DIR=C:\ProgramData\TRCC-Warframe-RS"
echo [1/4] Dung phien cu...
schtasks /End /TN "TRCC-Warframe-RS-Boot" >nul 2>&1
taskkill /F /IM trcc-warframe-rs.exe >nul 2>&1
timeout /t 1 /nobreak >nul

echo [2/4] Cai dat vao %INSTALL_DIR%...
if not exist "%INSTALL_DIR%" mkdir "%INSTALL_DIR%"
copy /Y "%SRC_EXE%" "%INSTALL_DIR%\trcc-warframe-rs.exe" >nul
if exist "%SRC_DIR%libusb-1.0.dll" copy /Y "%SRC_DIR%libusb-1.0.dll" "%INSTALL_DIR%\libusb-1.0.dll" >nul
if exist "%SRC_DIR%pawnio\IntelMSR.bin" (
    if not exist "%INSTALL_DIR%\pawnio" mkdir "%INSTALL_DIR%\pawnio"
    copy /Y "%SRC_DIR%pawnio\IntelMSR.bin" "%INSTALL_DIR%\pawnio\IntelMSR.bin" >nul
)
if exist "%SRC_DIR%ffmpeg.exe" (
    copy /Y "%SRC_DIR%ffmpeg.exe" "%INSTALL_DIR%\ffmpeg.exe" >nul
) else if exist "%USER_FFMPEG%" (
    copy /Y "%USER_FFMPEG%" "%INSTALL_DIR%\ffmpeg.exe" >nul
)

echo [3/4] Dang ky Windows Boot Task (chay ngay khi bat may, truoc man hinh nhap mat khau)...
powershell -NoProfile -ExecutionPolicy Bypass -Command ^
  "$action = New-ScheduledTaskAction -Execute '%INSTALL_DIR%\trcc-warframe-rs.exe' -Argument '--headless --data-dir \"%USER_DATA_DIR%\"' -WorkingDirectory '%INSTALL_DIR%';" ^
  "$trigger = New-ScheduledTaskTrigger -AtStartup;" ^
  "$principal = New-ScheduledTaskPrincipal -UserId 'NT AUTHORITY\SYSTEM' -LogonType ServiceAccount -RunLevel Highest;" ^
  "$settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit (New-TimeSpan -Seconds 0) -RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1) -MultipleInstances IgnoreNew;" ^
  "Register-ScheduledTask -TaskName 'TRCC-Warframe-RS-Boot' -Action $action -Trigger $trigger -Principal $principal -Settings $settings -Force | Out-Null;" ^
  "Start-ScheduledTask -TaskName 'TRCC-Warframe-RS-Boot';" ^
  "Write-Host 'Da dang ky va khoi chay Boot Task TRCC-Warframe-RS-Boot thanh cong!'"

echo [4/4] Cap nhat icon System Tray sau khi dang nhap...
if exist "%USER_STARTUP%\TRCC-Warframe-RS.lnk" del /F /Q "%USER_STARTUP%\TRCC-Warframe-RS.lnk" >nul 2>&1
powershell -NoProfile -ExecutionPolicy Bypass -Command ^
  "$lnk = Join-Path '%USER_STARTUP%' 'TRCC-Warframe-RS-Tray.lnk';" ^
  "$ws = New-Object -ComObject WScript.Shell;" ^
  "$sc = $ws.CreateShortcut($lnk);" ^
  "$sc.TargetPath = '%INSTALL_DIR%\trcc-warframe-rs.exe';" ^
  "$sc.WorkingDirectory = '%INSTALL_DIR%';" ^
  "$sc.Description = 'TRCC Warframe RS Tray Remote';" ^
  "$sc.Save()"

echo.
echo ========================================================================
echo  XONG! Tu nay man hinh LCD se hien GIF ngay tu luc bat may (truoc khi
echo  nhap mat khau Windows), tu co PawnIO doc nhiet do CPU khong can UAC,
echo  va tu dong khoi dong lai neu co su co!
echo  Giao dien dieu khien: http://127.0.0.1:18420
echo ========================================================================
pause
