@echo off
setlocal
cd /d "%~dp0"

set "INSTALL_DIR=C:\ProgramData\TRCC-Warframe-RS"
if not exist "%INSTALL_DIR%" mkdir "%INSTALL_DIR%" >nul 2>&1

net session >nul 2>&1
if %errorlevel% neq 0 (
    rem Save current user's paths before elevating to Administrator/SYSTEM
    (
        echo %APPDATA%\trcc-warframe-rs
        echo %APPDATA%\Microsoft\Windows\Start Menu\Programs\Startup
        echo %USERPROFILE%\.local\bin\ffmpeg.exe
    ) > "%INSTALL_DIR%\install_env.txt"
    powershell -NoProfile -Command "Start-Process -FilePath '%~f0' -Verb RunAs"
    exit /b
)

set "USER_DATA_DIR=%APPDATA%\trcc-warframe-rs"
set "USER_STARTUP=%APPDATA%\Microsoft\Windows\Start Menu\Programs\Startup"
set "USER_FFMPEG=%USERPROFILE%\.local\bin\ffmpeg.exe"

if exist "%INSTALL_DIR%\install_env.txt" (
    set /p USER_DATA_DIR=<"%INSTALL_DIR%\install_env.txt"
    for /f "usebackq skip=1 delims=" %%A in ("%INSTALL_DIR%\install_env.txt") do (
        set "USER_STARTUP=%%A"
        goto :got_startup
    )
    :got_startup
    for /f "usebackq skip=2 delims=" %%A in ("%INSTALL_DIR%\install_env.txt") do (
        set "USER_FFMPEG=%%A"
        goto :got_ffmpeg
    )
    :got_ffmpeg
    del /F /Q "%INSTALL_DIR%\install_env.txt" >nul 2>&1
)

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

echo [1/4] Dung hoan toan phien cu va doi nha cong 18420...
schtasks /Change /TN "TRCC-Warframe-RS-Boot" /DISABLE >nul 2>&1
schtasks /End /TN "TRCC-Warframe-RS-Boot" >nul 2>&1
taskkill /F /T /IM trcc-warframe-rs.exe >nul 2>&1
powershell -NoProfile -Command "for($i=0;$i -lt 20;$i++){ if(!(Get-Process trcc-warframe-rs -EA 0)){ break }; Stop-Process -Name trcc-warframe-rs -Force -EA 0; Start-Sleep -Milliseconds 500 }"
timeout /t 1 /nobreak >nul

echo [2/4] Cai dat ban moi vao %INSTALL_DIR%...
if not exist "%INSTALL_DIR%" mkdir "%INSTALL_DIR%"
copy /Y "%SRC_EXE%" "%INSTALL_DIR%\trcc-warframe-rs.exe"
if %errorlevel% neq 0 (
    echo [ERROR] Khong the ghi de trcc-warframe-rs.exe! Hay thu dong moi phien dang chay roi chay lai.
    pause
    exit /b 1
)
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

echo [3/4] Dang ky Windows Boot Task (Priority 4, chay ngay truoc man hinh dang nhap)...
powershell -NoProfile -ExecutionPolicy Bypass -Command ^
  "$action = New-ScheduledTaskAction -Execute '%INSTALL_DIR%\trcc-warframe-rs.exe' -Argument '--watchdog --data-dir \"%USER_DATA_DIR%\"' -WorkingDirectory '%INSTALL_DIR%';" ^
  "$trigger = New-ScheduledTaskTrigger -AtStartup;" ^
  "$principal = New-ScheduledTaskPrincipal -UserId 'NT AUTHORITY\SYSTEM' -LogonType ServiceAccount -RunLevel Highest;" ^
  "$settings = New-ScheduledTaskSettingsSet -Priority 4 -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit (New-TimeSpan -Seconds 0) -RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1) -MultipleInstances IgnoreNew;" ^
  "Register-ScheduledTask -TaskName 'TRCC-Warframe-RS-Boot' -Action $action -Trigger $trigger -Principal $principal -Settings $settings -Force | Out-Null;" ^
  "Start-ScheduledTask -TaskName 'TRCC-Warframe-RS-Boot';" ^
  "Start-Sleep -Seconds 3;" ^
  "try { $st = Invoke-RestMethod 'http://127.0.0.1:18420/api/status' -TimeoutSec 3; Write-Host ('Da chay thanh cong: v' + $st.version + ' | ' + $st.device + ' | ' + $st.frame_ms + 'ms') -ForegroundColor Green } catch { Write-Host 'Boot Task da khoi dong (hay doi vai giay roi mo http://127.0.0.1:18420)' -ForegroundColor Yellow }"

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
echo  XONG! Giao dien dieu khien: http://127.0.0.1:18420
echo ========================================================================
pause
