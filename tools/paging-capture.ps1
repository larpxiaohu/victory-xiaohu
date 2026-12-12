# Run from an elevated shell. Start before launching the game.
param(
    [Parameter(Mandatory)][ValidateSet('Start','Stop')][string]$Action,
    [Parameter(Mandatory)][string]$TracePath
)
$ErrorActionPreference = 'Stop'
$path = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($TracePath)
if (Test-Path -LiteralPath $path) { throw "Output file already exists: $path" }
if ($Action -eq 'Start') {
    if ("$env:XIAOHU_DIAG_PAGING".Trim() -notin '1','on','true','yes') {
        throw 'Set XIAOHU_DIAG_PAGING=1 to enable paging capture.'
    }
    $dir = Split-Path -Parent $path
    if (!(Test-Path -LiteralPath $dir -PathType Container)) { throw 'Trace directory must exist.' }
    wpr -start "$PSScriptRoot\paging.wprp!Paging" -filemode -recordtempto $dir -instancename XiaohuPaging
} else {
    wpr -stop $path -instancename XiaohuPaging
}
if ($LASTEXITCODE -ne 0) { throw "WPR $Action failed ($LASTEXITCODE)." }
