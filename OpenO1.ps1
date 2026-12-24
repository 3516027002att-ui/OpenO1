# OpenO1 一键启动器：无多余命令行窗口，直接启动已构建的 openo1d 与桌面端，并保证共用同一个 OPENO1_HOME。
#
#   .\OpenO1.ps1                       # 使用默认 %USERPROFILE%\.openo1，无控制台窗口启动
#   .\OpenO1.ps1 -DataDir D:\o1-home   # 指定数据目录（daemon 与桌面端共用）
#   .\OpenO1.ps1 -Build                # 启动前先在当前窗口完成增量构建
#   .\OpenO1.ps1 -Release              # 使用 release 产物（缺失时自动构建 release）
#   .\OpenO1.ps1 -ShowLogs             # 调试用：显示 openo1d 与桌面端控制台窗口
#   .\OpenO1.ps1 -DryRun               # 只打印将要执行的动作，不启动任何进程
#
# 桌面端不会自己拉起守护进程（FRONTEND_SPEC §3），所以由这里负责。
# openo1d 标准输出/错误会重定向到 <OPENO1_HOME>\logs\openo1d(.err).log。
#
# 注意：本文件必须带 UTF-8 BOM，否则 Windows PowerShell 5.1 会按 ANSI 解析中文。
# 参数名不能用 -Home：它与只读自动变量 $HOME 冲突。

