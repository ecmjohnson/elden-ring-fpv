# Builds the mod and copies it with libfpv into a Mod Engine folder (3 or 2:
# tools\modengine.ps1):
#   <ModEngine>\libfpv\libfpv_eldenring.dll   the mod
#   <ModEngine>\libfpv\libfpv.dll             libfpv's client (MIT / GPL-3.0)
#   <ModEngine>\libfpv\libfpv-server.exe      the simulation (GPL-3.0)
#   <ModEngine>\libfpv\libfpv-fonts\, libfpv-presets\, libfpv-models\
# and makes sure it is loaded: Mod Engine 3 by <ModEngine>\elden-ring-fpv.me3,
# Mod Engine 2 by config_eldenring.toml. Run tools\fetch_libfpv.ps1 first.
# -DebugTools builds with the `debug-tools` feature: test scripts
# (autotest.txt), test commands, dumps and the watchpoint (Cargo.toml).
# -Coverage (with -DebugTools) builds with coverage instrumentation
# (cargo-llvm-cov) into target\coverage, for tools\systest.ps1 -Coverage.
param(
    [string]$ModEngine,
    [switch]$NoBuild,
    [switch]$DebugTools,
    [switch]$Coverage
)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'modengine.ps1')
if (-not $ModEngine) { $ModEngine = $DefaultModEngine }
$engine = Get-ModEngineVersion $ModEngine
$root = Split-Path -Parent $PSScriptRoot
$built = Join-Path $root 'target\release'
if ($Coverage) {
    if (-not $DebugTools) { throw '-Coverage needs -DebugTools (the runner asks for the counters)' }
    $built = Join-Path $root 'target\coverage\release'
}
if (-not $NoBuild) {
    Push-Location $root
    if ($Coverage) {
        # cargo-llvm-cov's build environment (its rustc wrapper instruments
        # this crate only), for this build only.
        $saved = @{}
        # Its "info:" line on stderr is no error (PowerShell 5.1 makes one).
        $ErrorActionPreference = 'Continue'
        $envLines = cargo llvm-cov show-env 2>$null
        $ErrorActionPreference = 'Stop'
        foreach ($line in $envLines) {
            if ($line -match "^(\w+)='?(.*?)'?$") {
                $saved[$Matches[1]] = [Environment]::GetEnvironmentVariable($Matches[1])
                [Environment]::SetEnvironmentVariable($Matches[1], $Matches[2])
            }
        }
        if (-not $saved.Count) { Pop-Location; throw 'cargo llvm-cov show-env gave nothing (cargo-llvm-cov installed?)' }
        $saved['CARGO_TARGET_DIR'] = $env:CARGO_TARGET_DIR
        $env:CARGO_TARGET_DIR = Join-Path $root 'target\coverage'
        try { cargo build --release --features debug-tools; $ok = $LASTEXITCODE -eq 0 }
        finally { foreach ($k in $saved.Keys) { [Environment]::SetEnvironmentVariable($k, $saved[$k]) } }
    } else {
        if ($DebugTools) { cargo build --release --features debug-tools } else { cargo build --release }
        $ok = $LASTEXITCODE -eq 0
    }
    if (-not $ok) { Pop-Location; throw 'cargo build failed' }
    Pop-Location
}
$game = Get-Process eldenring -ErrorAction SilentlyContinue
if ($game) { throw "eldenring.exe is running (pid $($game.Id)): close it before deploying" }
$dst = Join-Path $ModEngine 'libfpv'
New-Item -ItemType Directory -Force $dst | Out-Null
$libfpvVersion = (Get-Content (Join-Path $root 'LIBFPV_VERSION') -TotalCount 1).Trim()
$lib = Join-Path $root "bin\libfpv-$libfpvVersion"
if (-not (Test-Path (Join-Path $lib 'libfpv.dll'))) { throw "run tools\fetch_libfpv.ps1 first ($lib)" }
Copy-Item (Join-Path $built 'libfpv_eldenring.dll') $dst -Force
Copy-Item (Join-Path $built 'libfpv_eldenring.pdb') $dst -Force -ErrorAction SilentlyContinue
foreach ($f in 'libfpv.dll', 'libfpv-server.exe', 'LICENSE', 'LICENSE-MIT') { Copy-Item (Join-Path $lib $f) $dst -Force }
foreach ($d in 'libfpv-fonts', 'libfpv-presets', 'libfpv-models') { Copy-Item (Join-Path $lib $d) $dst -Recurse -Force }
Copy-Item (Join-Path $root 'LICENSE') (Join-Path $dst 'LICENSE-libfpv_eldenring.txt') -Force -ErrorAction SilentlyContinue
Copy-Item (Join-Path $root 'THIRD_PARTY_NOTICES.md') $dst -Force -ErrorAction SilentlyContinue

if ($engine -eq 3) {
    # The mod's own profile; the player's other profiles are left alone.
    Copy-Item (Join-Path $root "res\$ProfileName") $ModEngine -Force
    Write-Output "deployed to $dst"
    Write-Output "Mod Engine 3 profile: $(Join-Path $ModEngine $ProfileName)"
    return
}
# config_eldenring.toml: load the mod, and no crash dumps sent to the Mod
# Engine 2 developers' crash server.
$cfg = Join-Path $ModEngine 'config_eldenring.toml'
$text = Get-Content $cfg -Raw
$entry = '"libfpv\\libfpv_eldenring.dll"'
if ($text -notmatch [regex]::Escape($entry)) {
    $text = [regex]::Replace($text, '(?m)^external_dlls\s*=\s*\[(.*?)\]', {
        param($m)
        $inner = $m.Groups[1].Value.Trim()
        if ($inner) { "external_dlls = [ $inner, $entry ]" } else { "external_dlls = [ $entry ]" }
    })
}
if ($text -notmatch '(?m)^crash_reporting\s*=') {
    $text = $text -replace '(?m)^(debug\s*=[^\r\n]*)', "`$1`r`n`r`n# Don't upload crash dumps of modded sessions (added by elden-ring-fpv's deploy).`r`ncrash_reporting = false"
}
[System.IO.File]::WriteAllText($cfg, $text, (New-Object System.Text.UTF8Encoding $false))
Write-Output "deployed to $dst"
Select-String -Path $cfg -Pattern '^(external_dlls|crash_reporting)'
