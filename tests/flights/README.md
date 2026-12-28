# Flight plans (system tests)

Scripted flights in the running game, checked against the mod's log. Run
them with `tools\systest.ps1` (local only: it needs the game, Mod Engine 3
or 2 and the test save). The unit tests (`cargo test`) don't use them.

The plans are in two sets, `core` and `extended`, and in each by type (what
they test): `core/physics/F04-walls.txt`. Every plan is listed below.

```powershell
tools\systest.ps1                  # the core set: about an hour
tools\systest.ps1 -Set extended    # the others
tools\systest.ps1 -Type physics    # one type, of both sets
tools\systest.ps1 -List -Set all   # lists every plan and its minutes; no game
```

Each file is an `autotest.txt` script (`docs/TESTING.md`) with header lines
for the runner, which the mod reads as comments:

| Line | Meaning |
|---|---|
| `;! title <text>` | what the plan tests |
| `;! expect <regex>` | some log line of this plan matches it (in order of the file: each match comes after the previous one) |
| `;! forbid <regex>` | no log line of this plan matches it |
| `;! timeout <s>` | the script must finish this long after it is loaded (default 180) |
| `;! minutes <n>` | how long the plan takes, when its lines don't tell (laps) |
| `;! request_save <s>` | the runner writes `save.request` (the game saves) this long after the script is loaded |
| `;! status proven\|untried` | `untried`: the route is from notes, not yet run as written |
| `;! save <text>` | the plan needs a save of another state than the usual one (`<text>` says which): it is left out, unless the runner is given one with `-Save <file>`, and then only such plans fly |
| `;! ini <key> = <value>` | the plan needs this in `libfpv_eldenring.ini` (read at the game's start): it runs after the others, in a game session of its own per set of `ini` lines; the folder's ini is put back afterwards |
| `;! libfpv <key> = <value>` | the same for libfpv's own settings (`%APPDATA%\libfpv\settings.json`, what F8 changes) |

## Core plans

They cover the mod's features, each by as few plans as it takes, in about
an hour. Run all of them after a change to what the mod does in the game.
When a new feature's plan makes them longer than that (`-List` adds up the
minutes), move the plan that the others cover best to `extended`.

