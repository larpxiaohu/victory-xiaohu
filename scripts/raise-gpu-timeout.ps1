# Xiaohu: show Windows' GPU timeout (TdrDelay / TdrDdiDelay) and raise it on request.
# Runs `victory.exe tdr` to show the values (no rights needed). Changes nothing unless the user answers Y
# (or passes -Yes); then self-elevates via UAC and runs `victory.exe tdr --delay <Seconds>`, which only
# raises (a value already at or above it is kept) and never touches TdrLevel. -Reset deletes both values
# (Windows' defaults). A restart of Windows applies the change. Windows PowerShell 5.1 compatible. ASCII only.
param(
    [ValidateRange(5, 60)][int]$Seconds = 10,
    [switch]$Reset,
    [switch]$Yes,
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
if (-not $victory -or -not (Test-Path -LiteralPath $victory -PathType Leaf)) {
    Write-Host 'ERROR: victory.exe was not found.' -ForegroundColor Red
    Write-Host "Looked in: $(Join-Path $repo 'target\release\victory.exe') and $(Join-Path $repo 'bin\victory.exe')."
    Wait-ExitPause
    exit 1
}

$cmdArgs = if ($Reset) { @('tdr', '--reset') } else { @('tdr', '--delay', "$Seconds") }

Write-Host '============================================================'
Write-Host '  Windows GPU timeout (TdrDelay)'
Write-Host '============================================================'
& $victory tdr
Write-Host ''
if (-not $Yes) {
    if ($Reset) {
        $question = 'Remove TdrDelay and TdrDdiDelay (back to Windows defaults: 2 s and 5 s)? [Y/N]'
    } else {
        $question = "Raise TdrDelay to $Seconds s (only raises; TdrLevel is not touched)? [Y/N]"
    }
    $answer = try { Read-Host $question } catch { 'N' }
    if ("$answer".Trim() -notmatch '^(y|yes)$') {
        Write-Host 'Nothing changed.'
        Wait-ExitPause
        exit 0
    }
}

if (-not (Test-IsAdministrator)) {
    Write-Host 'Requesting Administrator permission (UAC)...'
    $elevArgs = @(
        '-NoProfile',
        '-ExecutionPolicy', 'Bypass',
        '-File', "`"$PSCommandPath`"",
        '-Seconds', "$Seconds",
        '-Yes'
    )
    if ($Reset) { $elevArgs += '-Reset' }
    if ($NoPause) { $elevArgs += '-NoPause' }
    try {
        $proc = Start-Process -FilePath 'powershell.exe' -Verb RunAs -Wait -PassThru -ArgumentList $elevArgs
        $rc = if ($null -ne $proc) { [int]$proc.ExitCode } else { 1 }
        if ($rc -eq 0) {
            Write-Host 'Done. Restart Windows for it to take effect.' -ForegroundColor Green
        } else {
            Write-Host "The change exited with code $rc." -ForegroundColor Yellow
        }
        Wait-ExitPause
        exit $rc
    } catch {
        Write-Host "ERROR: Administrator elevation was canceled or failed: $($_.Exception.Message)" -ForegroundColor Red
        Write-Host 'To apply manually, open an Administrator PowerShell and run:'
        Write-Host "  & `"$victory`" $($cmdArgs -join ' ')"
        Wait-ExitPause
        exit 1
    }
}

& $victory @cmdArgs
$rc = $LASTEXITCODE
Wait-ExitPause
exit $rc
