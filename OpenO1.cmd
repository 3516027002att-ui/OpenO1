@echo off
REM Double-click launcher: starts openo1d and OpenO1 desktop hidden (no lingering consoles).
REM For CLI diagnostics or -DryRun, invoke OpenO1.ps1 directly from PowerShell.
start "" powershell.exe -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File "%~dp0OpenO1.ps1" %*
exit /b 0