| Plan | What it tests | File |
|---|---|---|
| F01 | Launch, arm, climb, hover, disarm, land with F9 | [`core/basics/F01-smoke.txt`](core/basics/F01-smoke.txt) |
| F02 | The FPV, chase and line-of-sight views; the drone model and its shadow | [`core/basics/F02-views.txt`](core/basics/F02-views.txt) |
| F03 | The stand-in pilot: made, posed, hidden at the landing, used again on a second flight | [`core/basics/F03-stand-in.txt`](core/basics/F03-stand-in.txt) |
| F04 | A drone pressed against a wall by its thrust is let go | [`core/physics/F04-walls.txt`](core/physics/F04-walls.txt) |
| F05 | A hard hit at speed, its damage, and repair | [`core/physics/F05-damage.txt`](core/physics/F05-damage.txt) |
| F06 | 2 km low and fast over Limgrave: the land loads ahead of the drone | [`core/world/F06-streaming.txt`](core/world/F06-streaming.txt) |
| F07 | A drone moved under the ground is put back | [`core/physics/F07-tunnel-guard.txt`](core/physics/F07-tunnel-guard.txt) |
| F08 | Into the sea: drag, a broken prop, repair above the water | [`core/physics/F08-water.txt`](core/physics/F08-water.txt) |
| F09 | Mt Gelmir's lava burns the props | [`core/physics/F09-lava.txt`](core/physics/F09-lava.txt) |
| F10 | A spirit spring lifts an idle drone | [`core/physics/F10-spirit-spring.txt`](core/physics/F10-spirit-spring.txt) |
| F11 | Saves are held back during a flight, and made again after the landing | [`core/game/F11-saves.txt`](core/game/F11-saves.txt) |
| F12 | A landing from 20 m after a 1 km jump, with no fall damage | [`core/physics/F12-landing-rules.txt`](core/physics/F12-landing-rules.txt) |
| F13 | From Limgrave into Liurnia: the game's region changes with the drone | [`core/world/F13-regions.txt`](core/world/F13-regions.txt) |
| F15 | Stormveil: in by its doors, out to the east | [`core/dungeons/F15-stormveil.txt`](core/dungeons/F15-stormveil.txt) |
| F16 | Leyndell, the Ashen Capital: in by a touchdown | [`core/dungeons/F16-leyndell.txt`](core/dungeons/F16-leyndell.txt) |
| F17 | Raya Lucaria: in, and out at its west door | [`core/dungeons/F17-raya-lucaria.txt`](core/dungeons/F17-raya-lucaria.txt) |
| F22 | Shadow Keep, in the Realm of Shadow: in and out | [`core/dungeons/F22-shadow-keep.txt`](core/dungeons/F22-shadow-keep.txt) |
| F26 | Y: back to the launch spot, from nearby and from 3.3 km away | [`core/basics/F26-return.txt`](core/basics/F26-return.txt) |
| F27 | Y from the open land back to a launch spot inside Stormveil | [`core/dungeons/F27-return-to-a-dungeon.txt`](core/dungeons/F27-return-to-a-dungeon.txt) |
| F93 | Y from inside Stormveil back to The First Step; before that, down on the ground at the castle's gate | [`core/dungeons/F93-home-from-a-dungeon.txt`](core/dungeons/F93-home-from-a-dungeon.txt) |
| F28 | The keys as a player presses them: F9, C, R, Y | [`core/basics/F28-keys.txt`](core/basics/F28-keys.txt) |
| F29 | Quads switched in flight: analog, digital, a whoop, a 7 inch | [`core/basics/F29-presets.txt`](core/basics/F29-presets.txt) |
| F30 | libfpv's F8 overlay on foot and in flight: the game gets no clicks | [`core/game/F30-overlay.txt`](core/game/F30-overlay.txt) |
| F31 | Settings from the ini: no video feed, no sound, the carry height | [`core/game/F31-settings.txt`](core/game/F31-settings.txt) |
| F32 | The F8 overlay on foot: the game gets no keys | [`core/game/F32-overlay-keyboard.txt`](core/game/F32-overlay-keyboard.txt) |
| F34 | libfpv's collision view in each view, fast enough to fly in | [`core/game/F34-collision-view.txt`](core/game/F34-collision-view.txt) |
| F35 | F: the goggles off at the launch spot, and back to the drone | [`core/game/F35-pilot-view.txt`](core/game/F35-pilot-view.txt) |
| F36 | F and Y from 3.3 km away | [`core/game/F36-far-goggles.txt`](core/game/F36-far-goggles.txt) |
| F95 | A replay of the last flight, in every view, paused and faster; the drone waits and flies on | [`core/game/F95-replay.txt`](core/game/F95-replay.txt) |
| F96 | A replay from 3.7 km away, recorded in other coordinates; F9 stops it | [`core/game/F96-replay-far.txt`](core/game/F96-replay-far.txt) |
| F97 | A replay's free camera by keys and mouse, F and Y in a replay, and the ghost | [`core/game/F97-replay-free-camera.txt`](core/game/F97-replay-free-camera.txt) |
| F108 | No "Touch grace" along the bottom in a flight right over a grace | [`core/game/F108-prompts.txt`](core/game/F108-prompts.txt) |
| F37 | An explosion breaks the props; one farther off only pushes the drone | [`core/physics/F37-blasts.txt`](core/physics/F37-blasts.txt) |
| F38 | Enemies' hits on the stand-in break the props | [`core/physics/F38-hits.txt`](core/physics/F38-hits.txt) |
| F39 | The game's collision meshes: loaded ahead of a fast flight, the same as the game's rays | [`core/physics/F39-mesh.txt`](core/physics/F39-mesh.txt) |
| F42 | The drone rides Shadow Keep's storehouse lift, 80 m each way | [`core/physics/F42-lift.txt`](core/physics/F42-lift.txt) |

