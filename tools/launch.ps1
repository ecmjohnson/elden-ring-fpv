# Starts Elden Ring the only allowed way: through a Mod Engine
# (tools\modengine.ps1), which starts the game itself with the mods, offline
# and without Easy Anti-Cheat. Prints the game's process id once it is up.
#   Mod Engine 3   me3 launch with the mod's profile (elden-ring-fpv.me3),
#                  refused if the profile asks to play online
#                  -SaveFile <name>: the game uses that file in its save folder
#                  instead of ER0000.sl2 (Mod Engine 3 only)
#   Mod Engine 2   its launchmod_eldenring.bat, from its own folder (it uses
#                  relative paths)
param(
    [string]$ModEngine,
    [string]$SaveFile,
    [int]$TimeoutSeconds = 120
)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'modengine.ps1')
if (-not $ModEngine) { $ModEngine = $DefaultModEngine }
$ModEngine = (Resolve-Path $ModEngine).Path
$running = Get-Process eldenring -ErrorAction SilentlyContinue
if ($running) { throw "eldenring.exe is already running (pid $($running.Id))" }
if ((Get-ModEngineVersion $ModEngine) -eq 3) {
    $profile3 = Join-Path $ModEngine $ProfileName
    Assert-OfflineProfile $profile3
    $me3Args = @('launch', '-p', "`"$profile3`"")
    if ($SaveFile) { $me3Args += '--savefile', "`"$SaveFile`"" }
    # Mod Engine 3 0.14.0 doesn't make its own cache folder (0.13.0 did), and
    # without it the game crashes a few seconds in, on a black screen.
    $cache = Join-Path $env:LOCALAPPDATA 'garyttierney\me3\cache'
    if (-not (Test-Path $cache)) { New-Item -ItemType Directory $cache | Out-Null }
    Start-Process -FilePath (Join-Path $ModEngine 'bin\me3.exe') -ArgumentList $me3Args -WorkingDirectory $ModEngine
} elseif ($SaveFile) {
    throw 'another save file: Mod Engine 3 only (Mod Engine 2 knows no other than ER0000.sl2)'
} else {
    Start-Process -FilePath (Join-Path $ModEngine 'launchmod_eldenring.bat') -WorkingDirectory $ModEngine
}
$deadline = (Get-Date).AddSeconds($TimeoutSeconds)
while ((Get-Date) -lt $deadline) {
    $p = Get-Process eldenring -ErrorAction SilentlyContinue
    if ($p) { Write-Output "eldenring.exe pid $($p.Id)"; exit 0 }
    Start-Sleep -Milliseconds 500
}
throw 'eldenring.exe did not start'
