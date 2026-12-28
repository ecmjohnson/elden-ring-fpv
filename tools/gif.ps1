# Makes a .gif for the README from a film of a flight (tools\systest.ps1 -Film).
#
#   tools\gif.ps1 F44.mp4 docs\img\mausoleum.gif -Start 3.5 -Seconds 9 `
#       -Ffmpeg ..\ffmpeg\ffmpeg.exe -Gifski ..\gifski\gifski.exe
#
# -Gamma 1.3 brightens a dark place. -Crop 4:3 (the default) keeps the
# picture of an analog feed, without the black bars beside it; -Crop '' keeps
# all of the window.
# While the file is over -MaxMB it is made again with a lower quality, then
# smaller. (Blending the film's frames in between, as motion blur, only makes
# double edges at a drone's speed.)
param(
    [Parameter(Mandatory)][string]$Film,
    [Parameter(Mandatory)][string]$Out,
    [double]$Start = 0,
    [double]$Seconds = 10,
    [int]$Width = 400,
    [string]$Crop = '4:3',
    [int]$Fps = 20,
    [double]$Gamma = 1,
    [double]$MaxMB = 9.5,
    [Parameter(Mandatory)][string]$Ffmpeg,
    [Parameter(Mandatory)][string]$Gifski
)
$ErrorActionPreference = 'Stop'
$frames = Join-Path ([System.IO.Path]::GetTempPath()) "gif-$PID.y4m"
$inv = [System.Globalization.CultureInfo]::InvariantCulture
$light = if ($Gamma -ne 1) { "eq=gamma=$($Gamma.ToString($inv))," } else { '' }
$cut = if ($Crop) { $a, $b = $Crop -split ':'; "crop=ih*$a/${b}:ih," } else { '' }
try {
    foreach ($try in @(@(90, 1), @(80, 1), @(70, 1), @(60, 1), @(70, 0.85), @(60, 0.75))) {
        $w = [int]($Width * $try[1] / 2) * 2
        & $Ffmpeg -y -hide_banner -loglevel error -ss $Start.ToString($inv) -t $Seconds.ToString($inv) -i $Film -an `
            -vf "${cut}${light}fps=$Fps,scale=${w}:-2:flags=lanczos,format=yuv444p" -strict -1 $frames
        if ($LASTEXITCODE) { throw "ffmpeg failed ($LASTEXITCODE)" }
        & $Gifski --quiet --fps $Fps --width $w --quality $try[0] --output $Out $frames
        if ($LASTEXITCODE) { throw "gifski failed ($LASTEXITCODE)" }
        $mb = (Get-Item $Out).Length / 1MB
        Write-Output ("{0}: {1:0.0} MB, {2} px wide, quality {3}" -f $Out, $mb, $w, $try[0])
        if ($mb -le $MaxMB) { return }
    }
    throw "still over $MaxMB MB: make it shorter (-Seconds) or smaller (-Width)"
} finally {
    Remove-Item $frames -ErrorAction SilentlyContinue
}
