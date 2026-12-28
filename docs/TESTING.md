# Testing

Two kinds of tests:

- **Unit tests**: `cargo test --release`, no game needed; CI runs them
  (below). They cover the code built into the shipped DLL.
- **System tests**: the flight plans in `tests\flights\`, scripted
  flights in the game checked against the log, run with
  `tools\systest.ps1` on a PC with the game and the test save (below).
  Local only.

## The `debug-tools` feature

Test scripts (`autotest.txt`), the test commands and switches below, the
map and parameter dumps, the hardware watchpoint (`src\watch.rs`), the
watch on the game's heap (`src\heap.rs`), the count of what is held in
memory (`src\memory.rs`), door learning
(`libfpv_eldenring_legacy.txt`), `save.request` and the `probe` diagnostics
are built only with the `debug-tools` cargo feature (`src\flight\debug.rs`
holds the flight's part). The shipped DLL is built without it;
`tools\package.ps1` refuses a DLL built with it.

```powershell
cargo build --release --features debug-tools
tools\deploy.ps1 -DebugTools
```

`probe`: debug builds log the character, the game's camera (axes, FOV,
clip planes) and a sweep of nine rays around the character every 2 s, for
the first 16 s of a game session; with `probe = 1` in
`libfpv_eldenring.ini`, all the time. It was used to work out the game's
coordinate frame and camera.

`collision_view = xray` (or `solid`) in `libfpv_eldenring.ini` starts the
game with libfpv's collision view on (F8 > Camera & sound > Show
collision): debug builds set `LIBFPV_COLLISION_VIEW` at boot, before
libfpv makes its overlay. A plan sets it with `;! ini collision_view =
xray` (F34).

Code behind `debug-tools` needs no unit tests.

## Unit tests

```powershell
cargo test --release                          # the shipped code
cargo test --release --features debug-tools   # and the few debug-only tests
cargo test --release legacy                   # tests whose names contain "legacy"
```

- **Framework**: Rust's built-in test harness (libtest), no extra crates.
  Each source file has its tests at the end, in `#[cfg(test)] mod tests`.
  `cargo test` builds the crate as a test executable on the same target
  as the DLL (x86_64-pc-windows-msvc), so the Windows APIs work (the
  shader tests compile the HLSL with D3DCompile, the MSB tests read
  memory through ReadProcessMemory).
- **No game, no libfpv** (`src\testing.rs`):
  - **A fake game**: every game singleton is read through
    `game::instance::<T>()`, which under `cfg(test)` gives the test's
    fake (`testing::fake::<T>()`). `FakeGame` makes them: zeroed
    structures linked as the game links them (`FakeGame::in_game(feet, hp)`:
    the player, its modules, the camera, the game's managers;
    `set_loaded` for the loaded maps, `set_lit` for event flags, `set_hit`
    for the collision under the character). The game's containers
    (`DLMap`) are real ones on a fake `DLAllocator`; params are files in
    the game's layout (`set_param`), map data its MSBs (`set_msbs`), and
    `without::<T>()` takes a manager away.
  - Rays (`cast_ray`, `cast_ray_with_normal`) hit a fake world of planes
    the test sets with `testing::set_world` (per thread).
  - `fpv::Api::stub()` is libfpv with every function a no-op returning
    zero; `testing::recording_api()` also records `fpv_drone_push` and
    `fpv_drone_damage_props`; `testing::sim_api()` is a drone that moves
    with its velocity, with key presses (`testing::press`) and overlay
    buttons (`testing::overlay_action`) queued by the test;
    `testing::sim_api_with` changes some of its functions (a libfpv that
    fails or answers late). `config::tests::with(ini, ...)` runs with these
    lines in the ini.
  - Under `cfg(test)` the mod's clock is the test's (`log::set_clock`) and
    the log lines are kept per thread (`log::take_lines`): flight tests
    run the game's tasks frame by frame (`flight::tests::in_game`) and
    read the log as the system tests do.
  - `testing::frame_at(pos)`: a drone frame at rest.
  - `testing::temp_dir(test)`: an empty folder for one test, under
    `%TEMP%\elden-ring-fpv-tests` (a run deletes those older than an hour).
  - The Havok ray steps (`game::hknp`) run against a fake image of the
    game's program (`testing::GAME_IMAGE`, per thread); without one the
    fake world answers.
  - `testing::MeshShape` is a collision mesh in the game's memory layout,
    `testing::set_havok` the fake game's body array (per thread), and
    `testing::objects` the surface objects the recording libfpv has. No
    worker thread runs under `cfg(test)`: `mesh::pump` does its jobs.
  - Global state (the world offset, `shared.rs`, the ray guard, the
    input-block flags, the fake game): tests that read or change it hold
    `testing::globals()`, so tests still run in parallel; let go, it puts
    that state back.
