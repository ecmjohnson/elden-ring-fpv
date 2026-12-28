# Packs a release archive, dist\elden-ring-fpv-<build>.zip, laid out to be
# unpacked anywhere for Mod Engine 3, or into a Mod Engine 2 folder:
#   libfpv\libfpv_eldenring.dll      the mod
#   libfpv\libfpv.dll                libfpv's client (MIT / GPL-3.0)
#   libfpv\libfpv-server.exe         the simulation (GPL-3.0)
#   libfpv\libfpv-fonts\, libfpv-presets\, libfpv-models\
#   libfpv\libfpv.LICENSE.txt, libfpv.LICENSE-MIT.txt   libfpv's licences
#   libfpv\LICENSE-libfpv_eldenring.txt                 the mod's
#   libfpv\THIRD_PARTY_NOTICES.md, THIRD_PARTY_LICENSES.txt
#                                    what else is in the DLL (licenses.ps1)
#   elden-ring-fpv.me3               Mod Engine 3's profile (2 ignores it)
#   README.md
# (All but two files are in libfpv\: the rest of a Mod Engine folder is the
# player's.)
# Run tools\fetch_libfpv.ps1 first. -NoBuild packs the DLL already in
# target\release; -Pdb adds its .pdb. The DLL is built without the
# `debug-tools` feature, and one built with it is refused.
param([switch]$NoBuild, [switch]$Pdb)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
# No version number (libfpv's rule for integrations): build-<n> from CI's run
# number (ERFPV_BUILD_NUMBER), else dev-<commit>.
$n = 0
if ($env:ERFPV_BUILD_NUMBER) { [void][int]::TryParse($env:ERFPV_BUILD_NUMBER, [ref]$n) }
$version = if ($n -gt 0) { "build-$n" } else { 'dev-' + (git -C $root rev-parse --short=12 HEAD) }
if (-not $NoBuild) {
    Push-Location $root
    cargo build --release
    if ($LASTEXITCODE -ne 0) { Pop-Location; throw 'cargo build failed' }
    Pop-Location
}
$dll = Join-Path $root 'target\release\libfpv_eldenring.dll'
if (Select-String -Path $dll -Pattern 'autotest.txt' -SimpleMatch -Quiet) {
    throw "$dll was built with the debug-tools feature: build it with plain cargo build --release"
}
$libfpvVersion = (Get-Content (Join-Path $root 'LIBFPV_VERSION') -TotalCount 1).Trim()
$lib = Join-Path $root "bin\libfpv-$libfpvVersion"
if (-not (Test-Path (Join-Path $lib 'libfpv.dll'))) { throw "run tools\fetch_libfpv.ps1 first ($lib)" }
# The notices name the libfpv in the archive, and where its source is.
foreach ($f in 'THIRD_PARTY_NOTICES.md', 'docs\LICENSING.md') {
    $named = @([regex]::Matches([IO.File]::ReadAllText((Join-Path $root $f)), '(?<![\d.])\d+\.\d+\.\d+').Value | Sort-Object -Unique)
    if ($named.Count -ne 1 -or $named[0] -ne $libfpvVersion) { throw "$f names libfpv $($named -join ', '), the archive has $libfpvVersion" }
}
$stage = Join-Path $root "dist\elden-ring-fpv-$version"
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
$dst = Join-Path $stage 'libfpv'
New-Item -ItemType Directory -Force $dst | Out-Null
Copy-Item (Join-Path $root 'target\release\libfpv_eldenring.dll') $dst
if ($Pdb) { Copy-Item (Join-Path $root 'target\release\libfpv_eldenring.pdb') $dst }
foreach ($f in 'libfpv.dll', 'libfpv-server.exe') { Copy-Item (Join-Path $lib $f) $dst }
foreach ($f in 'LICENSE', 'LICENSE-MIT') { Copy-Item (Join-Path $lib $f) (Join-Path $dst "libfpv.$f.txt") }
foreach ($d in 'libfpv-fonts', 'libfpv-presets', 'libfpv-models') { Copy-Item (Join-Path $lib $d) $dst -Recurse }
foreach ($f in 'README.md', 'res\elden-ring-fpv.me3') { Copy-Item (Join-Path $root $f) $stage }
Copy-Item (Join-Path $root 'LICENSE') (Join-Path $dst 'LICENSE-libfpv_eldenring.txt')
Copy-Item (Join-Path $root 'THIRD_PARTY_NOTICES.md') $dst
& (Join-Path $PSScriptRoot 'licenses.ps1') -Out (Join-Path $dst 'THIRD_PARTY_LICENSES.txt')
$zip = Join-Path $root "dist\elden-ring-fpv-$version.zip"
if (Test-Path $zip) { Remove-Item -Force $zip }
# Entry names with '/' (Compress-Archive in Windows PowerShell 5.1 writes '\').
Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem
$archive = [System.IO.Compression.ZipFile]::Open($zip, 'Create')
foreach ($file in Get-ChildItem $stage -Recurse -File | Sort-Object FullName) {
    $name = $file.FullName.Substring($stage.Length + 1).Replace('\', '/')
    [System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile($archive, $file.FullName, $name, 'Optimal') | Out-Null
}
$archive.Dispose()
Remove-Item -Recurse -Force $stage
Get-Item $zip | Select-Object FullName, Length | Format-Table -AutoSize
