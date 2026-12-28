# Writes the licence texts of everything compiled into the mod's DLL into one
# file, for the release archive (docs/LICENSING.md, "What a release ZIP must
# contain"): tools\licenses.ps1 -Out THIRD_PARTY_LICENSES.txt
#
# The crates come from Cargo.lock (`cargo metadata`: the normal dependencies
# on Windows, no build scripts, proc macros or dev-dependencies), so the file
# is never out of date. A crate that offers MIT or something else is taken
# under MIT. Stops when a crate has no licence text that is known here.
param([Parameter(Mandatory)][string]$Out)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot

# Crates whose package has no licence file: the text they name, with their
# authors. (The Rust standard library is compiled in too.)
$mit = @'
Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
'@
$noFile = 'fxhash', 'libudis86-sys', 'slice-pool2'

Push-Location $root
try {
    $json = cargo metadata --format-version 1 --locked --filter-platform x86_64-pc-windows-msvc
    if ($LASTEXITCODE -ne 0) { throw "cargo metadata failed ($LASTEXITCODE)" }
} finally {
    Pop-Location
}
$meta = ($json -join '') | ConvertFrom-Json
$packages = @{}; foreach ($p in $meta.packages) { $packages[$p.id] = $p }
$nodes = @{}; foreach ($n in $meta.resolve.nodes) { $nodes[$n.id] = $n }

# What the DLL is made of: normal dependencies from the root on.
$used = @{}
$todo = [System.Collections.Generic.Stack[string]]::new()
$todo.Push($meta.resolve.root)
while ($todo.Count) {
    $id = $todo.Pop()
    if ($used.ContainsKey($id)) { continue }
    $used[$id] = $true
    foreach ($d in $nodes[$id].deps) {
        $normal = @($d.dep_kinds | Where-Object { $null -eq $_.kind }).Count -gt 0
        $macro = @($packages[$d.pkg].targets | Where-Object { $_.kind -contains 'proc-macro' }).Count -gt 0
        if ($normal -and -not $macro) { $todo.Push($d.pkg) }
    }
}
$used.Remove($meta.resolve.root)

function Read-Text([string]$path) { [IO.File]::ReadAllText($path).Replace("`r`n", "`n").Trim() }

# One entry per text, with all the crates it covers.
$texts = [ordered]@{}
function Add-Text([string]$name, [string]$text) {
    if (-not $texts.Contains($text)) { $texts[$text] = [System.Collections.Generic.List[string]]::new() }
    if (-not $texts[$text].Contains($name)) { $texts[$text].Add($name) }
}
foreach ($p in $used.Keys | ForEach-Object { $packages[$_] } | Sort-Object name, version) {
    $name = "$($p.name) $($p.version)"
    $dir = Split-Path $p.manifest_path
    $files = @()
    # A crate of a workspace (fromsoftware-rs) has its texts at the top.
    for ($d = $dir; $d -and -not $files; $d = Split-Path $d) {
        $files = @(Get-ChildItem -LiteralPath $d -File | Where-Object { $_.Name -match '^(un)?licen[cs]e|^copy(ing|right)|^notice' })
        if (-not $p.source.StartsWith('git+') -or (Test-Path -LiteralPath (Join-Path $d '.git'))) { break }
    }
    if ($p.license -match '\bOR\b|/' -and @($files | Where-Object { $_.Name -match '^license-mit$' }).Count) {
        $files = @($files | Where-Object { $_.Name -notmatch '^licen[cs]e-(apache|bsd)|^unlicense' })
    }
    foreach ($f in $files) { Add-Text $name (Read-Text $f.FullName) }
    if (-not $files) {
        if ($p.name -notin $noFile -or $p.license -notmatch '\bMIT\b') { throw "$name ($($p.license)): no licence file in $dir; add it to tools\licenses.ps1" }
        Add-Text $name ("MIT License`n`nCopyright (c) $($p.authors -join ', ')`n$($p.repository)`n`n$mit".Replace("`r`n", "`n").Trim())
    }
    # The disassembler that crate compiles in, under a licence of its own:
    # the comment at the top of its source.
    if ($p.name -eq 'libudis86-sys') {
        $source = Read-Text (Join-Path $dir 'libudis86\udis86.c')
        if ($source -notmatch '(?s)^/\*(.*?Redistribution and use.*?)\*/') { throw 'no licence at the top of udis86.c' }
        Add-Text 'udis86 (in libudis86-sys)' (($Matches[1] -split "`n" | ForEach-Object { ($_ -replace '^ \* ?', '').TrimEnd() }) -join "`n").Trim()
    }
}
Add-Text 'the Rust standard library' ("MIT License`n`nCopyright (c) The Rust Project Contributors`nhttps://github.com/rust-lang/rust`n`n$mit".Replace("`r`n", "`n").Trim())

$line = '=' * 78
$parts = @("Licences of the software compiled into libfpv_eldenring.dll (libfpv for`nELDEN RING). THIRD_PARTY_NOTICES.md says what each part is.")
foreach ($t in $texts.Keys) { $parts += "$line`n$($texts[$t] -join "`n")`n$line`n`n$t" }
$full = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Out)
[IO.File]::WriteAllText($full, ($parts -join "`n`n") + "`n", [Text.UTF8Encoding]::new($false))
Write-Host "$($used.Count) crates, $($texts.Count) licence texts: $full"
