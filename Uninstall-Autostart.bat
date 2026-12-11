@echo off
powershell -NoProfile -ExecutionPolicy Bypass -Command ^
  "$s = Join-Path ([Environment]::GetFolderPath('Startup')) 'TRCC-Warframe-RS.lnk';" ^
  "if (Test-Path $s) { Remove-Item $s -Force; Write-Host 'Da go bo tu dong khoi dong!' } else { Write-Host 'Chua cai dat tu dong khoi dong.' }"
pause
