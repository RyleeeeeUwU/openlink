# Registers (or with -Remove unregisters) the OpenLink SteamVR driver that comes in this
# folder. SteamVR loads it from where it is, so run this again if you move the folder.
# install-driver.bat runs this with a double-click.
#
#   .\install-driver.ps1           # register
#   .\install-driver.ps1 -Remove   # unregister
param([switch]$Remove)
$ErrorActionPreference = 'Stop'

$driver = Join-Path $PSScriptRoot 'driver\openlink'

# SteamVR: $env:STEAMVR_PATH, else every Steam library listed in libraryfolders.vdf.
function Find-SteamVR {
    if ($env:STEAMVR_PATH) { return $env:STEAMVR_PATH }
    $steam = (Get-ItemProperty 'HKCU:\Software\Valve\Steam' -ErrorAction SilentlyContinue).SteamPath
    if (-not $steam) { $steam = "${env:ProgramFiles(x86)}\Steam" }
    $libraries = @($steam)
    $vdf = Join-Path $steam 'steamapps\libraryfolders.vdf'
    if (Test-Path $vdf) {
        $libraries += Select-String -Path $vdf -Pattern '"path"\s+"([^"]+)"' |
            ForEach-Object { $_.Matches[0].Groups[1].Value -replace '\\\\', '\' }
    }
    foreach ($lib in $libraries) {
        $candidate = Join-Path $lib 'steamapps\common\SteamVR'
        if (Test-Path (Join-Path $candidate 'bin\win64\vrpathreg.exe')) { return $candidate }
    }
    return $null
}

$steamvr = Find-SteamVR
if (-not $steamvr) {
    Write-Error 'SteamVR not found. Install it from Steam, or set STEAMVR_PATH to its folder.'
}
$vrpathreg = Join-Path $steamvr 'bin\win64\vrpathreg.exe'

if ($Remove) {
    & $vrpathreg removedriver $driver
    Write-Host 'OpenLink driver unregistered.'
    exit 0
}

if (Get-Process vrserver -ErrorAction SilentlyContinue) {
    Write-Error 'SteamVR is running; close it first, then run this again.'
}

& $vrpathreg adddriver $driver
Write-Host "OpenLink driver registered from $driver"
Write-Host 'Now start openlink.exe, then SteamVR (from Steam).'