## Extended plans

There is no limit to these: a feature again in another place or another
way, bugs that were fixed and must not come back, and long sessions. The
plan for a fixed bug goes here, unless it tests a feature that no core plan
does.

| Plan | What it tests | Why it isn't core | File |
|---|---|---|---|
| F14 | A flight over the Realm of Shadow, from the Gravesite Plain | F22 and F42 fly there too | [`extended/world/F14-realm-of-shadow.txt`](extended/world/F14-realm-of-shadow.txt) |
| F18 | Volcano Manor: in and out; a landing refused with no ground under the drone | in and out as F17 | [`extended/dungeons/F18-volcano-manor.txt`](extended/dungeons/F18-volcano-manor.txt) |
| F19 | The Divine Tower of East Altus: in at its top, out by its bridge | in as F16, out as F17 | [`extended/dungeons/F19-east-altus-tower.txt`](extended/dungeons/F19-east-altus-tower.txt) |
| F20 | The Ruin-Strewn Precipice: in and out, down in its gorge | in as F22 | [`extended/dungeons/F20-precipice.txt`](extended/dungeons/F20-precipice.txt) |
| F21 | Belurat: in, and out by its west grace | in as F16 or F22, out as F17 | [`extended/dungeons/F21-belurat.txt`](extended/dungeons/F21-belurat.txt) |
| F23 | Midra's Manse, whose door is outside it: in and out | in and out as F22 | [`extended/dungeons/F23-midras-manse.txt`](extended/dungeons/F23-midras-manse.txt) |
| F24 | Five flights in a row: nothing grows | a long session | [`extended/soak/F24-soak.txt`](extended/soak/F24-soak.txt) |
| F25 | A flight that starts in the Haligtree, which can't be entered from the air | F27 and F42 start inside a dungeon too | [`extended/dungeons/F25-haligtree-launch.txt`](extended/dungeons/F25-haligtree-launch.txt) |
| F33 | The drone rides a walking mausoleum | on a moving surface as F42 | [`extended/physics/F33-mausoleum.txt`](extended/physics/F33-mausoleum.txt) |
| F40 | `mesh = 0`: libfpv's world by rays alone | a setting players don't need | [`extended/physics/F40-rays-only.txt`](extended/physics/F40-rays-only.txt) |
| F41 | From Shadow Keep's storehouse into the keep, out over the land, and Y back inside | a fixed bug: the game unloaded the storehouse around the drone | [`extended/dungeons/F41-storehouse.txt`](extended/dungeons/F41-storehouse.txt) |
| F94 | Y from inside Raya Lucaria to a launch spot 3.3 km away | F93 from nearer | [`extended/dungeons/F94-far-home-from-a-dungeon.txt`](extended/dungeons/F94-far-home-from-a-dungeon.txt) |
| F43 | Y when no step leads back to the launch spot: the game's own warp | a fixed bug's last way back | [`extended/dungeons/F43-warp-home.txt`](extended/dungeons/F43-warp-home.txt) |
| F100 | Leyndell, Royal Capital: out over its gate to the Altus Plateau, in over its west wall and out again | needs its own save | [`extended/dungeons/F100-royal-capital.txt`](extended/dungeons/F100-royal-capital.txt) |
| F101 | Y from inside the Royal Capital to outside its gate, and from outside back in | needs its own save | [`extended/dungeons/F101-home-from-the-royal-capital.txt`](extended/dungeons/F101-home-from-the-royal-capital.txt) |
| F107 | Y from inside Leyndell, the Ashen Capital, which nothing leads out of: the game's own warp to a grace by the launch spot | F93 from the one dungeon without a way out | [`extended/dungeons/F107-home-from-the-ashen-capital.txt`](extended/dungeons/F107-home-from-the-ashen-capital.txt) |
| F98 | A replay through Stormveil, watched from outside it: in and out with the character | F96 and F93 | [`extended/dungeons/F98-replay-in-a-dungeon.txt`](extended/dungeons/F98-replay-in-a-dungeon.txt) |
| F99 | A replay of a flight from an earlier start of the game (run it with another plan) | F96 moves the origin as a new start does | [`extended/game/F99-replay-next-session.txt`](extended/game/F99-replay-next-session.txt) |
| F44 | Around the walking mausoleum, over its roof, down its face and under its belly | for a film: F42 rides what moves | [`extended/showcase/F44-mausoleum.txt`](extended/showcase/F44-mausoleum.txt) |
| F45 | Through Raya Lucaria: a hall, its door, the bridge's arches, a dive into the gorge | for a film: F17 goes in and out | [`extended/showcase/F45-raya-lucaria.txt`](extended/showcase/F45-raya-lucaria.txt) |
| F46 | Between the arms of the creature hanging in Shadow Keep's storehouse, and a dive past it | for a film: F41 flies there | [`extended/showcase/F46-hanging-creature.txt`](extended/showcase/F46-hanging-creature.txt) |

