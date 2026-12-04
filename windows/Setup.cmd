@echo off
setlocal
set "powershell=%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe"
if defined PROCESSOR_ARCHITEW6432 set "powershell=%SystemRoot%\Sysnative\WindowsPowerShell\v1.0\powershell.exe"
"%powershell%" -NoProfile -ExecutionPolicy Bypass -File "%~dp0Setup-SipTapi.ps1" -Autostart
set "setup_result=%ERRORLEVEL%"
if not "%setup_result%"=="0" (
    echo.
    echo Die Einrichtung wurde nicht abgeschlossen.
    pause
)
exit /b %setup_result%
