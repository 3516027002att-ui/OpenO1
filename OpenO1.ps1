# OpenO1 一键启动器：先起守护进程，再起桌面端，并保证两边使用同一个 OPENO1_HOME。
#
#   .\OpenO1.ps1                       # 使用默认 %USERPROFILE%\.openo1
#   .\OpenO1.ps1 -DataDir D:\o1-home   # 指定数据目录（daemon 与桌面端共用）
#   .\OpenO1.ps1 -DryRun               # 只打印将要执行的命令，不启动任何进程
#
# 桌面端不会自己拉起守护进程（FRONTEND_SPEC §3），所以由这里负责。
# 守护进程未就绪时桌面端仍会启动，并显示离线状态后自动重连。
#
# 注意：本文件必须带 UTF-8 BOM，否则 Windows PowerShell 5.1 会按 ANSI 解析中文。
# 参数名不能用 -Home：它与只读自动变量 $HOME 冲突。

#requires -Version 5.1
[CmdletBinding()]
param(
    [string]$DataDir,
    [switch]$DryRun
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $MyInvocation.MyCommand.Path
Set-Location $repo

if ($DataDir) { $env:OPENO1_HOME = $DataDir }
if (-not $env:OPENO1_HOME) { $env:OPENO1_HOME = Join-Path $env:USERPROFILE '.openo1' }

$daemonJson = Join-Path $env:OPENO1_HOME 'daemon.json'
$daemonArgs = @('run', '-p', 'openo1-daemon', '--bin', 'openo1d')
$desktopArgs = @('run', '--manifest-path', 'apps/desktop/Cargo.toml')

if ($DryRun) {
    Write-Output "[dry-run] workdir      = $repo"
    Write-Output "[dry-run] OPENO1_HOME  = $env:OPENO1_HOME"
    Write-Output "[dry-run] daemon       = cargo $($daemonArgs -join ' ')"
    Write-Output "[dry-run] desktop      = cargo $($desktopArgs -join ' ')"
    Write-Output "[dry-run] daemon.json  = $daemonJson (exists: $(Test-Path $daemonJson))"
    exit 0
}

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    Write-Error 'cargo not found. Install the Rust toolchain and put it on PATH.'
    exit 1
}

if (-not (Test-Path $env:OPENO1_HOME)) {
    New-Item -ItemType Directory -Force -Path $env:OPENO1_HOME | Out-Null
}

if (Test-Path $daemonJson) {
    Write-Output "[OpenO1] daemon discovery file already present, connecting: $daemonJson"
    Write-Output '[OpenO1] If it is stale (daemon crashed), delete it and run this script again.'
} else {
    Write-Output "[OpenO1] starting daemon (OPENO1_HOME=$env:OPENO1_HOME) ..."
    Start-Process -FilePath 'cargo' -ArgumentList $daemonArgs -WorkingDirectory $repo
    for ($i = 0; $i -lt 20; $i++) {
        if (Test-Path $daemonJson) { break }
        Start-Sleep -Seconds 1
    }
    if (-not (Test-Path $daemonJson)) {
        Write-Output '[OpenO1] daemon not ready yet (first run compiles the backend); the desktop app starts offline and reconnects automatically.'
    }
}

Write-Output '[OpenO1] starting desktop ...'
Start-Process -FilePath 'cargo' -ArgumentList $desktopArgs -WorkingDirectory $repo