### Tours through the dungeons

The autopilot flies them close past the walls, at 9 m/s at most, through the
rooms and courts that a drone can get into: over 80 % of each dungeon's
floor, in pieces of three or four minutes from its graces. A plan expects no hit, no
slow frames and as many rooms as there were. They aren't core because
F15-F17, F22 and F27 try the same things in a few minutes, and all of these
take three hours: fly them after a change to how the mod has the game load
or draw a dungeon (`-Type tours`), or the ones of a dungeon (`-Plan
'F47,F48,F49,F50'`).

| Plan | Through | File |
|---|---|---|
| F47 | Stormveil Castle, 1 of 4: 1.0 km, 33 rooms | [`extended/tours/F47-stormveil-1.txt`](extended/tours/F47-stormveil-1.txt) |
| F48 | Stormveil Castle, 2 of 4: 0.9 km, 16 rooms | [`extended/tours/F48-stormveil-2.txt`](extended/tours/F48-stormveil-2.txt) |
| F49 | Stormveil Castle, 3 of 4: 1.1 km, 34 rooms | [`extended/tours/F49-stormveil-3.txt`](extended/tours/F49-stormveil-3.txt) |
| F50 | Stormveil Castle, 4 of 4: 0.3 km, 7 rooms | [`extended/tours/F50-stormveil-4.txt`](extended/tours/F50-stormveil-4.txt) |
| F51 | Raya Lucaria, 1 of 3: 0.9 km, 26 rooms | [`extended/tours/F51-raya-1.txt`](extended/tours/F51-raya-1.txt) |
| F52 | Raya Lucaria, 2 of 3: 1.0 km, 33 rooms | [`extended/tours/F52-raya-2.txt`](extended/tours/F52-raya-2.txt) |
| F53 | Raya Lucaria, 3 of 3: 0.3 km, 10 rooms | [`extended/tours/F53-raya-3.txt`](extended/tours/F53-raya-3.txt) |
| F54 | Volcano Manor, 1 of 3: 1.0 km, 4 rooms | [`extended/tours/F54-volcano-1.txt`](extended/tours/F54-volcano-1.txt) |
| F55 | Volcano Manor, 2 of 3: 1.0 km, 20 rooms | [`extended/tours/F55-volcano-2.txt`](extended/tours/F55-volcano-2.txt) |
| F56 | Volcano Manor, 3 of 3: 1.0 km, 27 rooms | [`extended/tours/F56-volcano-3.txt`](extended/tours/F56-volcano-3.txt) |
| F57 | Crumbling Farum Azula, 1 of 6: 0.9 km, 16 rooms | [`extended/tours/F57-farum-1.txt`](extended/tours/F57-farum-1.txt) |
| F58 | Crumbling Farum Azula, 2 of 6: 1.0 km, 11 rooms | [`extended/tours/F58-farum-2.txt`](extended/tours/F58-farum-2.txt) |
| F59 | Crumbling Farum Azula, 3 of 6: 1.0 km, 18 rooms | [`extended/tours/F59-farum-3.txt`](extended/tours/F59-farum-3.txt) |
| F60 | Crumbling Farum Azula, 4 of 6: 1.0 km, 17 rooms | [`extended/tours/F60-farum-4.txt`](extended/tours/F60-farum-4.txt) |
| F61 | Crumbling Farum Azula, 5 of 6: 0.9 km, 21 rooms | [`extended/tours/F61-farum-5.txt`](extended/tours/F61-farum-5.txt) |
| F62 | Crumbling Farum Azula, 6 of 6: 0.4 km, 12 rooms | [`extended/tours/F62-farum-6.txt`](extended/tours/F62-farum-6.txt) |
| F63 | Miquella's Haligtree, 1 of 2: 1.0 km, 35 rooms | [`extended/tours/F63-haligtree-1.txt`](extended/tours/F63-haligtree-1.txt) |
| F64 | Miquella's Haligtree, 2 of 2: 0.1 km, 5 rooms | [`extended/tours/F64-haligtree-2.txt`](extended/tours/F64-haligtree-2.txt) |
| F65 | Elphael, Brace of the Haligtree, 1 of 2: 1.1 km, 29 rooms | [`extended/tours/F65-elphael-1.txt`](extended/tours/F65-elphael-1.txt) |
| F66 | Elphael, Brace of the Haligtree, 2 of 2: 1.1 km, 19 rooms | [`extended/tours/F66-elphael-2.txt`](extended/tours/F66-elphael-2.txt) |
| F67 | Leyndell, Ashen Capital, 1 of 4: 0.9 km, 25 rooms | [`extended/tours/F67-ashen-1.txt`](extended/tours/F67-ashen-1.txt) |
| F68 | Leyndell, Ashen Capital, 2 of 4: 1.0 km, 12 rooms | [`extended/tours/F68-ashen-2.txt`](extended/tours/F68-ashen-2.txt) |
| F69 | Leyndell, Ashen Capital, 3 of 4: 1.0 km, 20 rooms | [`extended/tours/F69-ashen-3.txt`](extended/tours/F69-ashen-3.txt) |
| F70 | Leyndell, Ashen Capital, 4 of 4: 1.2 km, 13 rooms | [`extended/tours/F70-ashen-4.txt`](extended/tours/F70-ashen-4.txt) |
| F71 | The Shaded Castle, 1 of 2: 0.9 km | [`extended/tours/F71-shaded-1.txt`](extended/tours/F71-shaded-1.txt) |
| F72 | The Shaded Castle, 2 of 2: 0.5 km | [`extended/tours/F72-shaded-2.txt`](extended/tours/F72-shaded-2.txt) |
| F73 | Caria Manor, 1 of 3: 0.9 km | [`extended/tours/F73-caria-1.txt`](extended/tours/F73-caria-1.txt) |
| F74 | Caria Manor, 2 of 3: 1.1 km | [`extended/tours/F74-caria-2.txt`](extended/tours/F74-caria-2.txt) |
| F75 | Caria Manor, 3 of 3: 1.0 km | [`extended/tours/F75-caria-3.txt`](extended/tours/F75-caria-3.txt) |
| F76 | Castle Morne: 1.0 km | [`extended/tours/F76-morne.txt`](extended/tours/F76-morne.txt) |
| F77 | Belurat, Tower Settlement, 1 of 2: 1.2 km, 22 rooms | [`extended/tours/F77-belurat-1.txt`](extended/tours/F77-belurat-1.txt) |
| F78 | Belurat, Tower Settlement, 2 of 2: 0.8 km, 17 rooms | [`extended/tours/F78-belurat-2.txt`](extended/tours/F78-belurat-2.txt) |
| F79 | Shadow Keep, 1 of 3: 0.8 km, 10 rooms | [`extended/tours/F79-keep-1.txt`](extended/tours/F79-keep-1.txt) |
| F80 | Shadow Keep, 2 of 3: 1.0 km, 11 rooms | [`extended/tours/F80-keep-2.txt`](extended/tours/F80-keep-2.txt) |
| F81 | Shadow Keep, 3 of 3: 0.8 km, 11 rooms | [`extended/tours/F81-keep-3.txt`](extended/tours/F81-keep-3.txt) |
| F82 | Shadow Keep's Specimen Storehouse: 0.7 km, 15 rooms | [`extended/tours/F82-storehouse.txt`](extended/tours/F82-storehouse.txt) |
| F83 | Shadow Keep's back gate: 0.7 km, 6 rooms | [`extended/tours/F83-backgate.txt`](extended/tours/F83-backgate.txt) |
| F84 | Enir-Ilim, 1 of 3: 0.6 km, 12 rooms | [`extended/tours/F84-enir-1.txt`](extended/tours/F84-enir-1.txt) |
| F85 | Enir-Ilim, 2 of 3: 0.7 km, 16 rooms | [`extended/tours/F85-enir-2.txt`](extended/tours/F85-enir-2.txt) |
| F86 | Enir-Ilim, 3 of 3: 0.8 km, 4 rooms | [`extended/tours/F86-enir-3.txt`](extended/tours/F86-enir-3.txt) |
| F87 | Midra's Manse: 0.3 km, 12 rooms | [`extended/tours/F87-midra.txt`](extended/tours/F87-midra.txt) |
| F102 | Leyndell, Royal Capital, 1 of 5: 0.8 km, 41 rooms (needs its own save) | [`extended/tours/F102-royal-1.txt`](extended/tours/F102-royal-1.txt) |
| F103 | Leyndell, Royal Capital, 2 of 5: 1.0 km, 9 rooms (needs its own save) | [`extended/tours/F103-royal-2.txt`](extended/tours/F103-royal-2.txt) |
| F104 | Leyndell, Royal Capital, 3 of 5: 0.8 km, 14 rooms (needs its own save) | [`extended/tours/F104-royal-3.txt`](extended/tours/F104-royal-3.txt) |
| F105 | Leyndell, Royal Capital, 4 of 5: 1.1 km, 19 rooms (needs its own save) | [`extended/tours/F105-royal-4.txt`](extended/tours/F105-royal-4.txt) |
| F106 | Leyndell, Royal Capital, 5 of 5: 1.0 km, 39 rooms (needs its own save) | [`extended/tours/F106-royal-5.txt`](extended/tours/F106-royal-5.txt) |

