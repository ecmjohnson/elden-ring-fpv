# The CI tasks, the same on a PC and on GitHub (.github\workflows\ci.yml
# runs this script). No game needed.
#
#   tools\ci.ps1                    # everything: build, test, package
#   tools\ci.ps1 -Task test         # one task: build, test or package
#   tools\ci.ps1 -Task build,test
#
#   build    cargo build --release, with and without the debug-tools feature
#   test     cargo test --release, with and without debug-tools
#   package  tools\fetch_libfpv.ps1 (when bin\ lacks the libfpv in
#            LIBFPV_VERSION) and
#            tools\package.ps1: dist\elden-ring-fpv-<build>.zip
#
# The debug-tools build runs first, so target\release ends with the DLL as
# shipped (the package refuses a debug-tools DLL). Cargo.lock is used as
# committed (--locked). ERFPV_BUILD_NUMBER, if set, is the build number
# (CI sets the run number): build-<n> in the build string, the DLL's first
# version number, and the archive's name.
param([string[]]$Task = @('build', 'test', 'package'))
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$Task = @($Task | ForEach-Object { $_ -split ',' } | ForEach-Object { $_.Trim().ToLower() } | Where-Object { $_ })
foreach ($t in $Task) {
    if ($t -notin 'build', 'test', 'package') { throw "unknown task '$t' (build, test, package)" }
}

$results = [System.Collections.Generic.List[object]]::new()
function Invoke-Step([string]$name, [scriptblock]$body) {
    Write-Host ""
    Write-Host "==> $name" -ForegroundColor Cyan
    $sw = [Diagnostics.Stopwatch]::StartNew()
    try {
        & $body
        $results.Add([pscustomobject]@{ Step = $name; Result = 'ok'; Seconds = [int]$sw.Elapsed.TotalSeconds })
    } catch {
        $results.Add([pscustomobject]@{ Step = $name; Result = 'FAILED'; Seconds = [int]$sw.Elapsed.TotalSeconds })
        $results | Format-Table -AutoSize | Out-String | Write-Host
        throw
    }
}
function Invoke-Cargo {
    Write-Host "cargo $args"
    & cargo @args
    if ($LASTEXITCODE -ne 0) { throw "cargo $args failed ($LASTEXITCODE)" }
}

Push-Location $root
try {
    # Debug-tools first, then the shipped build: target\release ends as shipped.
    foreach ($features in @(@('--features', 'debug-tools'), @())) {
        $label = if ($features) { 'debug-tools' } else { 'shipped' }
        if ('build' -in $Task) {
            Invoke-Step "build ($label)" { Invoke-Cargo build --release --locked @features }
        }
        if ('test' -in $Task) {
            Invoke-Step "test ($label)" { Invoke-Cargo test --release --locked @features }
        }
    }
    if ('package' -in $Task) {
        Invoke-Step 'libfpv binaries' {
            $v = (Get-Content (Join-Path $root 'LIBFPV_VERSION') -TotalCount 1).Trim()
            if (Test-Path (Join-Path $root "bin\libfpv-$v\libfpv.dll")) {
                Write-Host "bin\libfpv-$v is there"
            } else {
                & (Join-Path $PSScriptRoot 'fetch_libfpv.ps1')
            }
        }
        # The DLL as shipped (a no-op when the build task already made it).
        Invoke-Step 'package' {
            Invoke-Cargo build --release --locked
            & (Join-Path $PSScriptRoot 'package.ps1') -NoBuild
        }
    }
} finally {
    Pop-Location
}
Write-Host ""
$results | Format-Table -AutoSize | Out-String | Write-Host
