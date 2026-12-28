# Builds tools/check_layout.c with MSVC and prints libfpv's struct sizes, to
# compare with EXPECTED_SIZES in src/fpv.rs.
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$vs = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
$vcvars = Join-Path $vs 'VC\Auxiliary\Build\vcvars64.bat'
$out = Join-Path $env:TEMP 'erfpv_check_layout'
New-Item -ItemType Directory -Force $out | Out-Null
$src = Join-Path $root 'tools\check_layout.c'
$libfpvVersion = (Get-Content (Join-Path $root 'LIBFPV_VERSION') -TotalCount 1).Trim()
$inc = Join-Path $root "bin\libfpv-$libfpvVersion"
cmd /c "`"$vcvars`" >nul && cl /nologo /W3 /I`"$inc`" /Fe`"$out\check_layout.exe`" /Fo`"$out\\`" `"$src`" >nul && `"$out\check_layout.exe`""