### Soaks: what grows in a long flight

Laps over the open world and to and fro through a dungeon, for the loading and
unloading of large regions and of rooms. At each point the mod's memory,
libfpv's, its server's and the game's are counted, and nothing may grow from
lap to lap (`docs/TESTING.md`, "Memory"). They take three hours: fly them after
a libfpv update, or a change to what the mod loads, draws or keeps
(`-Type soak`).

| Plan | Where | File |
|---|---|---|
| F88 | From The First Step over Liurnia and Altus up to the Mountaintops of the Giants, back over the sea and Caelid: 3 laps of 17 km | [`extended/soak/F88-soak-mountaintops.txt`](extended/soak/F88-soak-mountaintops.txt) |
| F89 | Round the west: the Weeping Peninsula, the sea, Liurnia, Mt Gelmir, Altus: 3 laps of 16 km | [`extended/soak/F89-soak-west.txt`](extended/soak/F89-soak-west.txt) |
| F90 | Round the Realm of Shadow: 4 laps of 10 km | [`extended/soak/F90-soak-realm-of-shadow.txt`](extended/soak/F90-soak-realm-of-shadow.txt) |
| F91 | Stormveil Castle, F47's path to and fro: 5 laps of 2.0 km | [`extended/soak/F91-soak-stormveil.txt`](extended/soak/F91-soak-stormveil.txt) |
| F92 | Enir-Ilim, F85's path to and fro: 6 laps of 1.4 km | [`extended/soak/F92-soak-enir-ilim.txt`](extended/soak/F92-soak-enir-ilim.txt) |

