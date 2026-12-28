# Runs the flight plans (tests\flights\<set>\<type>\*.txt) in the game and checks the
# mod's log against them. Local only: it needs the game, a Mod Engine and a
# save (tests\flights\README.md); CI runs only `cargo test`.
#
#   tools\systest.ps1                    the core set: about an hour
#   tools\systest.ps1 -Set extended      the other plans (-Set all: every plan)
#   tools\systest.ps1 -Type tours        the plans of these types, of both sets
#   tools\systest.ps1 -Plan F01,F03      plans whose names start with these, of both sets
#   tools\systest.ps1 -Status untried    the plans not proven yet, of both sets
#   tools\systest.ps1 -List              only lists the plans and how long they take: no
#                                        build, no game; goes with any of the above
#   tools\systest.ps1 -Coverage          the mod built with coverage instrumentation:
#                                        systest-results\<time>\coverage.txt (functions
#                                        and lines the plans ran, per source file)
#   tools\systest.ps1 -Libfpv 'videoNoise = false'
#                                        with these settings of libfpv (its settings.json;
#                                        the tests have a copy of the player's data folder)
#   tools\systest.ps1 -Live 140003       no plan: the game at that site of grace, taking
#                                        commands from tools\live.ps1
#   tools\systest.ps1 -Plan F44 -Film ..\ffmpeg\ffmpeg.exe
#                                        films what the plans' `film` lines ask for
#                                        (ffmpeg 8.1 or later, an NVIDIA card): .mp4 files
#                                        in the results, for tools\gif.ps1; -FilmWidth 800
#                                        -FilmRate 10 makes small ones, to look through
#   tools\systest.ps1 -ModEngine ..\ModEngine-2.1.0.0-win64
#                                        under Mod Engine 2 (tools\modengine.ps1)
#   tools\systest.ps1 -Save <file.sl2>
#                                        the plans that need a save of another state
#                                        (`;! save`), on that one: the game gets a copy,
#                                        the player's own save stays as it is; Mod
#                                        Engine 3 only
#
# It builds and deploys the mod with the debug-tools feature, starts the
# game with tools\launch.ps1 (through Mod Engine: offline, no Easy
# Anti-Cheat), gets past the title screen with held Enter presses,
# and hands the mod one plan at a time (autotest.txt). Plans with `;! ini`
# or `;! libfpv` lines run after the others, in a game session of their own
# per set of lines (the settings are put back afterwards). The game is stopped,
# by its process id, only once a session's last plan has ended and no flight
# is in progress; with -KeepGame the last session's game is left running.
# Results go to systest-results\<time>\ (summary.md and each plan's log lines).
param(
    [string[]]$Plan = @(),
    [ValidateSet('core', 'extended', 'all')][string]$Set,
    [ValidateSet('all', 'proven', 'untried')][string]$Status = 'all',
    [string[]]$Type = @(),
    [switch]$List,
    [switch]$Coverage,
    [string[]]$Libfpv = @(),
    [string]$Film,
    [int]$FilmRate = 60,
    [int]$FilmWidth,
    [int]$Live,
    [switch]$NoBuild,
    [switch]$KeepGame,
    [string]$Save,
    [string]$ModEngine
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
. (Join-Path $PSScriptRoot 'modengine.ps1')
# --- the plans --------------------------------------------------------------
function Read-Plan([System.IO.FileInfo]$file) {
    $p = [ordered]@{ Name = $file.BaseName; Path = $file.FullName; Title = ''; Type = $file.Directory.Name; Set = $file.Directory.Parent.Name; Status = 'untried'; Timeout = 180
        Save = ''; Expect = @(); Forbid = @(); SaveAt = @(); Ini = @(); Libfpv = @(); Start = $false; Seconds = 0; Minutes = 0 }
    if ($p.Set -notin 'core', 'extended' -or $p.Type -notin $types) { throw "$($file.FullName): not in core\<type> or extended\<type> (types: $($types -join ', '))" }
    $end = 0
    foreach ($line in Get-Content $file.FullName) {
        if ($line -match '^\s*(\d[\d.]*)\s+\w') { $end = [Math]::Max($end, [double]$Matches[1]) }
        if ($line -notmatch '^;!\s*(\w+)\s*(.*)$') { continue }
        $key = $Matches[1]; $value = $Matches[2].Trim()
        switch ($key) {
            'title' { $p.Title = $value }
            'status' { $p.Status = $value }
            'timeout' { $p.Timeout = [int]$value }
            'save' { $p.Save = $value }
            'minutes' { $p.Minutes = [double]$value }
            'expect' { $p.Expect += $value }
            'forbid' { $p.Forbid += $value }
            'request_save' { $p.SaveAt += [double]$value }
            'ini' { $p.Ini += ($value -replace '\s*=\s*', ' = ') }
            'libfpv' { $p.Libfpv += ($value -replace '\s*=\s*', ' = ') }
            default { throw "$($file.Name): unknown header ';! $key'" }
        }
    }
    # From one plan's start to the next: its script, the 25 s before the mod
    # takes the next one, and the runner's own waits.
    # (A flight in laps takes longer than its lines tell.)
    $p.Seconds = [Math]::Max($end + 31, 60 * $p.Minutes)
    # A plan that starts with a warp starts at a known place: the mod holds
    # the script until the character stands at the grace (and warps again
    # when the game lands it elsewhere), or says the warp failed.
    if (Select-String -Path $file.FullName -Pattern '^\s*[\d.]+\s+warp\s' -Quiet) {
        $p.Start = $true
        $p.Forbid += 'autotest: the warp to grace \d+ failed'
        $p.Timeout += 60
    }
    [pscustomobject]$p
}
# The types of plan, each a folder in core\ and extended\, in the order of
# tests\flights\README.md.
$types = @('basics', 'physics', 'world', 'dungeons', 'tours', 'game', 'soak', 'showcase')
$plans = Get-ChildItem (Join-Path $root 'tests\flights') -Filter 'F*.txt' -Recurse | Sort-Object Name | ForEach-Object { Read-Plan $_ }
$Plan = @($Plan | ForEach-Object { $_ -split ',' } | ForEach-Object { $_.Trim() } | Where-Object { $_ })
# Nothing chosen: the core set. Plans chosen another way come from both sets.
if (-not $Set) { $Set = if ($Plan.Count -or $Type.Count -or $Status -ne 'all') { 'all' } else { 'core' } }
if ($Set -ne 'all') { $plans = $plans | Where-Object Set -eq $Set }
if ($Plan.Count) { $plans = $plans | Where-Object { $n = $_.Name; @($Plan | Where-Object { $n.StartsWith($_) }).Count } }
if ($Status -ne 'all') { $plans = $plans | Where-Object Status -eq $Status }
# Plans that need a save of another state fly with -Save only, and only they.
$other = @($plans | Where-Object Save)
if ($Save) { $plans = $other } elseif (-not $List) {
    $plans = $plans | Where-Object { -not $_.Save }
    if ($other.Count) { Write-Output "left out (they need another save, -Save): $(($other | ForEach-Object Name) -join ', ')" }
}
$Type = @($Type | ForEach-Object { $_ -split ',' } | ForEach-Object { $_.Trim() } | Where-Object { $_ })
foreach ($t in $Type) { if ($t -notin $types) { throw "unknown type '$t' (one of: $($types -join ', '))" } }
if ($Type.Count) { $plans = $plans | Where-Object { $_.Type -in $Type } }
if ($Live) {
    # Not from a file: the character to the grace, then what live.ps1 sends.
    $plans = [pscustomobject]@{ Name = 'live'; Ini = @(); Libfpv = @(); Seconds = 60 }
}
$plans = @($plans)
if (-not $plans.Count) { throw 'no plans selected' }
# The game's start takes about a minute, that of each further session (a set
# of `;! ini` and `;! libfpv` lines) half a minute more than the next plan would.
$sessions = @($plans | Group-Object { ($_.Ini + @($_.Libfpv | ForEach-Object { "libfpv $_" })) -join "`n" } | Sort-Object { [bool]$_.Name }, Name)
$minutes = [Math]::Round((($plans | Measure-Object Seconds -Sum).Sum + 30 * ($sessions.Count + 1)) / 60)
if ($List) {
    $plans | Sort-Object Set, { $types.IndexOf($_.Type) }, Name | Format-Table Set, Type, Name, @{ n = 'Min'; e = { '{0:0.0}' -f ($_.Seconds / 60) } }, Status, Title -AutoSize | Out-String -Width 200
    Write-Output "$($plans.Count) plans, about $minutes min"
    return
}
Write-Output "plans ($($plans.Count), about $minutes min): $($plans.Name -join ', ')"

if (-not $ModEngine) { $ModEngine = $DefaultModEngine }
$ModEngine = (Resolve-Path $ModEngine).Path
$engine = Get-ModEngineVersion $ModEngine
$dir = Join-Path $ModEngine 'libfpv'
$log = Join-Path $dir 'libfpv_eldenring.log'

# --- build, deploy, start ---------------------------------------------------
if (Get-Process eldenring -ErrorAction SilentlyContinue) { throw 'eldenring.exe is already running: close it first' }
# Without Steam the game starts Steam's launcher and exits at once.
if (-not (Get-Process steam -ErrorAction SilentlyContinue)) { throw 'Steam is not running: start it first (the game exits at once without it)' }
if ($NoBuild) { & (Join-Path $PSScriptRoot 'deploy.ps1') -ModEngine $ModEngine -NoBuild -DebugTools -Coverage:$Coverage | Out-Null }
else { & (Join-Path $PSScriptRoot 'deploy.ps1') -ModEngine $ModEngine -DebugTools -Coverage:$Coverage | Out-Null }
if (-not (Select-String -Path (Join-Path $dir 'libfpv_eldenring.dll') -Pattern 'autotest.txt' -SimpleMatch -Quiet)) {
    throw 'the deployed DLL has no debug-tools (built without the feature?)'
}
Add-Type -Namespace SysTest -Name Win -MemberDefinition @'
[DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
[DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
[DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
[DllImport("user32.dll")] public static extern uint MapVirtualKeyW(uint code, uint type);
[DllImport("user32.dll")] public static extern void mouse_event(uint flags, int dx, int dy, int data, UIntPtr extra);
[DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
[DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
[DllImport("user32.dll")] public static extern IntPtr WindowFromPoint(POINT p);
[DllImport("user32.dll")] public static extern bool GetCursorPos(out POINT p);
[StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
[StructLayout(LayoutKind.Sequential)] public struct POINT { public int X, Y; }
'@
# The window to the front. Windows refuses it to a program in the background
# while another window is in use, but not right after a key press of its own:
# an unassigned key (0xE8), which no program acts on.
function Set-Front([IntPtr]$window) {
    for ($i = 0; $i -lt 10 -and [SysTest.Win]::GetForegroundWindow() -ne $window; $i++) {
        [SysTest.Win]::keybd_event(0xE8, 0, 0, [UIntPtr]::Zero)
        [SysTest.Win]::keybd_event(0xE8, 0, 2, [UIntPtr]::Zero)
        [SysTest.Win]::SetForegroundWindow($window) | Out-Null
        Start-Sleep -Milliseconds 100
    }
    if ([SysTest.Win]::GetForegroundWindow() -ne $window) { Write-Host '  the game window did not come to the front: this key goes elsewhere' }
}
function Send-HeldKey([IntPtr]$window, [byte]$vk, [byte]$scan, [int]$holdMs = 200, [uint32]$flags = 0) {
    # The game takes a key only when it is held about 0.15 s.
    Set-Front $window
    Start-Sleep -Milliseconds 100
    [SysTest.Win]::keybd_event($vk, $scan, $flags, [UIntPtr]::Zero)
    Start-Sleep -Milliseconds $holdMs
    [SysTest.Win]::keybd_event($vk, $scan, $flags -bor 2, [UIntPtr]::Zero)
}
# A plan's `press <key> <hold>` (the mod logs "autotest: press F9 0.20"):
# F1-F12, A-Z, 0-9, ESC, ENTER, SPACE, TAB, UP, DOWN, LEFT, RIGHT; LCLICK
# (the left button, held, 40 px inside the window's bottom left corner:
# away from libfpv's overlay windows) and
# WHEEL (one notch down); LOOK (the mouse moved to the right for that long).
function Send-PlanKey([IntPtr]$window, [string]$name, [double]$hold) {
    if ($name -eq 'LOOK') {
        Set-Front $window
        for ($i = 0; $i -lt $hold * 50; $i++) { [SysTest.Win]::mouse_event(0x0001, 10, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 20 }
        return
    }
    if ($name -eq 'LCLICK' -or $name -eq 'WHEEL') {
        Set-Front $window
        $r = New-Object SysTest.Win+RECT
        [SysTest.Win]::GetWindowRect($window, [ref]$r) | Out-Null
        [SysTest.Win]::SetCursorPos($r.Left + 40, $r.Bottom - 40) | Out-Null
        Start-Sleep -Milliseconds 100
        # Something else under the cursor would get the click.
        $at = New-Object SysTest.Win+POINT
        [SysTest.Win]::GetCursorPos([ref]$at) | Out-Null
        if ([SysTest.Win]::WindowFromPoint($at) -ne $window) { Write-Host "  not the game's window under the cursor at $($at.X), $($at.Y): this $name goes elsewhere" }
        if ($name -eq 'WHEEL') { [SysTest.Win]::mouse_event(0x0800, 0, 0, -120, [UIntPtr]::Zero); return }
        [SysTest.Win]::mouse_event(0x0002, 0, 0, 0, [UIntPtr]::Zero)
        Start-Sleep -Milliseconds ([int]($hold * 1000))
        [SysTest.Win]::mouse_event(0x0004, 0, 0, 0, [UIntPtr]::Zero)
        return
    }
    $named = @{ ESC = 0x1B; ENTER = 0x0D; SPACE = 0x20; TAB = 0x09; LEFT = 0x25; UP = 0x26; RIGHT = 0x27; DOWN = 0x28 }
    if ($named.ContainsKey($name)) { $vk = $named[$name] }
    elseif ($name -match '^F([1-9]|1[0-2])$') { $vk = 0x6F + [int]$Matches[1] }
    elseif ($name -match '^[A-Z0-9]$') { $vk = [int][char]$name }
    else { Write-Output "  press: unknown key '$name'"; return }
    $flags = if ($vk -ge 0x25 -and $vk -le 0x28) { 1 } else { 0 }   # arrows: extended keys
    $scan = [SysTest.Win]::MapVirtualKeyW($vk, 0)
    Send-HeldKey $window $vk $scan ([int]($hold * 1000)) $flags
}

function Get-LogLines {
    if (-not (Test-Path $log)) { return @() }
    # The mod keeps the log open: read it shared.
    $fs = [System.IO.File]::Open($log, 'Open', 'Read', 'ReadWrite')
    try { $text = (New-Object System.IO.StreamReader($fs)).ReadToEnd() } finally { $fs.Dispose() }
    $text = $text.TrimEnd("`r", "`n")
    if (-not $text) { return @() }
    @($text -split "`r?`n")
}
function Test-Alive { $script:game -and -not $script:game.HasExited }
# Case-sensitive throughout: "LAUNCH" is not "launch in m60...".
function Count-Lines($lines, [string]$pattern) { @($lines | Where-Object { $_ -cmatch $pattern }).Count }

# Another save than the player's (-Save): a copy in the game's save folder under
# a name of its own, which Mod Engine 3 gives the game for ER0000.sl2; a new one
# for each session, deleted at the end. It must be of the player's Steam account.
$saveName = 'libfpv-test.sl2'
function Remove-OtherSave {
    if (-not $Save -or (Test-Alive)) { return }
    foreach ($f in $saveName, "$saveName.bak") { Remove-Item (Join-Path $saveFolder $f) -ErrorAction SilentlyContinue }
}
if ($Save) {
    $Save = (Resolve-Path $Save).Path
    $folders = @(Get-ChildItem (Join-Path $env:APPDATA 'EldenRing\*\ER0000.sl2') | ForEach-Object { $_.Directory.FullName })
    if ($folders.Count -ne 1) { throw "-Save: $($folders.Count) accounts have a save in the game's save folder; one is needed" }
    $saveFolder = $folders[0]
}

# Starts the game and gets past the title screen.
function Start-Game {
    # No script at the start: the mod counts the title screen as in game, so
    # the first plan is handed over only once the character stands in a map.
    # The previous session's log goes too: the checks below must read this
    # session's (the mod writes a new one a few seconds after the game starts).
    foreach ($f in 'autotest.txt', 'autotest.started', 'live.txt', 'live.json', 'save.request', 'coverage.request', 'libfpv_eldenring.profraw', 'libfpv_eldenring.log') { Remove-Item (Join-Path $dir $f) -ErrorAction SilentlyContinue }
    if ($Save) { Remove-OtherSave; Copy-Item $Save (Join-Path $saveFolder $saveName) }
    $launchOut = & (Join-Path $PSScriptRoot 'launch.ps1') -ModEngine $ModEngine -SaveFile $(if ($Save) { $saveName })
    $script:gamePid = [int](($launchOut | Select-String 'pid (\d+)').Matches[0].Groups[1].Value)
    Write-Output "game started: pid $script:gamePid"
    $script:game = Get-Process -Id $script:gamePid
    # Title screen: Enter on the two offline notices, then on CONTINUE, until
    # the character stands on a map's collision (the log's "hit" lines; on the
    # title screen it stands on none).
    $inMap = '\] hit 0x[0-9a-f]+ -> 0x[0-9a-f]+ \((Hit|HitGeom) \d+ in m'
    $deadline = (Get-Date).AddMinutes(4)
    while (-not (Count-Lines (Get-LogLines) $inMap)) {
        if (-not (Test-Alive)) { throw 'the game exited before getting in game' }
        if ((Get-Date) -gt $deadline) { throw 'not in game after 4 minutes (title screen?)' }
        $script:game.Refresh()
        if ($script:game.MainWindowHandle -ne [IntPtr]::Zero -and (Count-Lines (Get-LogLines) 'render: ready')) {
            Send-HeldKey $script:game.MainWindowHandle 0x0D 0x1C
        }
        Start-Sleep -Seconds 3
    }
    Write-Output 'in game'
    Start-Sleep -Seconds 5
}

# Stops the game (coverage counters written first); false when a flight is
# still in progress (the game is left running, never stopped mid-flight).
function Stop-Game([int]$session, [bool]$last) {
    if ($Coverage -and (Test-Alive)) {
        $before = (Get-LogLines).Count
        Set-Content (Join-Path $dir 'coverage.request') '' -Encoding ascii
        $deadline = (Get-Date).AddSeconds(30)
        while ((Test-Alive) -and (Get-Date) -lt $deadline -and -not (Count-Lines (Get-LogLines | Select-Object -Skip $before) 'coverage: counters written')) {
            Start-Sleep -Milliseconds 500
        }
    }
    $lines = Get-LogLines
    $flying = (Count-Lines $lines '\] LAUNCH') - (Count-Lines $lines '\] FLIGHT ENDED')
    $stopped = $true
    if ((Test-Alive) -and $flying -gt 0) {
        Write-Host "a flight is still in progress: the game (pid $script:gamePid) is left running; land with F9, then close it"
        $stopped = $false
    } elseif ((Test-Alive) -and -not ($KeepGame -and $last)) {
        Stop-Process -Id $script:gamePid
        # Gone before returning: the next session (or a run started right
        # after this one) checks that no game is running.
        if (-not $script:game.WaitForExit(30000)) { Write-Host "the game (pid $script:gamePid) had not exited 30 s after the stop" }
        Write-Host "game stopped (pid $script:gamePid)"
    }
    # Each session's counters, merged at the end.
    $raw = Join-Path $dir 'libfpv_eldenring.profraw'
    if ($Coverage -and (Test-Path $raw)) { Move-Item $raw (Join-Path $out "coverage-$session.profraw") -Force }
    Remove-Item (Join-Path $dir 'coverage.request') -ErrorAction SilentlyContinue
    $stopped
}

# The folder's own ini, put back after the sessions with `;! ini` lines.
$ini = Join-Path $dir 'libfpv_eldenring.ini'
$iniOwn = if (Test-Path $ini) { @(Get-Content $ini) } else { $null }
function Set-SessionIni([string[]]$set) {
    if (-not $set.Count) {
        if ($null -eq $iniOwn) { Remove-Item $ini -ErrorAction SilentlyContinue } else { $iniOwn | Set-Content $ini -Encoding ascii }
        return
    }
    # The folder's lines, those the plan sets replaced.
    $keys = $set | ForEach-Object { ($_ -split '=')[0].Trim() }
    $keep = @($iniOwn | Where-Object { $_ -and $keys -notcontains ($_ -split '=')[0].Trim() })
    ($keep + $set) | Set-Content $ini -Encoding ascii
}

# libfpv's data for the tests (LIBFPV_DATA_DIR, which the game inherits): a
# copy of the player's settings, quads and radio, so that nothing the tests do
# changes theirs: settings set in F8, recordings (libfpv deletes the oldest
# past a size limit), "Time on sticks".
$data = Join-Path $env:TEMP 'erfpv-libfpv-data'
$dataOwn = Join-Path $env:APPDATA 'libfpv'
if (Test-Path $data) { Remove-Item $data -Recurse -Force }
New-Item -ItemType Directory -Force $data | Out-Null
Get-ChildItem $dataOwn -ErrorAction SilentlyContinue | Where-Object Name -notin 'recordings', 'time_on_sticks.json' |
    Copy-Item -Destination $data -Recurse
$env:LIBFPV_DATA_DIR = $data
$settings = Join-Path $data 'settings.json'
$settingsOwn = if (Test-Path $settings) { [System.IO.File]::ReadAllText($settings) } else { $null }
# The settings of a session: the player's, with those it sets.
function Set-SessionLibfpv([string[]]$set) {
    if ($null -eq $settingsOwn) { if ($set.Count) { throw "no $dataOwn\settings.json yet: start the game with the mod once" }; return }
    $text = $settingsOwn
    foreach ($line in $set) {
        $key, $value = $line -split '\s*=\s*', 2
        $at = '("' + [regex]::Escape($key) + '"\s*:\s*)[^,\r\n}]+'
        if ($text -cnotmatch $at) { throw "libfpv's settings have no '$key'" }
        $text = $text -creplace $at, ('${1}' + $value)
    }
    try { $text | ConvertFrom-Json | Out-Null } catch { throw "libfpv's settings would be broken by: $($set -join ', ')" }
    [System.IO.File]::WriteAllText($settings, $text)
}
function Remove-TestData {
    Remove-Item Env:LIBFPV_DATA_DIR -ErrorAction SilentlyContinue
    # (A game that was kept open still uses it.)
    if (-not (Test-Alive)) { Remove-Item $data -Recurse -Force -ErrorAction SilentlyContinue }
}

# Filming (`film <name>` in a plan, `film` alone to stop): the game's window
# alone, as it is on the screen, at 60 frames a second.
$script:filming = $null
function Stop-Film {
    if (-not $script:filming) { return }
    try { $script:filming.StandardInput.Write('q'); $script:filming.StandardInput.Flush() } catch {}
    if (-not $script:filming.WaitForExit(15000)) { Write-Host "  ffmpeg (pid $($script:filming.Id)) is still writing" }
    $script:filming = $null
}
function Start-Film([string]$name) {
    Stop-Film
    $to = Join-Path $out "$name.mp4"
    $i = New-Object System.Diagnostics.ProcessStartInfo (Resolve-Path $Film).Path
    # In pieces that are whole by themselves: ffmpeg sometimes crashes in
    # Windows' capture as it stops, and a plain .mp4 is lost then.
    $small = if ($FilmWidth) { ",hwdownload,format=bgra,fps=$FilmRate,scale=${FilmWidth}:-2,format=yuv420p" } else { '' }
    $i.Arguments = '-y -hide_banner -loglevel error -filter_complex "gfxcapture=window_exe=(?i)^eldenring\.exe$:capture_cursor=0:max_framerate=' + "$FilmRate$small`" " +
        "-c:v h264_nvenc -preset p5 -cq $(if ($FilmWidth) { 26 } else { 18 }) -b:v 0 -g 60 -movflags +frag_keyframe+empty_moov+default_base_moof -t 600 `"$to`""
    $i.UseShellExecute = $false
    $i.CreateNoWindow = $true
    $i.RedirectStandardInput = $true
    $script:filming = [System.Diagnostics.Process]::Start($i)
    Write-Output "  filming: $to"
}

# --- the plans: one game session per set of `;! ini` and `;! libfpv` lines ---
$results = @()
$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$out = Join-Path $root "systest-results\$stamp"
New-Item -ItemType Directory -Force $out | Out-Null
$script:game = $null
$session = 0
try {
foreach ($group in $sessions) {
    $session++
    Set-SessionIni @($group.Group[0].Ini)
    Set-SessionLibfpv @($Libfpv + $group.Group[0].Libfpv)
    if ($group.Name) { Write-Output "session ${session}: $($group.Name -replace "`n", ', ')" }
    Start-Game
    if ($Live) {
        "2 warp $Live`n24 live" | Set-Content (Join-Path $dir 'autotest.txt') -Encoding ascii
        while ((Test-Alive) -and -not (Test-Path (Join-Path $dir 'live.json'))) { Start-Sleep -Milliseconds 500 }
        Write-Output "live at grace ${Live}: tools\live.ps1 launch (the game, pid $script:gamePid, stays open)"
        Remove-Item $out
        return
    }
    foreach ($p in $group.Group) {
    Copy-Item $p.Path (Join-Path $dir 'autotest.txt')
    Write-Output "$($p.Name): $($p.Title)"
    $before = (Get-LogLines).Count
    $notes = @()
    # Loaded: the mod renames autotest.txt when it reads it.
    $deadline = (Get-Date).AddSeconds(90)
    while (Test-Path (Join-Path $dir 'autotest.txt')) {
        if (-not (Test-Alive) -or (Get-Date) -gt $deadline) { break }
        Start-Sleep -Milliseconds 500
    }
    $loadedAt = Get-Date
    $saves = [System.Collections.ArrayList]@($p.SaveAt | Sort-Object)
    $deadline = $loadedAt.AddSeconds($p.Timeout)
    $finished = $false
    $pressed = 0
    $filmed = 0
    while ((Test-Alive) -and (Get-Date) -lt $deadline) {
        $lines = Get-LogLines | Select-Object -Skip $before
        # Key presses the plan asks for, each once, in order.
        $presses = @($lines | Where-Object { $_ -cmatch 'autotest: press \S+ [\d.]+$' })
        for ($k = $pressed; $k -lt $presses.Count; $k++) {
            if ($presses[$k] -cmatch 'autotest: press (\S+) ([\d.]+)$') {
                $game.Refresh()
                Send-PlanKey $game.MainWindowHandle $Matches[1] ([double]$Matches[2])
            }
        }
        $pressed = $presses.Count
        $films = @($lines | Where-Object { $_ -cmatch 'autotest: film \S+$' })
        for ($k = $filmed; $Film -and $k -lt $films.Count; $k++) {
            $name = ($films[$k] -split ' ')[-1]
            if ($name -eq '-') { Stop-Film } else { Start-Film "$($p.Name)-$name" }
        }
        $filmed = $films.Count
        if ($saves.Count -and ((Get-Date) - $loadedAt).TotalSeconds -ge $saves[0]) {
            Set-Content (Join-Path $dir 'save.request') '' -Encoding ascii
            $saves.RemoveAt(0)
        }
        $finished = (Count-Lines $lines 'autotest: script finished') -gt 0
        $flying = (Count-Lines $lines '\] LAUNCH') - (Count-Lines $lines '\] FLIGHT ENDED')
        if ($finished -and $flying -le 0) { break }
        Start-Sleep -Seconds 1
    }
    Stop-Film
    # The cleanup ends a flight the script left 20 s after its last line.
    # What follows a landing (the player's block, the region) comes some
    # tenths of a second after FLIGHT ENDED: let it reach the log.
    if (Test-Alive) { Start-Sleep -Seconds 3 }
    $lines = @(Get-LogLines | Select-Object -Skip $before)
    $lines | Set-Content (Join-Path $out "$($p.Name).log") -Encoding utf8

    $fail = @()
    if (-not (Test-Alive)) { $fail += 'the game exited' }
    if (-not $finished) { $fail += "the script didn't finish in $($p.Timeout) s" }
    if (-not (Count-Lines $lines 'autotest: \d+ commands loaded')) { $fail += 'the script was not loaded' }
    if ($p.Start -and -not (Count-Lines $lines 'autotest: at the start: grace')) { $fail += 'never at the start (the warp)' }
    if (Count-Lines $lines 'autotest: cleanup timeout') { $notes += 'the cleanup ended a flight the script left' }
    $at = 0
    foreach ($e in $p.Expect) {
        $hit = -1
        for ($k = $at; $k -lt $lines.Count; $k++) { if ($lines[$k] -cmatch $e) { $hit = $k; break } }
        if ($hit -lt 0) { $fail += "expected (in order): $e" } else { $at = $hit + 1 }
    }
    foreach ($f in $p.Forbid + @('panicked', 'PANIC:', "autotest line \d+: can't read")) {
        $bad = @($lines | Where-Object { $_ -cmatch $f })
        if ($bad.Count) { $fail += "forbidden: $f ($($bad.Count)x, first: $($bad[0].Substring([Math]::Min(31, $bad[0].Length))))" }
    }
    $launches = Count-Lines $lines '\] LAUNCH'
    $ended = Count-Lines $lines '\] FLIGHT ENDED'
    if ($launches -ne $ended) { $fail += "$launches launches, $ended flights ended" }
    $hudOff = Count-Lines $lines 'HUD option \S+ -> Off for the flight'
    $hudBack = Count-Lines $lines 'HUD option restored'
    if ($hudOff -ne $hudBack) { $fail += "HUD turned off $hudOff times, restored $hudBack times" }
    if ($launches -and -not $hudOff) { $notes += 'HUD already off at launch' }
    $ok = -not $fail.Count
    Write-Output ("  {0}{1}" -f $(if ($ok) { 'PASS' } else { 'FAIL' }), $(if ($fail.Count) { ': ' + ($fail -join '; ') } else { '' }))
    $results += [pscustomobject]@{ Plan = $p.Name; Type = $p.Type; Set = $p.Set; Status = $p.Status; Result = $(if ($ok) { 'PASS' } else { 'FAIL' }); Why = ($fail + $notes) -join '; ' }
    # Coverage: the counters so far after every plan (a plan that ends the
    # game loses only its own).
    if ($Coverage -and (Test-Alive)) { Set-Content (Join-Path $dir 'coverage.request') '' -Encoding ascii }
    if (-not (Test-Alive)) { break }
    }
    if (-not (Stop-Game $session ($session -eq $sessions.Count))) { break }
}
} finally {
    Stop-Film
    Set-SessionIni @()
    Remove-TestData
    Remove-OtherSave
}

# --- the summary -------------------------------------------------------------
$summary = @("# System test run $stamp (Mod Engine $engine)", '', "Commit: $(git -C $root rev-parse --short HEAD) $(if (git -C $root status --porcelain) { '(with local changes)' })", '')
foreach ($t in $types) {
    $of = @($results | Where-Object Type -eq $t)
    if (-not $of.Count) { continue }
    $summary += @("## $t ($(@($of | Where-Object Result -eq 'PASS').Count) of $($of.Count) pass)", '', '| Plan | Set | Status | Result | Notes |', '|---|---|---|---|---|')
    $summary += $of | ForEach-Object { "| $($_.Plan) | $($_.Set) | $($_.Status) | $($_.Result) | $($_.Why -replace '\|', '\|') |" }
    $summary += ''
}

# Coverage: the counters merged and reported against the instrumented DLL.
if ($Coverage) {
    $raw = @(Get-ChildItem $out -Filter 'coverage-*.profraw' | ForEach-Object FullName)
    if ($raw.Count) {
        $bin = Join-Path (rustc --print sysroot) 'lib\rustlib\x86_64-pc-windows-msvc\bin'
        $data = Join-Path $out 'coverage.profdata'
        $dll = Join-Path $root 'target\coverage\release\libfpv_eldenring.dll'
        & (Join-Path $bin 'llvm-profdata.exe') merge -sparse @raw -o $data
        Remove-Item $raw
        Copy-Item $dll $out
        # Only the mod's own sources (not the crates it uses).
        $report = & (Join-Path $bin 'llvm-cov.exe') report --instr-profile $data (Join-Path $out 'libfpv_eldenring.dll') --ignore-filename-regex '(\\\.cargo\\|\\rustc\\|/rustc/|\\library\\)'
        $report | Set-Content (Join-Path $out 'coverage.txt') -Encoding utf8
        $total = @($report | Where-Object { $_ -match '^TOTAL' })
        $summary += @('## Coverage', '', 'Of the mod (debug-tools build) in these plans: `coverage.txt` (per file, columns as llvm-cov report:', 'regions, functions, lines). `coverage.profdata` and the DLL are kept for `llvm-cov show`.', '', '```text', $total, '```')
        Write-Output "coverage: $($total -join ' ')"
    } else { Write-Output 'coverage: no counters were written (no libfpv_eldenring.profraw)' }
}
$summary | Set-Content (Join-Path $out 'summary.md') -Encoding utf8
$results | Format-Table -AutoSize -Wrap
Write-Output "results: $out"
if (@($results | Where-Object Result -ne 'PASS').Count) { exit 1 }
