#requires -Version 5.1
# The caller provides absolute paths. Install only into the desktop target cache.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Desktop,
    [Parameter(Mandatory)][ValidateSet('hot', 'restart')][string]$Mode,
    [Parameter(Mandatory)][int]$Jobs
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
$tools = Join-Path $Desktop 'target\dev-tools'
$manifest = [IO.File]::ReadAllText((Join-Path $Desktop 'Cargo.toml'))
$runeUrl = 'https://github.com/anomalyco/rune'
if ($manifest -notmatch '(?m)^rune\s*=\s*\{[^\r\n]*\bgit\s*=\s*"https://github\.com/anomalyco/rune"[^\r\n]*\brev\s*=\s*"([a-f0-9]{40})"') {
    throw '无法从桌面 Cargo.toml 读取 Rune 的固定提交。'
}
$runeRev = $Matches[1]
$runeRoot = Join-Path $tools ('rune-' + $runeRev.Substring(0, 8))
$rune = Join-Path $runeRoot 'bin\rune.exe'
$dx = $null
if ($Mode -eq 'hot') {
    $dxRev = '45e943a5b93e8e9b900c46b7be848b2b5af607d8'
    $patch = Join-Path $PSScriptRoot 'dx-windows.patch'
    $sha = [Security.Cryptography.SHA256]::Create()
    try {
        $digest = $sha.ComputeHash([IO.File]::ReadAllBytes($patch))
        $patchId = [BitConverter]::ToString($digest, 0, 6).Replace('-', '').ToLowerInvariant()
    } finally {
        $sha.Dispose()
    }
    $dxRoot = Join-Path $tools ('dx-' + $dxRev.Substring(0, 8) + '-' + $patchId)
    $dx = Join-Path $dxRoot 'bin\dx.exe'
}

function Invoke-ToolBuild {
    param([string]$Program, [string[]]$Arguments)
    & $Program @Arguments | Out-Host
    if ($LASTEXITCODE -ne 0) {
        throw "$Program $($Arguments[0]) 失败，退出码 $LASTEXITCODE。"
    }
}

function Install-PatchedDx {
    # Each revision + patch has its own checkout. Never reset a user's working tree.
    $source = Join-Path $dxRoot 'src'
    if (-not (Test-Path -LiteralPath (Join-Path $source '.git'))) {
        Invoke-ToolBuild git @('init', '--quiet', $source)
    }
    $gitArgs = @('-C', $source, '-c', 'core.longpaths=true')
    & git @gitArgs rev-parse --quiet --verify "$dxRev^{commit}" | Out-Null
    if ($LASTEXITCODE -ne 0) {
        Invoke-ToolBuild git ($gitArgs + @('fetch', '--depth=1', '--no-tags', 'https://github.com/zcg/dioxus.git', $dxRev))
    }
    Invoke-ToolBuild git ($gitArgs + @('checkout', '--quiet', '--detach', $dxRev))
    # A previous installation may have applied the patch before Cargo was interrupted.
    & git @gitArgs diff --quiet HEAD
    if ($LASTEXITCODE -eq 0) {
        Invoke-ToolBuild git ($gitArgs + @('apply', '--check', $patch))
        Invoke-ToolBuild git ($gitArgs + @('apply', $patch))
    } else {
        Invoke-ToolBuild git ($gitArgs + @('apply', '--reverse', '--check', $patch))
    }
    $env:CARGO_TARGET_DIR = Join-Path $tools 'build-dx'
    Invoke-ToolBuild cargo @('install', '--locked', '--path', (Join-Path $source 'packages\cli'),
        '--features', 'disable-telemetry', '--bin', 'dx', '--root', $dxRoot, '--jobs', $Jobs, '--force')
}

$needRune = -not (Test-Path -LiteralPath $rune -PathType Leaf)
$needDx = $dx -and -not (Test-Path -LiteralPath $dx -PathType Leaf)
if ($needRune -or $needDx) {
    $overrides = @{
        CARGO_TARGET_DIR = (Join-Path $tools 'build')
        CARGO_PROFILE_RELEASE_LTO = 'false'
        CARGO_PROFILE_RELEASE_OPT_LEVEL = '1'
        CARGO_PROFILE_RELEASE_CODEGEN_UNITS = '64'
        CARGO_PROFILE_RELEASE_DEBUG = '0'
    }
    $previous = @{}
    try {
        foreach ($name in $overrides.Keys) {
            $previous[$name] = [Environment]::GetEnvironmentVariable($name)
            [Environment]::SetEnvironmentVariable($name, $overrides[$name])
        }
        if ($needRune) {
            Write-Host "[OpenO1] 正在安装 Rune CLI ($($runeRev.Substring(0, 8))) …"
            Invoke-ToolBuild cargo @('install', '--locked', '--git', $runeUrl, '--rev', $runeRev,
                'rune-cli', '--bin', 'rune', '--root', $runeRoot, '--jobs', $Jobs, '--force')
        }
        if ($needDx) {
            Write-Host '[OpenO1] 正在安装 Windows 热补丁工具，首次编译需要几分钟 …'
            Install-PatchedDx
        }
    } finally {
        foreach ($name in $previous.Keys) {
            Set-Item -LiteralPath "Env:$name" -Value $previous[$name]
        }
    }
}

[pscustomobject]@{ Rune = $rune; Dx = $dx }
