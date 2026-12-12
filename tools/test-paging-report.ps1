# Run directly in PowerShell. Synthetic Present and transfer records only.
$ErrorActionPreference = 'Stop'
function Get-WinEvent([switch]$Oldest, [string]$Path) {
    foreach ($ms in 0, 10, 51) {
        $present = $ms -ne 10
        $record = [pscustomobject]@{
            TimeCreated = [datetime]'2000-01-01Z' + [timespan]::FromMilliseconds($ms)
            ProviderName = if ($present) { 'Microsoft-Windows-DXGI' } else { 'Microsoft-Windows-DxgKrnl' }
            Id = if ($present) { 42 } else { 53 }
            ProcessId = 17
        }
        $record | Add-Member ScriptMethod ToXml {
            '<Event><EventData><Data Name="pIDXGISwapChain">100</Data><Data Name="Flags">0</Data><Data Name="TransferSize">7</Data></EventData></Event>'
        }
        $record | Add-Member ScriptMethod Dispose {}
        $record
    }
}
$row = & "$PSScriptRoot/paging-report.ps1" fixture.etl 17
if ($row.TraceLossStatus -ne 'unverified' -or $row.SystemTransferBytes -ne 7 -or $row.PresentIntervalMs -ne 51) {
    throw 'A selected paging record must not certify trace completeness.'
}
