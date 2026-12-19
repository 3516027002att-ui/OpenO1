# 构建桌面端并把产物同步到仓库根目录的 OpenO1.exe。
#
#   .\build-desktop.ps1            # debug 构建 + 同步
#   .\build-desktop.ps1 -Release   # release 构建 + 同步
#   .\build-desktop.ps1 -NoSync    # 只构建不同步
#
# cargo 没有 post-build 钩子（build.rs 在链接之前运行，那时 exe 还没生成），
# 所以同步只能包在构建外面做。
#
# 注意：本文件必须带 UTF-8 BOM，否则 Windows PowerShell 5.1 会按 ANSI 解析中文。

#requires -Version 5.1
[CmdletBinding()]
param(
    [switch]$Release,
    [switch]$NoSync
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $MyInvocation.MyCommand.Path
Set-Location $repo

$manifest = Join-Path $repo 'apps/desktop/Cargo.toml'
$profile = if ($Release) { 'release' } else { 'debug' }
$cargoArgs = @('build', '--manifest-path', $manifest)
if ($Release) { $cargoArgs += '--release' }

Write-Output "[build] cargo $($cargoArgs -join ' ')"
& cargo @cargoArgs
if ($LASTEXITCODE -ne 0) {
    Write-Error "cargo build failed with exit code $LASTEXITCODE"
    exit $LASTEXITCODE
}

if ($NoSync) { exit 0 }

$src = Join-Path $repo "apps/desktop/target/$profile/OpenO1.exe"
$dst = Join-Path $repo 'OpenO1.exe'
if (-not (Test-Path $src)) {
    Write-Error "built binary not found: $src"
    exit 1
}

Copy-Item -Path $src -Destination $dst -Force
$sizeMb = [math]::Round((Get-Item $dst).Length / 1MB, 1)
Write-Output "[sync] $dst ($sizeMb MB)"
