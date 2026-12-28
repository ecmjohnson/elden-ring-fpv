# Downloads libfpv's release binaries (the version in LIBFPV_VERSION, or
# -Version) into bin\libfpv-<version>:
#   libfpv.dll (the client, from libfpv-<version>-win64-split.zip) and the
#   same version's simulation server, fonts and presets (from the portable
#   runtime).
# Nothing else is extracted from the runtime. The drone model (quad5, from
#   libfpv's docs/models at the same tag) goes to libfpv-models\.
param([string]$Version)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$root = Split-Path -Parent $PSScriptRoot
if (-not $Version) { $Version = (Get-Content (Join-Path $root 'LIBFPV_VERSION') -TotalCount 1).Trim() }
$out = Join-Path $root "bin\libfpv-$Version"
$tmp = Join-Path $env:TEMP "erfpv-fetch-$Version"
New-Item -ItemType Directory -Force $out, $tmp | Out-Null
$base = "https://github.com/hammerill/libfpv/releases/download/v$Version"
$split = Join-Path $tmp "libfpv-$Version-win64-split.zip"
$runtime = Join-Path $tmp "libfpv-runtime-$Version-portable.zip"
if (-not (Test-Path $split)) { Invoke-WebRequest "$base/libfpv-$Version-win64-split.zip" -OutFile $split }
if (-not (Test-Path $runtime)) { Invoke-WebRequest "$base/libfpv-runtime-$Version-portable.zip" -OutFile $runtime }
Add-Type -AssemblyName System.IO.Compression.FileSystem
$z = [System.IO.Compression.ZipFile]::OpenRead($split)
foreach ($e in $z.Entries) { if ($e.Name) { [System.IO.Compression.ZipFileExtensions]::ExtractToFile($e, (Join-Path $out $e.Name), $true) } }
$z.Dispose()
$z = [System.IO.Compression.ZipFile]::OpenRead($runtime)
$prefix = "$Version/"
foreach ($e in $z.Entries) {
    if (-not $e.Name -or -not $e.FullName.StartsWith($prefix)) { continue }
    $rel = $e.FullName.Substring($prefix.Length)
    if ($rel -ne 'libfpv-server.exe' -and -not $rel.StartsWith('libfpv-fonts/') -and -not $rel.StartsWith('libfpv-presets/')) { continue }
    $dst = Join-Path $out $rel
    New-Item -ItemType Directory -Force (Split-Path $dst) | Out-Null
    [System.IO.Compression.ZipFileExtensions]::ExtractToFile($e, $dst, $true)
}
foreach ($n in 'LICENSE.txt', 'README.txt') {
    $e = $z.GetEntry($n)
    if ($e) { [System.IO.Compression.ZipFileExtensions]::ExtractToFile($e, (Join-Path $out "runtime-$n"), $true) }
}
$z.Dispose()
$models = Join-Path $out 'libfpv-models'
New-Item -ItemType Directory -Force $models | Out-Null
foreach ($n in 'quad5.obj', 'quad5.mtl', 'quad5.json') {
    $dst = Join-Path $models $n
    if (-not (Test-Path $dst)) { Invoke-WebRequest "https://raw.githubusercontent.com/hammerill/libfpv/v$Version/docs/models/quad5/$n" -OutFile $dst }
}
Get-ChildItem $out | Select-Object Name, Length | Format-Table -AutoSize
