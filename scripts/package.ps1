# Builds the Windows beta archive for testers into dist\release (Windows counterpart of
# scripts/package.sh, which makes the Linux archive and the APK):
#
#   openlink-<version>-windows-x86_64.zip   openlink.exe, the SteamVR driver, install-driver.bat
#
#   scripts\package.ps1
#
# <version> is the crate version and the commit, with "-dirty" if the code has uncommitted
# changes. Needs what install-driver.ps1 needs: Rust (MSVC) and the Vulkan SDK. No source code
# goes into the archive: only what runs, the install scripts and a README.
$ErrorActionPreference = 'Stop'

$root = Split-Path -Parent $PSScriptRoot
Set-Location $root
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    $env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
}

# rustc writes the paths of source files into the program (for panic messages), and with them the
# builder's account name, which testers have no use for. The separator is what cargo expects: paths
# may contain spaces.
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$env:CARGO_ENCODED_RUSTFLAGS = @("--remap-path-prefix=$cargoHome=cargo", "--remap-path-prefix=$root=openlink") -join [char]0x1f

# Stops the build if the account's folder is in there all the same.
function Assert-NoPersonalPath([string]$File) {
    $text = [Text.Encoding]::Latin1.GetString([IO.File]::ReadAllBytes((Resolve-Path $File)))
    if ($text.Contains($env:USERPROFILE, 'OrdinalIgnoreCase')) { throw "$File contains the path $env:USERPROFILE" }
}

$crateVersion = (Select-String -Path Cargo.toml -Pattern '^version = "(.*)"').Matches[0].Groups[1].Value
$commit = (git rev-parse --short HEAD).Trim()
# Only changes to what is built count (not the packaging scripts).
$dirty = if (git status --porcelain -- crates driver Cargo.toml Cargo.lock) { '-dirty' } else { '' }
$version = "$crateVersion-$commit$dirty"
$protocol = (Select-String -Path crates\openlink-protocol\src\lib.rs -Pattern 'pub const PROTOCOL_VERSION: u16 = (\d+);').Matches[0].Groups[1].Value

cargo build --release -p openlink-server -p openlink-driver
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
Assert-NoPersonalPath target\release\openlink.exe
Assert-NoPersonalPath target\release\driver_openlink.dll

$out = Join-Path $root 'dist\release'
$name = "openlink-$version-windows-x86_64"
$stage = Join-Path $out "stage\$name"
if (Test-Path (Join-Path $out 'stage')) { Remove-Item -Recurse -Force (Join-Path $out 'stage') }
$driver = Join-Path $stage 'driver\openlink'
New-Item -ItemType Directory -Force (Join-Path $driver 'bin\win64') | Out-Null

Copy-Item target\release\openlink.exe $stage
Copy-Item -Recurse -Force driver\openlink\* $driver
Copy-Item target\release\driver_openlink.dll (Join-Path $driver 'bin\win64')
Copy-Item scripts\release\install-driver.ps1, scripts\release\install-driver.bat $stage
Copy-Item scripts\release\README-windows.txt (Join-Path $stage 'README.txt')
$built = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mmZ")
$full = (git rev-parse HEAD).Trim()
@(
    "OpenLink $version (windows-x86_64)",
    "Protocol ${protocol}: the desktop app, the driver and the headset app must all have it.",
    "Built $built from commit $full$dirty"
) | Set-Content -Encoding ascii (Join-Path $stage 'VERSION.txt')

$zip = Join-Path $out "$name.zip"
if (Test-Path $zip) { Remove-Item -Force $zip }
# The folder itself (not its contents), so unpacking makes one folder.
Compress-Archive -Path $stage -DestinationPath $zip -CompressionLevel Optimal
Remove-Item -Recurse -Force (Join-Path $out 'stage')
Get-Item $zip | Format-Table -AutoSize Length, FullName
