# Flies the drone by hand in the running game (debug-tools builds): sends test
# commands (docs\TESTING.md, "Live") and shows where the drone is.
#   tools\systest.ps1 -Live 140003          starts the game at a site of grace, live
#   tools\live.ps1 launch                   one command, or several:
#   tools\live.ps1 'move 12 0 2', '3 face 90'    (a number first: seconds from now)
#   tools\live.ps1 'go 8980 408 11560 8' -Wait 20   waits for the path's end
#   tools\live.ps1 -Look shot.jpg -Ffmpeg ..\ffmpeg\ffmpeg.exe   what the screen shows
# Without a command it only says where the drone is.
param(
    [Parameter(Position = 0)][string[]]$Send = @(),
    [double]$Wait = 0,
    [string]$Look,
    [string]$Ffmpeg = $env:FFMPEG,
    [int]$Width = 960,
    [string]$ModEngine
)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'modengine.ps1')
if (-not $ModEngine) { $ModEngine = $DefaultModEngine }
$dir = Join-Path (Resolve-Path $ModEngine).Path 'libfpv'
$state = Join-Path $dir 'live.json'
if (-not (Get-Process eldenring -ErrorAction SilentlyContinue)) { throw 'the game is not running (tools\systest.ps1 -Live <grace>)' }
function Read-State {
    for ($i = 0; $i -lt 20; $i++) {
        try { return Get-Content $state -Raw | ConvertFrom-Json } catch { Start-Sleep -Milliseconds 50 }
    }
    throw "no $state`: is the game live?"
}
if ($Send.Count) {
    $lines = $Send | ForEach-Object { if ($_ -match '^\s*[\d.]+\s+[a-z]') { $_ } else { "0 $_" } }
    $tmp = Join-Path $dir 'live.tmp.txt'
    $lines | Set-Content $tmp -Encoding ascii
    Move-Item $tmp (Join-Path $dir 'live.txt') -Force
    $sent = (Read-State).time
    # (The mod looks for it ten times a second and tells four times.)
    while ((Read-State).time -lt $sent + 0.6) { Start-Sleep -Milliseconds 100 }
}
$deadline = (Get-Date).AddSeconds($Wait)
while ((Get-Date) -lt $deadline -and (Read-State).on_path) { Start-Sleep -Milliseconds 200 }
if ($Look) {
    if (-not $Ffmpeg) { throw '-Look needs -Ffmpeg <path of ffmpeg.exe>' }
    & $Ffmpeg -y -hide_banner -loglevel error -filter_complex "gfxcapture=window_exe=(?i)^eldenring\.exe`$:capture_cursor=0,hwdownload,format=bgra,scale=${Width}:-2" -frames:v 1 -update 1 $Look
}
Read-State | ConvertTo-Json -Compress
