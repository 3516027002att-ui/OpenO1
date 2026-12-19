@echo off
REM Double-click launcher: starts the openo1d daemon and the OpenO1 desktop app.
REM Arguments are forwarded to OpenO1.ps1, e.g. OpenO1.cmd -DataDir D:\o1-home
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0OpenO1.ps1" %*
