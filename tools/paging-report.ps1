# Example: ./paging-report.ps1 run.etl 1234 | Export-Csv frames.csv -NoTypeInformation
# Rows cover successive non-test DXGI Present starts (including quiet intervals).
# Transfer counters cover all adapters/processes. Title counters use allocation owner
# PID; a residency reference event is not necessarily a physical transfer.
# Check ETL loss counters in WPA before relying on owner attribution. The raw ETL
# may contain file paths; the CSV does not export them.
param(
    [Parameter(Mandatory)][string]$TracePath,
    [Parameter(Mandatory)][int]$GamePid,
    [UInt64]$SwapChain
)
$ErrorActionPreference = 'Stop'
$allocations = @{}
$previous = $null
$frame = 0
$videoSeen = $false
$selectedChain = $null
$explicitChain = $PSBoundParameters.ContainsKey('SwapChain')

function Get-Number($fields, $name) {
    if (!$fields.ContainsKey($name)) { throw "ETW payload missing $name" }
    return [UInt64]$fields[$name]
}
function New-Counters {
    [ordered]@{
        SystemTransfers = 0L; SystemTransferBytes = 0L
        TitleMakeResident = 0L; TitleMakeResidentAllocationBytes = 0L
        TitleEvicts = 0L; TitleEvictAllocationBytes = 0L
        OtherMakeResident = 0L; OtherEvicts = 0L
        UnknownOwnerMakeResident = 0L; UnknownOwnerEvicts = 0L
    }
}
$counts = New-Counters
Get-WinEvent -Oldest -Path $TracePath | ForEach-Object {
    $record = $_
    try {
        $isPresent = $record.ProviderName -eq 'Microsoft-Windows-DXGI'
        if ($isPresent) {
            if ($record.Id -ne 42 -or $record.ProcessId -ne $GamePid) { return }
        } elseif ($record.ProviderName -ne 'Microsoft-Windows-DxgKrnl' -or
                  $record.Id -notin 33,34,35,53,306,320,321) { return }
        else { $videoSeen = $true }

        $fields = @{}
        foreach ($item in ([xml]$record.ToXml()).Event.EventData.Data) {
            $fields[$item.GetAttribute('Name')] = $item.InnerText
        }
        if ($isPresent) {
            if (((Get-Number $fields Flags) -band 1) -ne 0) { return }
            $chain = Get-Number $fields pIDXGISwapChain
            if ($explicitChain -and $chain -ne $SwapChain) { return }
            if ($null -ne $selectedChain -and $selectedChain -ne $chain) {
                throw 'Multiple game swap chains. Inspect DXGI Present events and rerun with -SwapChain.'
            }
            $selectedChain = $chain
            $now = $record.TimeCreated.ToUniversalTime()
            if ($null -ne $previous) {
                $frame++
                $row = [ordered]@{ Interval = $frame; StartUtc = $previous.ToString('o')
                    TraceLossStatus = 'unverified'; EndUtc = $now.ToString('o'); PresentIntervalMs = ($now - $previous).TotalMilliseconds }
                foreach ($key in $counts.Keys) { $row[$key] = $counts[$key] }
                [pscustomobject]$row
            }
            $previous = $now
            $counts = New-Counters
        } elseif ($record.Id -in 33,34,35) {
            $handle = Get-Number $fields hVidMmGlobalAlloc
            if (!$handle) { return }
            if ($record.Id -eq 34) { $allocations.Remove($handle) }
            else {
                $allocations[$handle] = @{ Owner = Get-Number $fields hProcessId
                    Bytes = Get-Number $fields allocSize }
            }
        } elseif ($record.Id -in 53,306) {
            $counts.SystemTransfers++
            $counts.SystemTransferBytes += Get-Number $fields TransferSize
        } else {
            $allocation = $allocations[(Get-Number $fields pVidMmAlloc)]
            if ($record.Id -eq 320) {
                if (!$allocation) { $counts.UnknownOwnerMakeResident++ }
                elseif ($allocation.Owner -ne $GamePid) { $counts.OtherMakeResident++ }
                else {
                    $counts.TitleMakeResident++
                    $counts.TitleMakeResidentAllocationBytes += $allocation.Bytes
                }
            } else {
                if (!$allocation) { $counts.UnknownOwnerEvicts++ }
                elseif ($allocation.Owner -ne $GamePid) { $counts.OtherEvicts++ }
                else {
                    $counts.TitleEvicts++
                    $counts.TitleEvictAllocationBytes += $allocation.Bytes
                }
            }
        }
    } finally { $record.Dispose() }
}
if (!$frame) { throw 'No complete DXGI Present interval for this PID and swap chain.' }
if (!$videoSeen) { Write-Warning 'No selected DxgKrnl records. Paging coverage is unverified.' }