## Types

| Folder | What the plans test |
|---|---|
| `basics` | a flight as a player flies it: launch, views, the stand-in, keys, quads, Y |
| `physics` | the drone against the world: walls, hits, the tunnel guard, water, lava, spirit springs, landings, moving surfaces, lifts, explosions, enemies' hits, the game's meshes |
| `world` | the open world streaming around the drone: far flights, regions, the Realm of Shadow |
| `dungeons` | legacy dungeons: in and out from the air, launches inside, Y back into one |
| `tours` | through the rooms of the big dungeons, one after another: nothing in the way that isn't seen, floors and scenery loaded in time, no slow frames |
| `game` | the game's own systems around a flight: saves, the F8 overlay and input blocking, the ini, the collision view, the pilot view (F), the camera's long jumps |
| `soak` | long sessions: many flights in a row |
| `showcase` | acrobatics to film for the README (`docs/TESTING.md`, "Films and .gifs"): close past the walls, without a hit |

A new plan takes the next free number, whichever set it is in, and a line in
its table above. A new type is a new folder, also named in `$types` in
`tools\systest.ps1` (the runner refuses a plan in any other folder).

## Keys

`press <key> [hold]` in a plan makes the runner press the key for real
(held `hold` seconds, 0.2 by default), about a second after the mod logs the
line: the key goes to the game window as a player's does (the mod's window
procedure and key state, the game's DirectInput). Keys: F1-F12, A-Z, 0-9,
ESC, ENTER, SPACE, TAB, the arrows, LCLICK (the left mouse button near the
window's bottom left corner) and WHEEL (one notch down). The game window
comes to the front for each press.

## Coverage

`tools\systest.ps1 -Coverage` builds the mod with coverage instrumentation
(cargo-llvm-cov must be installed), asks the mod for its counters after each
plan and at the end of each session (`coverage.request`), and writes
`coverage.txt` (per source file: regions, functions, lines the plans ran)
next to the summary. 2026-12-19: F01-F27, 80 % of the functions and 79 % of
the lines of the debug-tools build; F01-F32, 82 % and 81 %.

On top of a plan's own lines the runner checks, for every plan:

- no `panicked`, `LAYOUT MISMATCH` or `can't read` (a script line the mod
  didn't understand);
- as many `FLIGHT ENDED` lines as `LAUNCH` lines;
- `HUD option restored` after every flight;
- the game still running at the end;
- for a plan with a `warp`: the character at the start (below), and no
  failed warp.

Plans run in the order of their names, one game session for all of them:
the mod picks up the next script 25 s after the previous one ends. Each
plan starts with a `warp` so that it doesn't depend on where the previous
one ended, nor on the save's last grace rested at. The mod holds the
script's clock after a `warp` until the character has stood in that
grace's map for 3 s (the game's spawn point there can be hundreds of
metres from the row's position), at least 25 s after the warp ("autotest: at the
start"), then goes on 1 s before the script's next line. When the game
lands the character elsewhere it warps again (3 tries), then logs "the
warp to grace N failed". The runner adds 60 s to such a plan's timeout.
Plans with `set` lines set the switches back before `stop` (switches last
for the game session).

The test save must be past Farum Azula (Leyndell is the Ashen Capital; the
Royal Capital's plans, F100-F106, need another one, from before it: `-Save`)
with Shadow of the Erdtree's graces lit (F14, F21-F23, F41-F43, F108). The starts:
`warp 61423601` (The First Step, m60_42_36: the Limgrave plans),
`61464000` (the Gravesite Plain, m61_46_40), `100000` (Stormveil) and
`150000` (the Haligtree) land at their graces. `69484500` (m61_48_45)
never does: the game takes the character to the last grace rested at
instead (`set dump_graces 1` lists the rows). Stormveil's other rows
(100001-100008) land where 100000 does, and Liurnia's 62354600 lands at
the last grace rested at: F33 starts at The First Step and `goto_at`s the
drone to Liurnia's walking mausoleum (the save must have it alive, north-east
of the Academy).
