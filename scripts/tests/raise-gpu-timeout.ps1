# Run in PowerShell. Exercise the real control flow with a harmless tdr stand-in.
$ErrorActionPreference = 'Stop'
$source = Join-Path (Split-Path $PSScriptRoot) 'raise-gpu-timeout.ps1'
$fixture = Join-Path $PSScriptRoot ([guid]::NewGuid().ToString())
try {
    $null = New-Item -ItemType Directory $fixture
    Set-Content (Join-Path $fixture 'fake.ps1') 'Add-Content (Join-Path $PSScriptRoot "calls") ($args -join " "); $global:LASTEXITCODE = 0'
    Set-Content (Join-Path $fixture 'launch-checks.ps1') @"
function Resolve-XiaohuExe { Join-Path `$scripts 'fake.ps1' }
function Test-IsAdministrator { `$admin }
function Read-Host { Add-Content (Join-Path `$scripts 'calls') 'prompt'; `$reply }
function Start-Process { throw 'Unexpected elevation request' }
"@
    $script = Join-Path $fixture 'raise-gpu-timeout.ps1'
    Copy-Item $source $script
    $calls = Join-Path $fixture 'calls'
    foreach ($admin in $false, $true) {
        foreach ($reset in $false, $true) {
            foreach ($reply in 'N', 'Yesterday') {
                & $script -Reset:$reset -NoPause
                if ($LASTEXITCODE -ne 0 -or (Get-Content $calls) -join ',' -ne 'tdr,prompt') { throw 'Refusal path changed' }
                Clear-Content $calls
            }
        }
    }
    $admin = $true
    $reply = 'Y'
    & $script -NoPause
    if ($LASTEXITCODE -ne 0 -or (Get-Content $calls) -join ',' -ne 'tdr,prompt,tdr --delay 10') { throw 'Consent path changed' }
    Clear-Content $calls
    & $script -Reset -Yes -NoPause
    if ($LASTEXITCODE -ne 0 -or (Get-Content $calls) -join ',' -ne 'tdr,tdr --reset') { throw 'Explicit consent path changed' }
} finally {
    foreach ($name in 'fake.ps1', 'launch-checks.ps1', 'raise-gpu-timeout.ps1', 'calls') {
        Remove-Item -LiteralPath (Join-Path $fixture $name) -ErrorAction SilentlyContinue
    }
    if (Test-Path -LiteralPath $fixture) { [IO.Directory]::Delete($fixture) }
}
