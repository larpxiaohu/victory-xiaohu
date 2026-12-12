# Run each phase in a fresh pwsh -NoProfile -File process. Build phases are
# for the build-lane owner. Use a fresh Id per experiment, from a clean tree.
param(
    [ValidateSet('Plan','Instrument','Train','Optimize')]
    [string]$Phase = 'Plan',
    [ValidatePattern('^[a-zA-Z0-9][a-zA-Z0-9_-]{0,39}$')]
    [string]$Id = 'candidate'
)
$ErrorActionPreference = 'Stop'
$target = 'x86_64-pc-windows-msvc'
$repo = Split-Path $PSScriptRoot
$root = "E:\vt\tmp\victory-pgo\$Id"
$gen = "$root\instrument\$target\release\victory.exe"
$merged = "$root\training.profdata"
$scenes = 'parking','boat','prison'
if ($Phase -eq 'Plan') {
    "Instrument -> Train ($($scenes -join ', '), 90 seconds each) -> Optimize"
    "Training executable: $gen"
    "Candidate: $root\optimized\$target\release\victory.exe"
    return
}
function Check([string]$operation) {
    if ($LASTEXITCODE -ne 0) { throw "$operation failed ($LASTEXITCODE)" }
}
Set-Location $repo
$sha = git rev-parse HEAD
Check 'git rev-parse'
$dirty = git status --porcelain --untracked-files=normal
Check 'git status'
if ($dirty) { throw 'Use a clean checkout for all phases.' }
$compiler = (rustc -vV) -join "`n"
Check 'rustc version'
$sysroot = rustc --print sysroot
Check 'rustc sysroot'
$prof = Join-Path $sysroot "lib\rustlib\$target\bin\llvm-profdata.exe"
if (!(Test-Path -LiteralPath $prof)) { throw 'Install llvm-tools-preview for the pinned rustup toolchain.' }
if ($Phase -eq 'Instrument') {
    New-Item -ItemType Directory -Force (Split-Path $root) | Out-Null
    New-Item -ItemType Directory $root | Out-Null
} else {
    $manifest = Get-Content -Raw "$root\instrument.json" | ConvertFrom-Json
    if ($manifest.sha -ne $sha -or $manifest.compiler -ne $compiler -or
        $manifest.binary -ne (Get-FileHash $gen).Hash) { throw 'Training build provenance mismatch.' }
}
if ($Phase -eq 'Train') {
    foreach ($scene in $scenes) {
        $sceneProfile = "$root\$scene.profdata"
        if (Test-Path $sceneProfile) { continue }
        if ((Test-Path 'E:\vt\post\bench-hold.flag') -or (Test-Path 'E:\vt\post\bench-closed.flag')) {
            throw 'Training requires an open bench.'
        }
        $attempt = [guid]::NewGuid().ToString('N')
        $raw = "$root\$scene-$attempt"
        New-Item -ItemType Directory $raw | Out-Null
        $env:LLVM_PROFILE_FILE = "$raw\victory-%p.profraw"
        & pwsh -NoProfile -File E:\vt\post\run-post.ps1 -Tag "pgo-$Id-$scene-$attempt" -Scene $scene -Exe $gen -Turn -PlaySec 90 -Shots 1 -FrameGen off -Set 'XIAOHU_FRAME_RATE=uncapped' -ShaderReplace 'E:\vt\share\Xiaohu-Victory-Nvidia-v3.2.0-test1\target\shader-replace'
        Check "scene $scene"
        $files = @(Get-ChildItem -LiteralPath $raw -File -Filter '*.profraw')
        if (!$files.Count) { throw "No flushed profile from $scene. Check whether victory was force-closed." }
        & $prof merge -failure-mode=any -o "$raw\scene.profdata" @($files.FullName)
        Check "validate $scene profile"
        $counts = & $prof show "$raw\scene.profdata"
        Check 'read counters'
        if (!($counts -match 'Maximum function count:\s*[1-9]')) { throw "No executed functions in $scene profile" }
        Move-Item -LiteralPath "$raw\scene.profdata" -Destination $sceneProfile
    }
    & $prof merge -failure-mode=any -o "$root\merged.tmp" @($scenes | ForEach-Object { "$root\$_.profdata" })
    Check 'merge scenes'
    Move-Item -Force -LiteralPath "$root\merged.tmp" -Destination $merged
    return
}
# Take the same exclusive files as build.ps1, fail fast on contention.
$buildLock = [IO.File]::Open('E:\vt\post\build.lockfile','OpenOrCreate','ReadWrite','None')
try {
    $benchLock = [IO.File]::Open('E:\vt\tools\bench.lockfile','OpenOrCreate','ReadWrite','None')
    try {
        if ($env:CARGO_ENCODED_RUSTFLAGS -or $env:RUSTFLAGS) { throw 'Start with clean compiler flags.' }
        $env:TEMP = $env:TMP = 'E:\vt\tmp'
        $env:CARGO_BUILD_JOBS = '8'
        (Get-Process -Id $PID).PriorityClass = 'BelowNormal'
        # RUSTFLAGS overrides .cargo/config.toml; retain its release CPU target.
        $flags = '-Ctarget-cpu=x86-64-v3'
        if ($Phase -eq 'Instrument') {
            $env:CARGO_TARGET_DIR = "$root\instrument"
            $env:RUSTFLAGS = "$flags -Cprofile-generate=$root"
        } else {
            if (!(Test-Path $merged)) { throw 'Finish Train before Optimize.' }
            $env:CARGO_TARGET_DIR = "$root\optimized"
            $env:RUSTFLAGS = "$flags -Cprofile-use=$merged -Cllvm-args=-pgo-warn-missing-function"
        }
        & cargo build --locked --release --target $target -p victory --bin victory
        Check 'cargo build'
        if ($Phase -eq 'Instrument') {
            @{sha=$sha; compiler=$compiler; binary=(Get-FileHash $gen).Hash} |
                ConvertTo-Json | Set-Content "$root\instrument.json"
        }
    } finally { $benchLock.Dispose() }
} finally { $buildLock.Dispose() }
