#requires -Version 5.1
# .\dev-desktop.ps1
# .\dev-desktop.ps1 -Mode restart -DataDir D:\OpenO1-dev -Jobs 4
# 详见 docs/DESKTOP_HOT_RELOAD.md。此脚本需保留 UTF-8 BOM。
[CmdletBinding()]
param(
    [ValidateSet('hot', 'restart')][string]$Mode = 'hot',
    [string]$DataDir,
    [ValidateRange(1, 256)][int]$Jobs = [Math]::Min([Environment]::ProcessorCount, 5),
    [ValidateRange(1, 65535)][int]$Port = 18745
)

$ErrorActionPreference = 'Stop'
$Mode = $Mode.ToLowerInvariant()
$desktop = Join-Path $PSScriptRoot 'apps\desktop'
$scripts = Join-Path $PSScriptRoot 'tools\desktop'
$target = Join-Path $desktop 'target\dev'
$previous = @{}
foreach ($name in 'OPENO1_HOME', 'RUSTUP_AUTO_INSTALL', 'CARGO_TARGET_DIR', 'CARGO_BUILD_JOBS', 'RUNE_DX') {
    $previous[$name] = [Environment]::GetEnvironmentVariable($name)
}
$lock = $null
$session = $null
Push-Location -LiteralPath $PSScriptRoot
try {
    if ($env:OS -ne 'Windows_NT') { throw '这个开发入口仅支持 Windows。' }
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) { throw '请先安装 Rust MSVC 工具链。' }
    # Rune uses a single development window and a shared mirror per workspace.
    [IO.Directory]::CreateDirectory($target) | Out-Null
    try {
        $lock = [IO.File]::Open((Join-Path $target 'session.lock'), 'OpenOrCreate', 'ReadWrite', 'None')
    } catch [IO.IOException] {
        throw '无法取得开发锁。若已启动 OpenO1 开发窗口，请先关闭它或在原终端按 Ctrl+C。'
    }
    if ($Mode -eq 'hot') {
        $listener = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, $Port)
        try {
            $listener.ExclusiveAddressUse = $true
            $listener.Start()
        } catch [Net.Sockets.SocketException] {
            throw "本机热更新端口 $Port 不可用。请用 -Port 指定其他端口。"
        } finally {
            $listener.Stop()
        }
    }

    # dx probes nightly for progress reporting. Never let the probe install a toolchain.
    $env:RUSTUP_AUTO_INSTALL = '0'
    $env:CARGO_BUILD_JOBS = "$Jobs"
    $env:CARGO_TARGET_DIR = $null
    $tools = & (Join-Path $scripts 'Install-DevTools.ps1') -Desktop $desktop -Mode $Mode -Jobs $Jobs
    if (-not ('OpenO1.DesktopDevSession' -as [type])) {
        Add-Type -Path (Join-Path $scripts 'DesktopDevSession.cs')
    }

    if (-not $DataDir) { $DataDir = $env:OPENO1_HOME }
    if (-not $DataDir) { $DataDir = Join-Path $env:USERPROFILE '.openo1' }
    $env:OPENO1_HOME = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($DataDir)
    & (Join-Path $PSScriptRoot 'OpenO1.ps1') -DaemonOnly -DataDir $env:OPENO1_HOME

    $env:RUNE_DX = $tools.Dx
    # Rune runs dx from a mirror, so its target directory must be absolute.
    $arguments = "dev --manifest-path apps/desktop/Cargo.toml --mode $Mode --no-interactive --jobs $Jobs --port $Port --target-dir `"$target`""
    Write-Host "[OpenO1] $Mode | 保存后自动更新。关闭开发窗口或按 Ctrl+C 退出，守护进程会继续运行。"
    $session = [OpenO1.DesktopDevSession]::new($tools.Rune, $arguments, $PSScriptRoot)
    # Stay interruptible in Windows PowerShell as well as pwsh.
    while (-not $session.Process.WaitForExit(250)) {}
    if ($session.Process.ExitCode -ne 0) {
        throw "Rune 开发进程已退出 ($($session.Process.ExitCode))。详见 docs/DESKTOP_HOT_RELOAD.md。"
    }
} finally {
    if ($session) { $session.Dispose() }
    if ($lock) { $lock.Dispose() }
    foreach ($name in $previous.Keys) {
        Set-Item -LiteralPath "Env:$name" -Value $previous[$name]
    }
    Pop-Location
}