#requires -Version 5.1
[CmdletBinding()]
param(
    [string]$DataDir,
    [switch]$Release,
    [switch]$Build,
    [switch]$ShowLogs,
    [switch]$DryRun
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $MyInvocation.MyCommand.Path
Set-Location $repo

if ($DataDir) { $env:OPENO1_HOME = $DataDir }
if (-not $env:OPENO1_HOME) { $env:OPENO1_HOME = Join-Path $env:USERPROFILE '.openo1' }

$daemonJson = Join-Path $env:OPENO1_HOME 'daemon.json'
$logDir = Join-Path $env:OPENO1_HOME 'logs'
$daemonOutLog = Join-Path $logDir 'openo1d.log'
$daemonErrLog = Join-Path $logDir 'openo1d.err.log'

function Select-NewestExisting {
    param([string[]]$Candidates)
    $existing = @()
    foreach ($p in $Candidates) {
        if (Test-Path -LiteralPath $p) {
            $existing += (Get-Item -LiteralPath $p)
        }
    }
    if ($existing.Count -eq 0) { return $null }
    return ($existing | Sort-Object LastWriteTimeUtc -Descending | Select-Object -First 1).FullName
}

function Find-DaemonExe {
    if ($Release) {
        return Select-NewestExisting @((Join-Path $repo 'target\release\openo1d.exe'))
    }
    return Select-NewestExisting @(
        (Join-Path $repo 'target\release\openo1d.exe'),
        (Join-Path $repo 'target\debug\openo1d.exe')
    )
}

function Find-DesktopExe {
    if ($Release) {
        return Select-NewestExisting @((Join-Path $repo 'apps\desktop\target\release\OpenO1.exe'))
    }
    return Select-NewestExisting @(
        (Join-Path $repo 'apps\desktop\target\release\OpenO1.exe'),
        (Join-Path $repo 'apps\desktop\target\debug\OpenO1.exe'),
        (Join-Path $repo 'OpenO1.exe')
    )
}

function Test-LiveDaemon {
    param([string]$DiscoveryPath)
    if (-not (Test-Path -LiteralPath $DiscoveryPath)) { return $false }
    try {
        $info = Get-Content -Raw -LiteralPath $DiscoveryPath | ConvertFrom-Json
        if (-not $info.pid) { return $false }
        $proc = Get-Process -Id ([int]$info.pid) -ErrorAction SilentlyContinue
        if (-not $proc) { return $false }
        return ($proc.ProcessName -match '^openo1d?$')
    } catch {
        return $false
    }
}

$daemonExe = Find-DaemonExe
$desktopExe = Find-DesktopExe
$daemonAlive = Test-LiveDaemon -DiscoveryPath $daemonJson

if ($DryRun) {
    Write-Output "[dry-run] workdir      = $repo"
    Write-Output "[dry-run] OPENO1_HOME  = $env:OPENO1_HOME"
    Write-Output "[dry-run] daemon.json  = $daemonJson (exists: $(Test-Path -LiteralPath $daemonJson), live: $daemonAlive)"
    Write-Output "[dry-run] daemonExe    = $(if ($daemonExe) { $daemonExe } else { '<needs build>' })"
    Write-Output "[dry-run] desktopExe   = $(if ($desktopExe) { $desktopExe } else { '<needs build>' })"
    Write-Output "[dry-run] logs         = $daemonOutLog / $daemonErrLog"
    Write-Output "[dry-run] noConsole    = $(-not $ShowLogs)"
    Write-Output "[dry-run] build        = $Build"
    Write-Output "[dry-run] release      = $Release"
    exit 0
}

if (-not (Test-Path -LiteralPath $env:OPENO1_HOME)) {
    New-Item -ItemType Directory -Force -Path $env:OPENO1_HOME | Out-Null
}
if (-not (Test-Path -LiteralPath $logDir)) {
    New-Item -ItemType Directory -Force -Path $logDir | Out-Null
}

$needDaemonBuild = ($Build -or (-not $daemonExe))
$needDesktopBuild = ($Build -or (-not $desktopExe))
if (($needDaemonBuild -or $needDesktopBuild) -and -not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    Write-Error 'cargo not found. Install the Rust toolchain and put it on PATH.'
    exit 1
}

if ($needDaemonBuild) {
    $dArgs = @('build', '-p', 'openo1-daemon', '--bin', 'openo1d')
    if ($Release) { $dArgs += '--release' }
    Write-Output "[OpenO1] building daemon: cargo $($dArgs -join ' ')"
    & cargo @dArgs
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    $daemonExe = Find-DaemonExe
}

if ($needDesktopBuild) {
    $uArgs = @('build', '--manifest-path', 'apps/desktop/Cargo.toml')
    if ($Release) { $uArgs += '--release' }
    Write-Output "[OpenO1] building desktop: cargo $($uArgs -join ' ')"
    & cargo @uArgs
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    $desktopExe = Find-DesktopExe
}

if ($daemonAlive) {
    Write-Output "[OpenO1] reusing running daemon: $daemonJson"
} else {
    if (Test-Path -LiteralPath $daemonJson) {
        Write-Output "[OpenO1] removing stale daemon.json: $daemonJson"
        Remove-Item -LiteralPath $daemonJson -Force -ErrorAction SilentlyContinue
    }
    Write-Output "[OpenO1] starting daemon: $daemonExe"
    $daemonStart = @{
        FilePath = $daemonExe
        WorkingDirectory = $repo
    }
    if (-not $ShowLogs) {
        $daemonStart['WindowStyle'] = 'Hidden'
        $daemonStart['RedirectStandardOutput'] = $daemonOutLog
        $daemonStart['RedirectStandardError'] = $daemonErrLog
    }
    Start-Process @daemonStart | Out-Null
    for ($i = 0; $i -lt 80; $i++) {
        if (Test-LiveDaemon -DiscoveryPath $daemonJson) { break }
        Start-Sleep -Milliseconds 250
    }
}

Write-Output "[OpenO1] starting desktop: $desktopExe"
if ($ShowLogs) {
    Start-Process -FilePath $desktopExe -WorkingDirectory $repo | Out-Null
} else {
    # Use CREATE_NO_WINDOW instead of SW_HIDE so a console-subsystem debug
    # binary drops its black console window without hiding its real GUI window.
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $desktopExe
    $psi.WorkingDirectory = $repo
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    [System.Diagnostics.Process]::Start($psi) | Out-Null
}