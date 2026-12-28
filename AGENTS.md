# Agent instructions: elden-ring-fpv

libfpv for ELDEN RING: a Rust DLL (`libfpv_eldenring.dll`) that Mod Engine 3
or 2 loads into `eldenring.exe` 2.7.2.0 or 2.7.2.1. `docs/DESIGN.md`
explains how the parts fit.

## Rules

- **Start the game only through Mod Engine 3 or 2, always offline**
  (`tools\launch.ps1` does either): with Mod Engine 3 and the mod's
  profile, `elden-ring-fpv.me3`, or with Mod Engine 2's
  `launchmod_eldenring.bat`, from its own folder. Never with
  `start_online = true` in a profile or me3's `--online`, never from Steam,
  never `eldenring.exe` directly: online play with mods risks a ban, and both
  engines start the game offline, without Easy Anti-Cheat.
- Stop only the game process you started, by its PID. Close the game before
  deploying (the DLLs are locked while it runs).
- Never commit or publish game files, extracted assets or decompiled code.
- Never commit libfpv's binaries (`bin\` is ignored;
  `tools\fetch_libfpv.ps1` downloads them). They go out only inside the
  release archive, unchanged, with their licences and the link to their
  source (`docs/LICENSING.md`). From libfpv's runtime take only
  `libfpv-server.exe`, the fonts and the presets, as `fetch_libfpv.ps1`
  does: nothing else in it belongs in this mod.
