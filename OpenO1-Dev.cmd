@echo off
setlocal
title OpenO1 - Desktop Dev
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0dev-desktop.ps1" %*
set "result=%errorlevel%"
if not "%result%"=="0" (
    echo.
    echo See docs\DESKTOP_HOT_RELOAD.md or try OpenO1-Dev.cmd -Mode restart
    pause
)
exit /b %result%
