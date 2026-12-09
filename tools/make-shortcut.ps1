# Creates a Windows Desktop shortcut for Xiaohu Launcher with the Xiaohu icon.
# Not run automatically: run this script manually if you want a desktop shortcut.
#   powershell -NoProfile -ExecutionPolicy Bypass -File tools\make-shortcut.ps1
#   powershell -NoProfile -ExecutionPolicy Bypass -File tools\make-shortcut.ps1 -OutPath "D:\MyLinks\Xiaohu.lnk"
param(
    [string]$OutPath = '',
    [string]$ShortcutName = 'Xiaohu Launcher.lnk'
)
$ErrorActionPreference = 'Stop'
$repo = Split-Path $PSScriptRoot -Parent
$launcherCmd = Join-Path $repo 'Xiaohu-Launcher.cmd'
$iconPath = Join-Path $repo 'assets\xiaohu.ico'

if (-not (Test-Path -LiteralPath $launcherCmd -PathType Leaf)) {
    Write-Error "Not found: $launcherCmd"
    exit 1
}

if (-not $OutPath) {
    $desktop = [Environment]::GetFolderPath('Desktop')
    if (-not $desktop) {
        Write-Error 'Could not locate the Desktop folder. Pass -OutPath explicitly.'
        exit 1
    }
    $OutPath = Join-Path $desktop $ShortcutName
}

$parent = Split-Path $OutPath -Parent
if ($parent -and -not (Test-Path -LiteralPath $parent -PathType Container)) {
    New-Item -ItemType Directory -Force -Path $parent | Out-Null
}

$wsh = New-Object -ComObject WScript.Shell
$sc = $wsh.CreateShortcut($OutPath)
$sc.TargetPath = $launcherCmd
$sc.WorkingDirectory = $repo
$sc.Description = 'Xiaohu Launcher'
# 7 = Minimized so the short .cmd shim does not flash a console window.
$sc.WindowStyle = 7
if (Test-Path -LiteralPath $iconPath -PathType Leaf) {
    $sc.IconLocation = "$iconPath,0"
}
$sc.Save()
Write-Host "Created shortcut: $OutPath"
if (Test-Path -LiteralPath $iconPath -PathType Leaf) {
    Write-Host "Icon: $iconPath"
} else {
    Write-Host "Note: $iconPath was not found; shortcut uses the default icon."
}