- **Releases** (`docs/TESTING.md`, "Releases"): only when the maintainer
  asks for one, by pushing an annotated tag (`v0.1.0`) on a commit of
  `main`; CI builds, tests and publishes it. Never upload an archive built
  on a PC (its DLL has that PC's folder names in it). Leave "release
  immutability" off: with it a deleted release's tag can never be used
  again.
- `host_url` in the About tab is
  `https://github.com/ecmjohnson/elden-ring-fpv`. Don't change it without
  the maintainer.
- Keep personal details out of the repository: e-mail addresses, Steam IDs,
  the paths and hardware of anyone's PC, also those in logs and screenshots.
- Keep `docs/LICENSING.md` and `THIRD_PARTY_NOTICES.md` current when
  dependencies change. The mod is MIT; it must not take a GPL-only
  dependency (fromsoftware-rs's NON-AI terms are incompatible with the GPL).
- Run `tools\ci.ps1` before pushing code. CI (`.github/workflows/ci.yml`)
  runs the same for code changes on `main` and pull requests: keep its path
  filter, and don't add workflows that run on every push.
- Commit attribution, when an agent commits: end the message with the
  `Co-Authored-By` line the session gives.

## Build, deploy, test

```powershell
tools\fetch_libfpv.ps1          # once: libfpv binaries (LIBFPV_VERSION) into bin\
cargo build --release           # target\release\libfpv_eldenring.dll (as shipped)
cargo test --release            # unit tests (no game needed)
tools\ci.ps1                    # what CI runs: builds, unit tests, the archive
tools\deploy.ps1 -DebugTools    # build with the test tooling + copy into ..\me3-windows-amd64\libfpv
tools\launch.ps1                # starts the game through Mod Engine, offline; prints its PID
# deploy, launch and systest take -ModEngine <folder>: Mod Engine 3 or 2 (tools\modengine.ps1)
tools\systest.ps1               # system tests (local only): the flight plans in tests\flights\core, about an hour
tools\systest.ps1 -Set all      # tests\flights\extended too; also -Type game, -Plan F01, -List (no game), -Coverage
tools\live.ps1                  # flies the drone by hand in a game started with systest -Live <grace>
tools\gif.ps1                   # a .gif for the README from a film of a flight (systest -Film)
tools\check_layout.ps1          # after a libfpv update: C struct sizes vs src\fpv.rs
# A libfpv update: set LIBFPV_VERSION, fetch_libfpv.ps1, check_layout.ps1, then
# diff include/libfpv.h and docs/renderers/fpv_video_d3d9.h between the tags.
tools\package.ps1               # release archive: dist\elden-ring-fpv-<build>.zip (build-<n> or dev-<commit>)
                                # with the licence texts of all in the DLL (tools\licenses.ps1)
```

The mod uses libfpv's release binaries only (no submodule, no libfpv source
in the repository). libfpv's docs: the tag in `LIBFPV_VERSION` of
https://github.com/hammerill/libfpv.

- The log is the oracle: `libfpv\libfpv_eldenring.log` in the Mod Engine
  folder (wall-clock time, seconds since start, thread id).
- Test and debug tooling (scripts, test commands, dumps, `watch.rs`, door
  learning) is built only with the `debug-tools` feature, never shipped;
  it needs no unit tests.
- Scripted flights (debug-tools builds): write `autotest.txt` next to the
  DLL (`docs/TESTING.md`). The mod renames it to `autotest.started` when
  it reads it. The flight plans in `tests\flights\` are such scripts.
- Screen control: the game takes keyboard input from `SendInput` only when
  keys are held about 0.15 s (`hold_key`, not `key`). Mouse clicks don't
  reach its menus. Title screen: Enter on the two offline notices, then
  Enter on CONTINUE.
- In game, debug-tools builds log the camera, the character and a ray
  sweep every 2 s for the first 16 s (`probe`), and all the time with
  `probe = 1` in `libfpv_eldenring.ini`.
- Quitting: the game's menus don't take the agent's mouse clicks and the
  System menu's tabs have no known key; stop the game by PID while it is
  in a menu or on the title screen (never mid-flight: a flight marker then
  restores the HUD at the next start).

## Code map

- `src/lib.rs`: DllMain, boot thread, the game tasks it registers.
- `src/flight.rs`: launch, carry, camera, HUD, input blocking, landing, the
  way back (Y), the character's steps into and out of dungeons.
  `src/flight/debug.rs` (debug-tools only): the test script's commands,
  the on-foot walk, the material and collision scans.
  `src/flight/inspect.rs` (debug-tools only): how a test flight went, its
  frames' times and the rooms under the drone.
  `src/flight/replays.rs`: a replay in a flight (F8 > Replay): the character
  goes with the recorded drone, the live one waits, then back.
- `src/replay.rs`: where a recording was flown (its place, libfpv's host
  data), its frames in this flight's coordinates, and the wait for the world
  there.
- `src/world.rs`: the steady world frame across the game's re-basing.
- `src/game.rs`: fromsoftware-rs access with null-safe pointers, Havok rays.
- `src/mesh.rs`: the game's collision meshes around the drone for libfpv, in
  pieces from a worker thread; what moves takes its pieces along.
- `src/shapes.rs`: those meshes in the game's memory: found, copied, decoded.
  `src/shapes/debug.rs` (debug-tools only) checks them against the game's
  rays (`set dump_shapes`).
- `src/rays.rs`: libfpv's raycast callback, for all that isn't loaded as
  triangles (rays from inside rock are misses).
- `src/pinned.rs`: lets go of a drone pressed against a wall by its thrust.
- `src/maps.rs`: loaded maps, the two overworlds (m60, and m61 for Shadow
  of the Erdtree), legacy dungeon positions, graces, the player's region
  and current collision.
- `src/legacy.rs`: legacy dungeons from the air: footprints, doors, ways
  out and the maps inside a dungeon (built in from the game's map data; in
  debug-tools builds, doors learned for a dungeon with none built in,
  `libfpv_eldenring_legacy.txt`); the steps that put the character on their
  floors are in `flight.rs`.
- `src/rooms.rs`: the rooms of a dungeon the game draws: those around the
  drone, not only the one the character stands in.
- `src/watch.rs` (debug-tools only): a hardware write watchpoint (`watch_block`,
  `watch_chr_block`). It can make the game crash some seconds later (its
  anti-tamper): only in test scripts.
- `src/ciphers.rs`: a lock on a function of the game's that two threads must
  not be in at once (a crash of the game's own).
- `src/frames.rs` (debug-tools only): who took the time of a slow frame
  (docs/TESTING.md, "How a path went").
- `src/heap.rs` (debug-tools only): watches the game's heap for damaged blocks
  (`heap.watch`, docs/TESTING.md).
- `src/memory.rs` (debug-tools only): what the mod, libfpv and the game hold in
  memory. `src/flight/laps.rs`: the long flights that ask for it (`cruise`,
  `fly laps`).
- `src/msb.rs`: the game's map data (MSB) for the loaded maps, read in
  memory: spirit springs; with debug-tools, connect collisions (the doors)
  and dumps.
- `src/springs.rs`: spirit springs as libfpv wind jets.
- `src/blasts.rs`: the game's explosions as gusts and prop damage.
- `src/pilot.rs`: the stand-in at the launch spot (a second character made
  by the game's debug character creator) and its piloting pose.
- `src/prompts.rs`: none of the game's prompts ("Touch grace") during a
  flight, for what the hidden character passes.
- `src/saves.rs`: no saves during a flight (the game's save file writes go
  to a scratch file).
- `src/render.rs`: DirectX 12 hook and renderer (lens, OSD, overlay).
- `src/drone3d.rs`: libfpv's quad5 drone model and its shadow (chase and
  LOS views), a D3D12 pass of its own.
- `src/input.rs`: keys, mouse, cursor-lock detours for the overlay.
- `src/dinput.rs`: the game's DirectInput devices, blocked while the
  overlay is open and during flights.
- `src/water.rs`: water and lava, from the floor material the touchdowns
  read: drag and prop damage.
- `src/fpv.rs`: libfpv's C API, loaded at runtime from `libfpv.dll`.
- `src/video.rs`: the video feed (D3D12 port of libfpv's `fpv_video_d3d9.h`;
  after a libfpv update, port the reference renderer's changes too).
- `src/autotest.rs` (debug-tools only): the test script reader and its
  autopilot, also for commands sent while the game runs (`tools\live.ps1`).
- `src/acro.rs` (debug-tools only): the test scripts' acrobat, which flies
  a path of points in acro mode (`gate`, `fly`). `src/acro_lab.rs`
  (debug-tools unit tests, run by hand) flies it in the real libfpv.
- `src/collision_lab.rs` (debug-tools unit tests, run by hand, again after
  a libfpv update): the real libfpv crashed into rock and riding a lift, by
  rays and by triangles as the mod loads them.
- `src/audio.rs`: the drone's sound. `src/config.rs`:
  `libfpv_eldenring.ini`. `src/log.rs`: the log file. `src/shared.rs`: what
  the game's threads and the render thread share.
- `src/testing.rs` (unit tests only): the fake game (its singletons,
  through `game::instance`), the fake world for rays, the stub
  libfpv, the lock for global state (`docs/TESTING.md`, "Unit tests").
  `src/testing/faults.rs`: Windows and Direct3D calls that fail on demand.
  Every source file keeps its unit tests at its end.