- **In a process of their own** (`testing::alone`): what changes the whole
  process. The save detours switched on (with `%APPDATA%` in a test
  folder), the DLL's own boot, and the release `libfpv.dll` from `bin\`
  (skipped when it isn't fetched): loaded as in the game, and flown
  through a whole flight in the fake game on its manual clock, with no
  radio, no Configurator and a data folder of its own. They are the
  `#[ignore]`d tests whose names start with `alone_`; the test of the same
  subject runs them.
- **Anything at all** (`testing::Dice`): for what must hold whatever happens,
  thousands of cases by chance, the same ones every run. Keys, jumps, numbers
  that are none and a libfpv that stops, in any order, and the player gets the
  character back; every call on the saves from three threads, and a flight
  leaves them as they were; keys as the overlay opens and closes, and none is
  stuck; meshes, map files and log lines damaged or put together anyhow.
  Rays with a number that is none fail any test (`testing::ray_body`).
- **Failing calls** (`src\testing\faults.rs`): Windows and Direct3D calls
  that fail when a test wants them to. `faults::failing(&["Map"], n, || ...)`
  fails the call after the first `n` on this thread; `giving_nothing` has
  it say it is done and make nothing, `answering` return a value of the
  test's. `whatever_call_fails_the_next_frames_are_drawn` fails every call
  of a frame in turn, with D3D12's debug layer listening for mistakes where
  Windows has it (its optional feature "Graphics Tools").
- **Hooks**: the tests call the hooks as the game would. The render test
  makes a D3D12 device on WARP (Windows' software renderer, the same on
  every PC and on CI) and a swap chain on a hidden window, and presents
  through the mod's hooks, switching the video system between frames
  (it skips itself where no D3D12 device can be made); the save,
  DirectInput and cursor tests make their detours and call the Windows
  functions or the hook bodies.
- **Coverage**: measure it with
  [cargo-llvm-cov](https://github.com/taiki-e/cargo-llvm-cov) (not
  installed by the repository):

  ```powershell
  cargo llvm-cov --release --html
  ```

  What stays uncovered calls code in the game's program: `game::cast_ray`'s
  Havok ray and the end of `boot` in `lib.rs` (the game's task list). The
  summary counts a generic function by its best copy, so drive one copy
  through all its ways instead of one closure for each.

## CI

`tools\ci.ps1` is the whole CI job, and runs the same on a PC:

```powershell
tools\ci.ps1                     # build, test, package
tools\ci.ps1 -Task test          # one task: build, test or package
tools\ci.ps1 -Task build,test
```

- **build**: `cargo build --release --locked`, with `debug-tools` and
  without (the debug-tools build first, so `target\release` ends with the
  DLL as shipped).
- **test**: `cargo test --release --locked`, with and without
  `debug-tools`.
- **package**: `tools\fetch_libfpv.ps1` when `bin\libfpv-<LIBFPV_VERSION>` is
  missing, then `tools\package.ps1`: `dist\elden-ring-fpv-<build>.zip`.

It ends with a table of the steps and their times, and stops at the first
failure (exit code 1).

`.github/workflows/ci.yml` runs it on `windows-latest` (the DLL, the
Windows APIs the tests call and the shader compiler need Windows) for
pushes to `main` and pull requests that change the code or the build
(`src/`, `res/`, `build.rs`, `Cargo.*`, the three scripts, the workflow;
not docs-only changes), and by hand (Actions > CI > Run workflow, or
`gh workflow run CI`). A newer push cancels the run still going. It
caches the dependencies' builds (Swatinem/rust-cache) and libfpv's
binaries, sets `ERFPV_BUILD_NUMBER` to the run number (`build-<n>` in the
build string, the DLL's first version number, the archive's name), and
keeps the archive as the run's artifact for 14 days. A version tag runs it
too, and makes a release ("Releases" below).

Without Actions minutes, run `tools\ci.ps1` before pushing instead. The
system tests can't run in CI (no game): run `tools\systest.ps1` locally.

## The release archive

1. Run `tools\fetch_libfpv.ps1` once.
2. Run `tools\package.ps1`.

The DLL has no version number (libfpv's rule for integrations): a build
is named by CI's run number and its commit, `build-42 (3f2a9c1e7b0d)` in
F8 > About and the DLL's Properties, and the archive is
`dist\elden-ring-fpv-build-<n>.zip` (`ERFPV_BUILD_NUMBER` set, as in CI)
or `dist\elden-ring-fpv-dev-<commit>.zip` (a local build). Option `-NoBuild`
packs the DLL already in `target\release`; option `-Pdb` adds
`libfpv_eldenring.pdb`. Its layout:

```
README.md
elden-ring-fpv.me3
libfpv/libfpv_eldenring.dll
libfpv/libfpv.dll
libfpv/libfpv-server.exe
libfpv/libfpv-fonts/
libfpv/libfpv-presets/
libfpv/libfpv-models/quad5.obj, quad5.mtl, quad5.json
libfpv/libfpv.LICENSE.txt, libfpv.LICENSE-MIT.txt
libfpv/LICENSE-libfpv_eldenring.txt
libfpv/THIRD_PARTY_NOTICES.md, THIRD_PARTY_LICENSES.txt
```

`tools\licenses.ps1` writes `THIRD_PARTY_LICENSES.txt` from `Cargo.lock`, and
stops at a new dependency that comes without a licence text.

Unpack it and set it up as in [Install](../README.md#install), for either
Mod Engine. To test it, start the game, make one
flight, and check that the first line of `libfpv\libfpv_eldenring.log` has the new
build and commit, and that a line says `libfpv.dll loaded: 1.14.0`.

## Releases

A release is a tag on a commit (`v0.1.0`) with a page on GitHub and the
archive to download. CI makes it from the tag alone:

```powershell
git tag -a v0.1.0 -m "First release" -m "What a player should know, in Markdown."
git push origin v0.1.0
```

The run on the tag builds, tests and packages the commit as always. If all
of it passes, the job `release` makes the release: the tag's message, how to
install, and the build number, commit and libfpv it is made of, with the
archive as `elden-ring-fpv.zip`. (If it fails, there is no release: delete
the tag, fix it, tag again.) The newest one is always at
`https://github.com/ecmjohnson/elden-ring-fpv/releases/latest`, and
`.../releases/latest/download/elden-ring-fpv.zip` downloads it. A tag with a
suffix (`v0.2.0-test`) makes a pre-release, which `latest` leaves out.

- Tag a commit that is on `main`, already pushed and tested in the game.
- The version is the tag's and the release's only. In the game and in the
  DLL's Properties a build is named by its number and commit, both on the
  release page.
- Never upload an archive built on a PC: its DLL has that PC's folder names
  in it, the user's name among them.

To take a release back, with its archive and its tag (on GitHub and in this
clone; another clone keeps the tag until `git tag -d v0.1.0` there):

```powershell
gh release delete v0.1.0 --cleanup-tag --yes
```

The name can then be used again, as long as "Enable release immutability"
in the repository's settings is off: with it on, a deleted release's tag
can never be used again.

## System tests (`tools\systest.ps1`)

```powershell
tools\systest.ps1                    # the core set: about an hour
tools\systest.ps1 -Set extended      # the other plans (-Set all: every plan)
tools\systest.ps1 -Type game,basics  # the plans of these types, of both sets
tools\systest.ps1 -Plan F01,F03      # plans whose names start with these, of both sets
tools\systest.ps1 -Status untried    # the plans not proven yet, of both sets
tools\systest.ps1 -List              # only lists the plans and their minutes; goes with any of these
tools\systest.ps1 -Coverage          # with coverage instrumentation: coverage.txt in the results
tools\systest.ps1 -Libfpv 'videoNoise = false' # with this setting of libfpv, put back afterwards
tools\systest.ps1 -ModEngine ..\ModEngine-2.1.0.0-win64   # under Mod Engine 2
```

It deploys with `-DebugTools`, starts the game with `tools\launch.ps1`,
presses Enter (held) through the title screen until the character stands
in a map, then hands the mod one plan after another, and checks each
plan's log lines against its `;! expect` and `;! forbid` lines and the
checks every plan gets (`tests\flights\README.md`). It stops the game by
its PID at the end, unless a flight is still in progress or `-KeepGame`.
Results: `systest-results\<time>\summary.md` and each plan's log lines.
The PC must be left alone while it runs (it brings the game to the front
for the key presses). libfpv's data folder is a copy of the player's for
the run (`LIBFPV_DATA_DIR`, in `%TEMP%`, without the recordings), deleted at
the end: the tests' settings, recordings and flying time stay out of theirs.

Some places need a save of another state (`;! save` in the plan): Leyndell,
Royal Capital, is gone once Maliketh is dead. `-Save <file.sl2>`, with Mod
Engine 3, flies those plans on that file. The game gets a copy of it under
another name (me3's `--savefile`), deleted at the end, and the player's own
`ER0000.sl2` is neither read nor written. The file must be of the player's
own Steam account. Never play one that was changed for it online.

The plans are `autotest.txt` scripts (below) with header
lines for the runner: `;! title`, `;! expect <regex>` (in order),
`;! forbid <regex>`, `;! timeout <s>`, `;! request_save <s>`,
`;! minutes <n>` (of a plan that flies laps), `;! ini <key> = <value>`,
`;! libfpv <key> = <value>` and `;! status proven|untried`. Their folder is
their set and type, as in `core\physics\`; the types are basics, physics,
world, dungeons, tours, game, soak and showcase. The core set covers the mod's features in
about an hour, to run after every change to what the mod does in the game;
the extended set has the rest: other places, fixed bugs, long sessions
(`tests\flights\README.md` lists every plan). A plan is
`proven` once it has passed as written; `untried` routes come from
notes and may need tuning. To add one, copy a plan, start it
with a `warp`, run it alone with `-Plan`, and add it to the README's
table; a fixed bug's plan goes to the extended set.

### Films and .gifs

`film <name>` in a plan starts a film of the game's window, `film` alone
ends it. The runner makes them only when it is given ffmpeg (8.1 or later,
and an NVIDIA card): `-Film <path of ffmpeg.exe>`, files
`<plan>-<name>.mp4` in the results. `tools\gif.ps1` makes a .gif small
enough for the README from a part of one, with ffmpeg and
[gifski](https://gif.ski). Neither program is part of the repository.
The plans of the type `showcase` are made for it. A route for one is
planned away from the game: `set dump_mesh` saves the walls,
`acro_lab::route` flies the plan's `gate` lines through them in the real
libfpv and says where it hits something. The plans of the type `tours`,
through the rooms of the big dungeons, were made the same way, from walls
saved with `set dump_new` in every room.

```powershell
tools\systest.ps1 -Plan F44 -Film ..\ffmpeg\ffmpeg.exe
tools\gif.ps1 <film>.mp4 <name>.gif -Start 3.5 -Seconds 9 -Ffmpeg ..\ffmpeg\ffmpeg.exe -Gifski ..\gifski\gifski.exe
```

## The loop

1. `tools\deploy.ps1 -DebugTools` (the game must be closed).
2. Optionally write `autotest.txt` into `..\me3-windows-amd64\libfpv\`.
3. `tools\launch.ps1` (starts the game with `elden-ring-fpv.me3`; prints the
   PID). Both tools take `-ModEngine <folder>`: another Mod Engine 3 folder,
   or a Mod Engine 2 one (then the mod is in its `libfpv\`, and the game
   starts with `launchmod_eldenring.bat`).
4. Title screen: Enter (held ~0.15 s) on "A connection error occurred",
   Enter on "Starting in offline mode", Enter on CONTINUE.
5. Read `libfpv_eldenring.log` next to the DLL. In its paths the Windows user
   name is `<user>` and the Steam ID `<steam-id>` (`src/log.rs`): players
   send this file with bug reports.
6. Stop the game by its PID once nothing is being saved (a menu or the
   title screen), or quit through the menu.

## Scripted flights (`autotest.txt`)

One command per line, `<seconds> <command>`, timed from the first frame in
game with libfpv ready. Channels are AETR order (roll, pitch, throttle,
yaw) then AUX1..AUX6 (arm, angle mode, beeper, turtle, air mode, OSD off),
each -1..1, held until changed.

```text
4    launch
6    ch 0 0 -1 0  1 1 -1 -1 -1 -1     ; arm (AUX1) in angle mode (AUX2), throttle idle
7    ch 0 0 -0.2 0 1 1 -1 -1 -1 -1    ; climb
10   ch 0 0.3 -0.45 0 1 1 -1 -1 -1 -1 ; pitch forward, about hover throttle
20   ch 0 0 -1 0 -1 1 -1 -1 -1 -1     ; disarm
22   release
23   end                              ; F9: character to the ground under the drone
24   stop
```

`return` is Y (the character back to the launch spot, `end` is F9),
`preset <name>` switches the quad (names as in the log's "presets:" line),
`repair` is R. After the last line the injected sticks stop, and a flight
the script left is ended 20 s later (at the last ground if there is none
under the drone).

`replay play` is F8 > Replay's Play for the last flight (`play 1`: the one
before it), in a flight; `replay ghost`, `stop`, `pause 1`, `speed 2`,
`seek 12` and `camera 2` (the free camera; 0: the goggles') are its other
buttons. A flight counts once it has ended. When a replay stops, the log says
how much of it had the world of the flight around it, and after each jump how
long it waited for that:

```text
replay: from 0.0 s, the world there loaded after 4.1 s (m60_42_36_00, the ground 21.3 m down; then m60_42_36_00, the ground 21.0 m down)
replay check: 1980 frames: the world as in the flight in 98.7 %, none in 0.0 %, the longest otherwise 11 frames
replay: over; back to the drone at Vec3(...), 3712 m away (0.00 m from where it was)
```

`set new_origin 1` on foot moves libfpv's origin, as a new start of the game
does.

More commands:

```text
5    follow 40 0.5 315      ; hold 40 m above the ground (look-ahead), pitch stick 0.5, heading 315
5    altitude 480 0.9 315   ; hold 480 m in libfpv's frame instead (over everything)
5    lift 50                ; recovery: the drone 50 m higher, upright
5    ram 8                  ; the drone 8 m before the nearest wall around it, facing it
5    aim 10 60 0.5          ; fly to legacy map m10's origin, 60 m above it, pitch 0.5
                            ; (re-issue it every few seconds: the heading is worked out once)
5    goto 14 60             ; teleport 60 m over legacy map m14's origin, and hover there
                            ; (the first map with that area number: 11 is the Roundtable,
                            ; 34 the Isolated Divine Tower; some origins lie far from the
                            ; dungeon's graces: prefer goto_at over one of its graces)
5    goto_at 10275 360 9722 ; teleport to an overworld point (tile*256 + local x, y, z), and hover
5    goto_lift 12515.6 694 614 12110.3 ; teleport 1 m over a lift's plate at x, z, at the end it
                            ; is at (its height at the top, at the bottom): lifts stay
                            ; where they were left, also from one run to the next
5    aim_at 10109 400 9815 0.5 ; fly toward an overworld point, climbing or sinking to its y
                            ; (aimed far below, it sinks first and lands on what is under
                            ; it: fly out level, then down with follow)
5    place 10343 272.5 9683 ; on foot: put the character at an overworld point
5    walk 10513 9745 4      ; on foot: walk toward overworld x z at 4 m/s, along floors
                            ; (stops at a drop of more than 3 m); walk 0 0 0 stops
5    sink 6                 ; the drone 6 m lower, unannounced (the tunnel guard puts it back)
5    watch_block 3          ; log which game code writes the player's block for 3 s
5    watch_chr_block 6      ; ... or the character's ChrIns.block_id (the collision it stands on)
                            ; watchpoints can crash the game some seconds later (anti-tamper)
1    set force_block 0      ; runtime switches: force_block, carry_ground, unpin, ray_guard,
                            ; origin_override (on by default), legacy <area>,
                            ; touch <s> (0 = no touchdowns), touch_frames, touch_gravity,
                            ; touch_reach <m>, touch_move <m>, legacy_entry, legacy_block
1    set dump_graces 1      ; log BonfireWarpParam with each grace's overworld position
                            ; and lit state, and WorldMapLegacyConvParam's map pairs
1    set dump_maps 1        ; log MapDefaultInfoParam (per-map music, ambience, lo/hi distances)
1    set dump_regions 1     ; log PlayRegionParam
1    set dump_materials 1   ; log HitMtrlParam and the SpEffects its rows apply
1    set damage 1           ; props take damage (as F8 > Drone); set it back to 0 before stop
5    material_scan 150 25   ; the floor material on a 25 m grid 150 m around the drone
                            ; (the character set down on each point; special rows logged)
5    hit_scan 128 8         ; the same grid, logging the collision each point stands on;
                            ; at the end, every collision hit, and the ones that are
                            ; doors (ConnectCollision parts of the loaded tiles' MSBs)
                            ; with the point nearest their middle ("scan: DOOR to ...");
                            ; a third number: rays down from that far above the drone
                            ; instead of 300 m (4: the floors inside a building)
5    face 90                ; turn to this heading (0 north, 90 east), at the same height
5    gate 12506 735 12151 15 ; acrobatics: a point of a path (overworld metres), and the
                            ; speed through it, m/s; `roll 1` behind it: a full roll to the
                            ; right from there on; `look <x> <y> <z>`: up to the next gate
                            ; the camera at this point instead of along the path
6    fly                    ; the drone put at the first point, and through all of them on a
                            ; smooth curve in acro mode (src\acro.rs, made for the quad
                            ; freestyler-5); "fly: done" in the log says how far off the
                            ; path it was at most, how often it hit something and how
                            ; far from the path's end it ended (stuck, or not armed).
                            ; `fly mover`: the points are metres from the body that
                            ; `pick_mover` chose, along its own axes, and go with it;
                            ; their heights are from the ground under it
6    fly laps 5             ; the same path there and back, five times ("Memory", below); the
                            ; script's clock stands still until it is done
6    cruise 60 30 3         ; instead of `fly`: over the land from gate to gate and on to the
                            ; first again, three laps, 60 m over the ground it sees ahead, at
                            ; 30 m/s; the gates' heights are the least to fly at (over
                            ; the sea). It slows down before a cliff, and is put 60 m higher when
                            ; it is stuck. The clock stands still too
5    go 8980 408 11560 8    ; the drone from where it is to this point (as `gate`, or through
                            ; the gates before it), unless a ray finds something in the
                            ; way, which the log names; it brakes and holds there
5    move 12 0 2 6          ; the same: 12 m ahead, 0 to the right, 2 up, at 6 m/s
5    live                   ; from here on the commands come from `live.txt` ("Live", below);
                            ; its `resume` goes on with the script
5    film dive              ; the runner films from here on; `film` alone: up to here
5    face_home 3            ; turn to face the launch spot, 3 m above it
2    warp 61423601          ; on foot: the game's own warp (GameMan's warp request with
                            ; a BonfireWarpParam row's map and entity), with its loading
                            ; screen; the script waits until the character stands at the
                            ; grace ("autotest: at the start"), warping again if the game
                            ; lands it elsewhere (some rows land at the last grace rested
                            ; at). 61423601 is The First Step (tests\flights\README.md)
22   press F9 0.2           ; the runner presses the key for real, held 0.2 s (keys:
                            ; tests\flights\README.md); about 1 s after this line
1    set dump_config 1      ; log the settings read from libfpv_eldenring.ini
5    set mark 1             ; remember where the character stands; `set mark 2` logs
                            ; how far it moved since (keys the game must not get)
20   save_probe             ; open the save file for writing as the game does, close it
                            ; unwritten: "held back" in the log during a flight
1    set view 1             ; 0 FPV, 1 chase, 2 line of sight (C in game)
1    set shadow_debug 2     ; the drone's shadow: 1 without its stencil, 2 in magenta
1    set dump_msb 1         ; log the loaded maps' MSB parts and regions (connect
                            ; collisions, spirit springs)
1    set dump_doors 1       ; log the doors the mod knows, built in and learned
1    set dump_hit 1         ; log the collision the character stands on, from its MSB
9    goto_home 0 1.4 4.5    ; the drone 4.5 m north of the launch spot, 1.4 m up, facing it
                            ; (the stand-in's front: autotest launches face the camera's heading)
12   set pose_anim 81050    ; the stand-in's pose: a gesture animation (set dump_gestures 1 lists
12.1 set pose_at 1.6        ; them), held this many seconds in; both re-pose it at once
5    spawn 0 523010010 0 23010 2 7 ; debug creator: model c0000, NpcParam, think, CharaInitParam,
                            ; on foot 2 m right and 7 m ahead of the game camera (in a flight:
                            ; east, north of the launch spot); made as an enemy (not drawn for c0000)
1    set dump_chrs 1        ; log the 40 characters nearest the player
1    set dump_body 1        ; the Havok body under the drone: the hit, the game's own
                            ; ray, its pose and its raw bytes
1    set dump_shapes 40     ; the game's collision meshes (src\shapes.rs): the kinds of
                            ; shape, and the triangles within 40 m against the game's rays
                            ; (a second's freeze: it disarms the drone)
1    set mesh 0             ; rays for everything, as with mesh = 0 in the ini (1: the
                            ; game's meshes as triangles again)
1    set scan_movers 150    ; rays down on a 2 m grid within 150 m: the bodies with a
                            ; motion, and those that moved since the last scan
1    set scan_bodies 100    ; the upright bodies with a motion within 100 m
1    set over_mover 12      ; the drone 12 m over the highest body that moved between
                            ; two scans and has no motion of its own (a walking mausoleum)
1    set pick_mover 1       ; the one of them that stands tallest over its origin chosen, the
                            ; drone left where it is (`fly mover`)
1    set dump_mesh 150      ; the game's collision triangles within 150 m (400 at most), nine
                            ; f32 each in overworld metres, into mesh-<n>.bin next to the
                            ; DLL: to plan a `fly` with (a freeze: it disarms the drone).
                            ; mesh-<n>.txt has a line for each body in their order: how many
                            ; triangles, its floor's handle, the bits of its room, its place;
                            ; and the bodies that are no mesh. Never commit either
1    set dump_new 150       ; the same, but only bodies no `dump_new` had before: the game
                            ; loads a dungeon's room by room, and each floor twice, coarse
                            ; from afar and fine nearby, so dump it from each room and keep
                            ; the finest of each. These bodies come whole
1    set dump_solids 30     ; what that leaves out (boxes, hulls, what moves, meshes the
                            ; mod can't read), felt with rays 0.5 m apart within 30 m, into
                            ; solids-<n>.bin: plan with both (solids-<n>.txt: a line a body)
1    set dump_floors 1      ; all bodies into floors-<n>.txt: whose, their layer and whether
                            ; the map's rays see that, their bounds
1    set under 60           ; what is within 60 m below the drone: what the map's rays meet,
                            ; and the meshes, also of layers these don't see
1    set ahead 10           ; the same ahead of it
1    set watch_floor 3173   ; the bodies of HitGeom 3173, and which game code moves its
                            ; coarse one to another layer within 20 s (as watch_block: the
                            ; game may close itself some seconds later)
1    set rooms 1            ; the rooms of a dungeon that count as the drone's (src\rooms.rs)
1    set room 80            ; room 80 counts too (-80: not any more)
1    set ride_check 1       ; where the drone sits on that body; `ride_check 2` logs how
                            ; far it moved with it and on it ("the drone rode the mover")
1    set where_mover 1      ; that body's pose and the drone from it
1    set lift_log 1         ; how the drone rides what it sits on, every 0.25 s while that
                            ; moves; `set lift_log 2` ends it ("the drone rode the lift")
1    set over_chr 4355      ; the drone 40 m over the nearest c4355, altitude held
1    set face_chr 4355      ; the drone 50 m south of it, 20 m up, facing north
1    set where_chr 4355     ; where the nearest c4355 is
1    set filters_at_chr 4355 ; which ray filters find something under it
1    set stand_in_distance 4 ; the stand-in from 4 m out (back within 2 m) instead of F8's
1    set damage 1           ; props take damage (1) or not (0), as F8 > Drone
1    set quiet 1            ; no enemy attacks or moves, and the drone goes through them: for
                            ; flights that are about the place (0 before `stop`)
1    set blast_rows 20      ; log the first 20 BulletParam rows that are explosions
1    set bullet_dy -8       ; `set bullet` makes its bullet 8 m under the drone (default 3)
1    set bullet 156         ; the game makes bullet 156 (an explosion row) there
1    set scan_grid 10       ; rays down on a 1 m grid within 10 m: the 40 smallest bodies
1    set scan_platforms 250 ; bodies with a motion within 250 m that rays from above hit
1    set dump_near 45       ; the loaded maps' parts and regions within 45 m of the character
1    set shot 1             ; log "autotest: shot 1" (a screenshot script watches for it)
```

- Nothing after `stop` runs: put cleanup `set`s before it. Switches set by
  a script stay set for the rest of the game session.
- Arm with the switch off first (`ch ... -1 ...` then `ch ... 1 ...`):
  Betaflight keeps ARM_SWITCH or RUNAWAY blocks from earlier flights.
- A new `autotest.txt` is picked up 25 s after the previous script ends, in
  the same game session.
- The autopilot has no obstacle avoidance: launch on open ground, fly high,
  and expect it to get stuck on towers.
- `save.request` next to the DLL asks the game to save. During a flight the
  game's saves go to `libfpv_eldenring_flight.sl2` next to the DLL (the
  `saves:` log lines show every file call on the save folder). Stop the
  game while it isn't saving (in a menu, or after a landing).
- Don't jump far (`goto_at`) out of a legacy dungeon in one go: the game
  loads only the dungeon around a character in it, so nothing streams in
  at the far end and the exit steps don't reach that far. Start each
  flight in the overworld (`warp`), one dungeon per flight.
- Programs started from a packaged app's shell (an agent's, say) see that
  app's own copy of `%APPDATA%` for libfpv's folder, but the game's own save
  folder is the real one: a test's game saves into the player's `ER0000.sl2`,
  on foot between the flights. Replacing a file in such a copy takes 40 ms
  instead of 1 (Windows copies it across):
  in `fpv_drone_tick`, where libfpv saves the flying time every 30 s, a frame
  of 55 ms. `tools\systest.ps1` gives libfpv another folder.

### Live

`tools\systest.ps1 -Live 140003` starts the game at a site of grace and
leaves it open, taking commands from `tools\live.ps1` while you look at the
screen: to try a route, or to see what a place is like.

```powershell
tools\live.ps1 launch
tools\live.ps1 '0 ch 0 0 -1 0 -1 1 -1 -1 -1 -1', '1 ch 0 0 -1 0 1 1 -1 -1 -1 -1', '2 follow 3 0'
tools\live.ps1 'move 12 0 2' -Wait 20 -Look shot.jpg -Ffmpeg ..\ffmpeg\ffmpeg.exe
tools\live.ps1 return
```

Arm first, as in the second line (the switch off, then on): `move` and `go`
do nothing before. `return` brings the drone back and ends the flight.

It writes `live.txt` next to the DLL, a script whose times count from when
the mod reads it (a new one takes the place of what is left of the last),
and prints `live.json`, which the mod writes four times a second: the
drone's overworld place, heading and speed, the floor under it and its room,
and how far a ray goes in the eight directions around it, up and down.

### How a path went

At the end of each `fly` or `go`, and of the flight, the log has the time
its frames took and the rooms of the dungeon that were under the drone (a
room is what a floor's bits say: `src\rooms.rs`); on the way, twice a
second, where the drone is and the floor under it ("something without a
room": no floor of a map's; "nothing": no collision, as beside a ledge), and
each frame over 50 ms. A floor without its detailed collision is one the game
takes for far from the character (`docs/DESIGN.md`, touchdowns): the drone
can hit walls there that aren't seen. Many buildings have no detailed one, in
the overworld's castles most: that is all the game has for them.

```text
inspect: the path: 8630 frames in 143.9 s: median 16.7 ms, 95 % 17.1, 99 % 33.3, worst 61; 3 over 50 ms, 0 over 100 ms
inspect: the path: 0.4 % of its floors without their detailed collision, 2.1 % have none
inspect: the flight: 24 of the 94 rooms of m10_00_00_00 (25 %): [7, 12, 24, ...]
inspect: a frame of 61 ms at overworld Vec3(10133, 334, 9770), over Hit 27 in m10_00_00_00 at 331.0, room [46]
```

A frame over 50 ms gets a line on who took its time (`src\frames.rs`): the
mod's tasks in the game's frame, the test tooling among them (no player has
that), the mod's drawing, the game's Present, and the longest stretch between
two of the mod's tasks, which is the game's own work; then what the game made
on the graphics card meanwhile, and how late a thread woke that sleeps a
millisecond at a time (late: the whole PC stood still). While such a frame
goes on, its thread is looked at up to four times: `module+offset` of where
it is and of what called that, as far as the stack tells (old values on it
look like callers too).

```text
frames: of those 83 ms the mod's tasks took 1.6, the test tooling 0.0, the mod's drawing 0.6; the game's Present 0.4; the longest wait 69 ms, from post-shift to pre-behavior; the watch woke 2 ms late at most; 4 resources 1.5 ms (longest 0.6)
```

### A crash in the game

A crash at some allocation that has nothing to do with it means that the
game's heap was damaged before. With an empty file `heap.watch` next to the
DLL, a debug-tools build watches the heap from the start of the game
(`src\heap.rs`): the log tells of a block that is freed twice or written
after it was freed, who had it and who freed it, and what is next to it, and
the game goes on. It costs nothing one would notice. The addresses are
offsets into `eldenring.exe`, found on the stack: not all of them callers.

One such crash was found this way, the game's own: a save and the loading of
the map at once, both of which enter a cipher in OpenSSL's table (a block of
24 bytes freed twice at `2446b3f`). The mod has a lock on that since
(`src\ciphers.rs`); the log's `ciphers: two threads at once, one waited`
lines are the times it would have been possible.

### Memory

`cruise` and `fly laps` go round and round, and at each gate (at both ends of
a path) the log has what is held in memory (`src\memory.rs`): the mod's own
memory and libfpv.dll's, counted block by block; the private bytes and the
handles of libfpv's server and of the game; the game's threads and what it
has on the graphics card. At the end, how much of each one lap adds, without the
first (which fills the caches): at every gate, of all gates the middle one; and
to the least that was held anywhere in the lap, as what is held at a moment goes
up and down with what is being loaded. Only what grows by both does, and each
by more than twice its error: libfpv's server wanders by 2 MB from lap to lap,
and libfpv.dll at a gate by as much. The least's error is that of its line, and
three laps are too few for one (the first doesn't count); the middle's comes
from how much the gates differ. In libfpv.dll's KB a leak shows from 240 to 640
KB a lap on, in everything else from a few times its limit.

Before each count the tables of `src\mesh.rs` give back their spare room, and a
second line says how much: with bodies coming and going a hash table doubles
sooner or later, once, however few are in it (450 KB in the ninth lap of a
flight round Stormveil).

```text
memory: lap 3 point 7: the mod 5012 KB, the mod's blocks 21043, libfpv.dll 40718 KB, ...
memory: a lap adds, from the second on (3 laps, 18 points): the mod +0.4 KB, ...
memory: with an error of: the mod 0 KB, ...
memory: and to the least that is held: the mod +0.1 KB, ...
memory: with an error of: the mod 0 KB, ...
memory: nothing grows
```

`memory: grows: <what>` names what went over its limit (`WHAT` in that
file). Give libfpv `recordMemoryMinutes = 1` in such a plan: it keeps the
last ten minutes of a flight in memory otherwise, which looks like a leak for
as long.

## Checks by feature

- **Overlay input**: F8, move the mouse in circles (the view stays still),
  click the tabs, scroll, press game keys (nothing happens in game), Esc
  (overlay closes, no pause menu). In game and in the game's menus. Screen
  control's held clicks (mouse down, 0.15-0.3 s, up) reach both the game's
  DirectInput mouse and the overlay; a click with F8 closed attacks, which
  shows the click got through.
- **Hits**: the log's `trace #n` lines follow the motors and attitude for
  1.2 s after a hit (5 per flight).
- **Camera**: roll and flips show the horizon turning the right way; no
  mirrored image (signs in the world read correctly).
- **Collision**: F8 > Camera & sound > "Show collision" (x-ray): the
  game's triangles around the drone, on the walls and the ground.
- **Walls**: `ram` then full pitch into the wall, then away from it (the
  script below). The log's `pinned #n` lines show the drone pressed against
  the rock and let go; with `set unpin 0` it stays (`STILL:` lines give its
  attitude, motors and the rays around it). Every command's log line has
  the drone's position and speed: a drone that got away moved between
  commands.

```text
6    launch
7    ch 0 0 -1 0 -1 1 -1 -1 -1 -1
8    ch 0 0 -1 0 1 1 -1 -1 -1 -1
9    follow 2.5 0                     ; hover low, near walls
14   ram 15
14.1 ch 0 1 -0.4 0 1 1 -1 -1 -1 -1    ; full pitch into it
17   ch 0 -1 0.1 0 1 1 -1 -1 -1 -1    ; and away
```
- **Streaming**: fly fast at low height in one direction; the log line per
  2 s shows position and speed; watch for flying through terrain that
  hasn't loaded its collision.
- **Landing**: F9 over ground (character on the ground, no fall damage),
  over the void (refused, a log line), after a world shift.
