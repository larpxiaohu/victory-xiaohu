# Xiaohu: 1-click NVIDIA 2 GB Shader Heap fix (driver setting 0x001ABC0F).
# Prevents 0x887A0005 (-2005270523) Device Lost crashes caused by NVIDIA's default 512 MiB shader heap.
# Self-elevates via UAC when not running as Administrator, applies `victory.exe nv-profile --mb <MB>`,
# and confirms the updated profile with `victory.exe nv-profile`. Windows PowerShell 5.1 compatible. ASCII only.
param(
    [int]$MB = 2048,
    [switch]$NoPause
)

$ErrorActionPreference = 'Continue'
$scripts = $PSScriptRoot
$repo = Split-Path $scripts -Parent

function Wait-ExitPause {
    if (-not $NoPause) {
        Write-Host ''
        try { Read-Host 'Press Enter to close' | Out-Null } catch { }
    }
}

function Test-IsAdministrator {
    try {
        $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
        $principal = New-Object Security.Principal.WindowsPrincipal($identity)
        return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
    } catch {
        return $false
    }
}

if ($MB -ne 1024 -and $MB -ne 2048) {
    Write-Host "ERROR: -MB $MB is not supported. Use 1024 or 2048 (recommended)." -ForegroundColor Red
    Wait-ExitPause
    exit 1
}

$launchChecks = Join-Path $scripts 'launch-checks.ps1'
if (Test-Path -LiteralPath $launchChecks -PathType Leaf) {
    try { . $launchChecks } catch { }
}

$victory = ''
if (Get-Command Resolve-XiaohuExe -ErrorAction SilentlyContinue) {
    $victory = Resolve-XiaohuExe $repo 'release'
}
if (-not $victory) {
    foreach ($cand in @(
        (Join-Path $repo 'target\release\victory.exe'),
        (Join-Path $repo 'bin\victory.exe')
    )) {
        if (Test-Path -LiteralPath $cand -PathType Leaf) {
            $victory = $cand
            break
        }
    }
}

# NVIDIA's own shader cache (DXCache) folder and size cap from victory-settings.txt
# (XIAOHU_NV_DXCACHE_DIR / XIAOHU_NV_DXCACHE_MB), applied in the same Administrator step.
$dxArgs = @()
if ((Get-Command Read-VictorySettingsMap -ErrorAction SilentlyContinue) -and (Get-Command Get-NvDxcacheProfileArgs -ErrorAction SilentlyContinue)) {
    try { $dxArgs = @(Get-NvDxcacheProfileArgs (Read-VictorySettingsMap (Join-Path $repo 'victory-settings.txt'))) } catch { $dxArgs = @() }
}

$xiaohuBrand = if (Get-Command Get-XiaohuBrand -ErrorAction SilentlyContinue) { Get-XiaohuBrand $repo } else { 'Xiaohu' }

if (-not $victory -or -not (Test-Path -LiteralPath $victory -PathType Leaf)) {
    Write-Host 'ERROR: victory.exe was not found.' -ForegroundColor Red
    Write-Host "Looked in: $(Join-Path $repo 'target\release\victory.exe') and $(Join-Path $repo 'bin\victory.exe')."
    Write-Host "Build $xiaohuBrand first (run PLAY_FRAMEGEN.cmd once), or extract the full release zip before running this fix."
    Wait-ExitPause
    exit 1
}

if (-not (Test-IsAdministrator)) {
    Write-Host "Requesting Administrator permission (UAC) to set NVIDIA shader heap to $MB MiB..."
    $elevArgs = @(
        '-NoProfile',
        '-ExecutionPolicy', 'Bypass',
        '-File', "`"$PSCommandPath`"",
        '-MB', "$MB"
    )
    if ($NoPause) { $elevArgs += '-NoPause' }
    try {
        $proc = Start-Process -FilePath 'powershell.exe' -Verb RunAs -Wait -PassThru -ArgumentList $elevArgs
        $rc = if ($null -ne $proc) { [int]$proc.ExitCode } else { 1 }
        if ($rc -eq 0) {
            Write-Host "NVIDIA shader heap fix finished (target: $MB MiB)." -ForegroundColor Green
        } else {
            Write-Host "NVIDIA shader heap fix exited with code $rc." -ForegroundColor Yellow
        }
        exit $rc
    } catch {
        Write-Host "ERROR: Administrator elevation was canceled or failed: $($_.Exception.Message)" -ForegroundColor Red
        Write-Host 'To apply manually, open an Administrator PowerShell and run:'
        Write-Host "  & `"$victory`" nv-profile --mb $MB $($dxArgs -join ' ')"
        Wait-ExitPause
        exit 1
    }
}

Write-Host '============================================================'
Write-Host "  $xiaohuBrand - NVIDIA Shader Heap Fix ($MB MiB)"
Write-Host '============================================================'
Write-Host "Engine: $victory"
Write-Host ''
Write-Host "Applying NVIDIA driver profile (0x001ABC0F = $MB MiB)..."
if ($dxArgs.Count) { Write-Host "NVIDIA shader cache (DXCache) from victory-settings.txt: $($dxArgs -join ' ')" }
& $victory nv-profile --mb $MB @dxArgs
$applyRc = $LASTEXITCODE
Write-Host ''

if ($applyRc -ne 0) {
    Write-Host "FAILED: victory.exe nv-profile --mb $MB exited with code $applyRc." -ForegroundColor Red
    Write-Host 'Make sure an NVIDIA GPU and up-to-date NVIDIA driver (nvapi64.dll) are installed.'
    Wait-ExitPause
    exit $applyRc
}

Write-Host 'Verifying NVIDIA driver profile...'
$verifyOut = @(& $victory nv-profile 2>&1)
$verifyRc = $LASTEXITCODE
foreach ($line in $verifyOut) {
    Write-Host "$line"
}
Write-Host ''

$victoryMb = $null
$xiaohuMb = $null
foreach ($line in $verifyOut) {
    $s = "$line".Trim()
    # Only the shader-heap part: the line may go on with ", dxcache dir not set (driver default)".
    $h = if ($s -match '(?i)shader heap\s+([^,]*)') { $Matches[1] } else { $s }
    if ($s -match '(?i)^victory\.exe:' -and $h -notmatch '(?i)not\s+set' -and $h -match '(?i)(\d+)\s*MiB') {
        $v = [int]$Matches[1]
        if ($null -eq $victoryMb -or $v -lt $victoryMb) { $victoryMb = $v }
    } elseif ($s -match '(?i)^xiaohu\.exe:' -and $h -notmatch '(?i)not\s+set' -and $h -match '(?i)(\d+)\s*MiB') {
        $v = [int]$Matches[1]
        if ($null -eq $xiaohuMb -or $v -lt $xiaohuMb) { $xiaohuMb = $v }
    }
}
$gotMb = if ($null -ne $victoryMb) { $victoryMb } else { $xiaohuMb }

if ($verifyRc -eq 0 -and $null -ne $gotMb -and $gotMb -ge $MB) {
    Write-Host "SUCCESS: NVIDIA shader heap is confirmed at $gotMb MiB." -ForegroundColor Green
    Write-Host 'Restart the game if it is running so the new shader heap limit takes effect.'
    $exitCode = 0
} elseif ($verifyRc -eq 0) {
    Write-Host "WARNING: Profile update succeeded, but verification did not confirm $MB MiB. Review the output above." -ForegroundColor Yellow
    $exitCode = 1
} else {
    Write-Host "FAILED: Verification (victory.exe nv-profile) exited with code $verifyRc." -ForegroundColor Red
    $exitCode = $verifyRc
}

Wait-ExitPause
exit $exitCode
