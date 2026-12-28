# Dot-sourced by the tools that need a Mod Engine folder. Either works:
#   Mod Engine 3   the folder with bin\me3.exe (the portable release's, or
#                  the installer's: %LOCALAPPDATA%\Programs\garyttierney\me3)
#   Mod Engine 2   the folder with launchmod_eldenring.bat
# The mod goes into its libfpv\ folder. Mod Engine 3 loads it from a profile
# next to that folder, Mod Engine 2 from config_eldenring.toml.

# The folder used without -ModEngine: Mod Engine 3, next to the repository.
$DefaultModEngine = Join-Path (Split-Path -Parent (Split-Path -Parent $PSScriptRoot)) 'me3-windows-amd64'
# The mod's own profile for Mod Engine 3 (res\, and the release archive).
$ProfileName = 'elden-ring-fpv.me3'

# 3 or 2: the Mod Engine in $folder.
function Get-ModEngineVersion([string]$folder) {
    if (Test-Path (Join-Path $folder 'launchmod_eldenring.bat')) { return 2 }
    if (Test-Path (Join-Path $folder 'bin\me3.exe')) { return 3 }
    throw "no Mod Engine in ${folder}: neither bin\me3.exe (Mod Engine 3) nor launchmod_eldenring.bat (Mod Engine 2)"
}

# Mod Engine 3 keeps the game offline unless its profile says otherwise.
function Assert-OfflineProfile([string]$file) {
    if (-not (Test-Path $file)) { throw "no profile $file (run tools\deploy.ps1 first)" }
    if (Select-String -Path $file -Pattern '^\s*start_online\s*=\s*true' -Quiet) {
        throw "$file sets start_online = true: this mod is for offline play only"
    }
}
