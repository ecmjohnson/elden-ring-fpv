# FPV Drone in ELDEN RING - libfpv

[![CI](https://github.com/ecmjohnson/elden-ring-fpv/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/ecmjohnson/elden-ring-fpv/actions/workflows/ci.yml?query=branch%3Amain)

Fly a simulated Betaflight FPV drone through the Lands Between, with
your own RC radio, from a 65 mm tiny whoop to a 5 inch freestyle quad. Take
off in front of your character, fly anywhere with no loading screens,
and pick up your journey from your drone or teleport back to your starting
position.

<p align="center">
  <img src="docs/img/mausoleum.gif" width="32%" alt="Around a walking mausoleum in Liurnia, over its roof, down its face and under its bell">
  <img src="docs/img/raya-lucaria.gif" width="32%" alt="Through Raya Lucaria: the debate parlor, its door, the courtyard, an arch and down into the gorge">
  <img src="docs/img/storehouse.gif" width="32%" alt="Between the arms of the creature hanging in Shadow Keep's storehouse, up to the roof and down past it">
</p>

Built on [libfpv](https://github.com/hammerill/libfpv) and
[fromsoftware-rs](https://github.com/vswarte/fromsoftware-rs).

> **Offline only.** Start the game through Mod Engine: the mod's
> `elden-ring-fpv.me3` with Mod Engine 3 or Mod Engine 2's
> `launchmod_eldenring.bat`. Never from Steam with the mod installed. Both
> start the game without Easy Anti-Cheat, offline; with Mod Engine 3, never
> set `start_online = true` in a profile that loads this mod.

## Requirements

- ELDEN RING **2.7.2.0** (App Ver. 1.17.2)
- [Mod Engine 3](https://github.com/garyttierney/me3) (me3) or
  [Mod Engine 2](https://github.com/soulsmods/ModEngine2)
- Windows 10 or 11, DirectX 12
- An RC radio in USB joystick mode (EdgeTX/OpenTX/ELRS handsets), **highly
  recommended**; a controller or the keyboard also works

## Install

Back up your saves first! Copy the folder `%APPDATA%\EldenRing` to a safe
location.

### With Mod Engine 3

1. Install me3 with its installer or unpack its portable release.
2. Unpack the mod's archive into a folder of its own, keeping
   `elden-ring-fpv.me3` next to the `libfpv` folder. With the portable
   release, unpack it into the me3 folder.
3. Double-click `elden-ring-fpv.me3`. With the portable release, run
   `bin\me3.exe launch -p elden-ring-fpv.me3` in the me3 folder instead.

To fly with other mods, add this to your own profile, with the path from
your `.me3` file to the DLL:

```toml
[[natives]]
path = 'libfpv/libfpv_eldenring.dll'
```

If the profile gives the game a save file of its own (`savefile`), that
one is protected during flights too.

### With Mod Engine 2

1. Unpack Mod Engine 2.
2. Unpack the mod's archive into the Mod Engine 2 folder, so its
   `libfpv` folder sits next to `launchmod_eldenring.bat`.
3. In `config_eldenring.toml`, set
   `external_dlls = [ "libfpv\\libfpv_eldenring.dll" ]`.
4. Start the game with `launchmod_eldenring.bat`.

From source: see [Build from source](#build-from-source).

## Controls

| Key | Action |
|---|---|
| F9 | Launch the drone 2 m in front of you / end the flight with your character _landing under the drone_ |
| Y | End the flight: your character _returns to where you started your flight_ |
| F8 | libfpv's settings: radio setup, quad (preset), rates, OSD, camera, Betaflight CLI |
| R | Repair the drone and set it upright where it is (also bindable to a radio button in F8 > Radio) |
| C | Change the view: FPV, chase (behind the drone), line of sight (from where you launched) |
| F | Take the goggles off: your character is controllable where you launched, while the radio keeps flying the drone. F or F9 again: back to the drone |

Arming, flight modes, beeper, turtle mode and the OSD switch go on your
radio's switches: F8 > Radio runs the setup wizard the first time.
Without a radio, the keyboard flies: Enter arms, W/S throttle, A/D yaw,
the arrow keys pitch and roll.

Ending a flight needs ground under the drone: over the void, F9 refuses,
and R puts the drone back over the last ground it flew over.
After a crash into a wall the drone slides off or drops and you fly on;
upside down on the ground, flip it with turtle mode or press R. A drone that
goes through a thin surface (a platform, a roof) is put back on the side it
came from.
On Torrent, F9 gets you off first, then launches.

## Limitations

- The Haligtree, Farum Azula, Enir-Ilim and a few smaller places can't be
  flown into from outside: launch inside them. The Ashen Capital can't be
  flown out of: press Y.
- The other legacy dungeons need one of their sites of grace lit. They load
  as you arrive, and for a second or two the drone may pass through walls.
- Some castles have invisible walls, and out of bounds can be missing
  collision.
- Landing where a fall would kill you, such as Stormveil's roofs, kills your
  character.

## Troubleshooting

`libfpv\libfpv_eldenring.log` has the mod's and libfpv's log of the last
session. Include it in bug reports, with F8 > About > "Copy build info".

## Build from source

### Prerequisites

- Windows 10 or 11, x64
- Rust 1.88 or newer with the MSVC target
- Visual Studio 2022 or its Build Tools
- Git

### Get the source

```
git clone https://github.com/ecmjohnson/elden-ring-fpv
cd elden-ring-fpv
```

### Get libfpv

```
tools\fetch_libfpv.ps1
```

This unpacks what the mod needs from libfpv's
[v1.14.0 release](https://github.com/hammerill/libfpv/releases/tag/v1.14.0)
into `bin\libfpv-1.14.0\`.

### Build the mod

```
cargo build --release
```

The output is `target\release\libfpv_eldenring.dll`. The first build
downloads and compiles the dependencies and takes a few minutes; later
builds take under a minute.

### Get a Mod Engine

Unpack one of these next to the `elden-ring-fpv` folder, under the folder
name that the scripts in `tools\` assume:

- Mod Engine 3 (the default): `me3-windows-amd64.zip` from
  [its releases](https://github.com/garyttierney/me3/releases), so that
  `..\me3-windows-amd64\bin\me3.exe` is there
- Mod Engine 2: `ModEngine-2.1.0.0-win64.zip` from
  [its releases](https://github.com/soulsmods/ModEngine2/releases), so that
  `..\ModEngine-2.1.0.0-win64\launchmod_eldenring.bat` is there

### Install into Mod Engine and start the game

```
tools\deploy.ps1
tools\launch.ps1
```

`deploy.ps1` builds the mod, copies it with libfpv into
`..\me3-windows-amd64\libfpv\` and puts `elden-ring-fpv.me3` next to that
folder; close the game first. `launch.ps1` starts the game with
`elden-ring-fpv.me3`.

Both take `-ModEngine <folder>` for another folder, of either Mod Engine:

```
tools\deploy.ps1 -ModEngine ..\ModEngine-2.1.0.0-win64
tools\launch.ps1 -ModEngine ..\ModEngine-2.1.0.0-win64
```

With Mod Engine 2, `deploy.ps1` adds the mod to `config_eldenring.toml`,
and `launch.ps1` starts the game with `launchmod_eldenring.bat`.

## License

MIT (`LICENSE`). libfpv's client is MIT or GPL-3.0; `libfpv-server.exe`,
the fonts, the presets and the drone model are GPL-3.0 (source on libfpv's
release page). See `THIRD_PARTY_NOTICES.md`.
