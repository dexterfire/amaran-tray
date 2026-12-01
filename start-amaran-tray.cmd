@echo off
rem ---------------------------------------------------------------------------
rem  Amaran Tray - one-click start for an already provisioned lamp.
rem
rem  Starts amaran-bridge.exe hidden (Telink brightness only, source 0x0001,
rem  ws://127.0.0.1:12345), waits for that port, then starts amaran-tray.exe.
rem  Amaran Desktop must be closed. See docs/adr/0006-autonomous-backend.md.
rem
rem  All checks and messages live in start-amaran-tray.ps1 next to this file.
rem  Switches (passed straight through):
rem    -DryRun   run every check, start nothing
rem    -Stop     stop the tray+bridge started from this folder, free the port
rem ---------------------------------------------------------------------------
setlocal
title Amaran Tray launcher
set "SCRIPT=%~dp0start-amaran-tray.ps1"
if not exist "%SCRIPT%" (
    echo [ERROR] start-amaran-tray.ps1 not found next to this launcher:
    echo         %SCRIPT%
    echo Keep both files in the same folder and run this again.
    echo.
    pause
    exit /b 1
)
powershell -NoProfile -ExecutionPolicy Bypass -File "%SCRIPT%" %*
set "RC=%ERRORLEVEL%"
if "%RC%"=="0" (
    echo.
    echo This window closes in 5 seconds.
    timeout /t 5 /nobreak >nul 2>nul
) else if "%RC%"=="2" (
    rem Dry run: checks only, nothing was started.
) else (
    echo.
    pause
)
exit /b %RC%
