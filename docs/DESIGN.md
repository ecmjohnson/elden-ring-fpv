# Design

## Loading

Mod Engine loads `libfpv\libfpv_eldenring.dll` at startup, before the game
window exists: Mod Engine 3 by a `[[natives]]` entry of a profile
(`elden-ring-fpv.me3`), once the game's main has started, Mod Engine 2 by
`external_dlls` in `config_eldenring.toml`. Nothing else differs for the
mod, but for one thing: Mod Engine 3 0.14.0 no longer makes the folder it
caches the game's archive headers in, `%LOCALAPPDATA%\garyttierney\me3\cache`, and the game
crashes without it as it opens its archives, right after the mods are loaded.
So `DllMain` makes the folder if Mod Engine 3 is there and it isn't. Then it
only starts a boot thread, which:

1. opens the log, reads `libfpv_eldenring.ini`, checks `eldenring.exe` is
   2.7.2.0 (else the mod stays inactive and tells the player in a message
   box: the addresses it uses are that version's), and puts the lock on
   the game's table of ciphers (`src/ciphers.rs`, "The flight");
2. loads `libfpv.dll` from its own folder (`LoadLibraryExW` with the full
   path), so Windows never searches the game folder for it;
3. waits for `CSTaskImp`, registers the mod's tasks in the game's frame;
4. installs the cursor-lock, DirectInput and save-file detours and the
   DirectX 12 hooks; one that fails is logged and the others go on.

The libfpv struct sizes are checked against the header's as the mod is
built (`src/fpv.rs`): bindings that differ don't compile.

libfpv itself is initialised at the first frame in game (`fpv_global_init`
in the main task), with `%APPDATA%\libfpv` as its data folder.

## A frame

| Task group (in frame order) | What the mod does |
|---|---|
| `SystemStep` | blocks or releases the game's pads (`allow_polling`); the drone's map block back on the player |
| `GameMan` (after EndShiftWorldPosition) | samples the character: a world shift since the last frame's end becomes a change of offset |
| `ChrIns_PrePhysics` | pads again; the flying character's flags and the map block before physics |
| `ChrIns_PreBehaviorSafe` | the dismount request when F9 is pressed on Torrent |
| `ChrIns_PreClothSafe` (after physics) | requests (F9, overlay buttons, autotest), launch, the game's meshes near the drone for libfpv, `fpv_drone_tick` (libfpv's rays run here, on the game thread), carry the character, write the camera |
| `DrawParamUpdate` (after CameraStep) | write the camera again: CameraStep rebuilds it every frame; the far plane held short after a long jump of the camera |
| `SoundPlayLimitterUpdate` (before BeginShiftWorldPosition) | samples the character for the shift |
| Present (DX12 hook, same thread) | keys and mouse to libfpv, then the lens pass, the OSD and the overlay on the back buffer |

## Settings

`libfpv\libfpv_eldenring.ini` is optional; `src/config.rs` reads it at
boot. A switch is 1 or 0 (on/off, yes/no and true/false work too); a value
that doesn't read keeps the default. Debug-tools builds read more keys (`docs/TESTING.md`).

```ini
lens = 1           ; 0: no fisheye
audio = 1          ; 0: no drone sound
carry_height = 1.0 ; metres between the hidden character's feet and the drone
force_block = 1    ; the map block follows the drone (0: collision goes missing far out)
mesh = 1           ; libfpv has the game's collision meshes as triangles (0: rays for everything)
unpin = 1          ; a drone pressed against a wall or a ceiling by its own thrust slides off
video_feed = 1     ; 0: no analog noise or camera resolution, even if F8 has them on
```

libfpv keeps its own settings (radio mapping, Betaflight tune, presets) in
`%APPDATA%\libfpv`, shared with other libfpv games.

## Coordinates

Havok space: metres, Y up, X east, Z north, left-handed. libfpv is
configured with `FPV_COORDS_Y_UP_LEFT_HANDED` and 1 unit per metre, so
its forward (GPS north) is +Z, north. libfpv position = Havok + offset
(`src/world.rs`); the offset changes only when the game re-bases Havok
space.

## The flight

- Launch: the drone goes 2 m ahead of the character along the camera's
  heading, on the ground found by one ray down, or less far where a wall is
  in the way or the frame has no room: no rock within 0.35 m around it, down
  to the props' height, and ground under all of it. (libfpv knows the ledges
  beside the drone from the triangles: one within the props' reach, 17 cm,
  catches a prop at the take-off and flips the drone, `collision_lab::ledge`.)
  Where no spot has that much, room at the camera's height is enough. The
  game's HUD option is saved and set to Off. Its prompts ("Touch grace")
  aren't the HUD's: `src/prompts.rs` holds them back.
- Each frame: the camera is written from `frame.camera` with the FOV
  redone for the screen's aspect. libfpv's pilot (the RC and video links,
  GPS home) is at the launch spot, 1.6 m over the character's feet there.
- The stand-in (libfpv's, F8 > Fly > Pilot: on, 20 m, back at 10 m by
  default): within its distance the character is itself at the launch
  spot in the piloting pose (`pilot::Poser`), its input blocked. Beyond
  it the character stands in: invisible, no gravity, no map or capsule
  collision, no movement from input, put 1 m under the drone, so the world
  streams and the AI reacts around the drone, while a second character in
  its armour (`pilot::StandIn`) takes its place at the launch spot. Back
  within the return distance the character is carried home (as for Y) and
  is itself again. F takes the goggles off from either (the pilot view).
- Hits: while the character stands in at the drone, the HP the game takes
  from it is a hit on the drone (props damaged by 4 x the share of its
  maximum HP lost, 0.25 to 1), and the HP is put back every frame; drops
  under 1 % (poison, a fall's chip) aren't hits. libfpv ignores the damage
  when the player has prop damage off.
- Parked: a drone sitting on the ground for 0.5 s has the standing-in
  character standing on the ground under it every frame (not only at the
  touchdowns), so what the game wants a player standing on sees it there.
- Explosions (`src/blasts.rs`): the game's new bullets each frame; one that
  stands still, lives at most 3 s and hits 2 m around or more is a blast:
  `fpv_wind_add_blast` within 12 radii of the drone, 1 damage to every
  prop within its radius.
- Long jumps of the camera (Y or F from far away, back to the drone from
  the launch spot, the LOS view from far): the game's draw culling
  (`GXSG::GXDrawSceneJob`), on its first frames at a place it hasn't
  drawn from, can collect more than its pool holds, and the game panics
  ("Transaction failed"). After a jump of more than 250 m in one frame
  during a flight, the far plane is held at 1 m for at least 1 s and 30
  frames, and while the character still waits at the launch spot, then
  given back (`CamGuard`). The screen shows only the sky meanwhile (the
  game draws it past the far plane), like a short loading screen.
- The map block: the game decides which detailed collision to load from
  the player's `current_block_id`, which it takes from the ground the
  character stands on, so a carried character keeps the launch tile. The mod
  writes the overworld tile under the drone (m60, or m61 in the Realm of
  Shadow; 256 m tiles, tile-local coordinates centred, from the block at
  launch; legacy dungeons through
  WorldMapLegacyConvParam) at the frame's start and mid-frame, and the same
  tile as the character's `block_origin_override`: the game works the
  player's block out from the block origin each frame (exe 2.7.2.0:
  0x14065B1B0), so it then computes the drone's tile itself instead of
  putting the launch tile back. Everything that reads the player's block
  agrees, the per-map music and ambience (MapDefaultInfoParam) included.
- World collision, triangles (`src/mesh.rs`, `src/shapes.rs`): libfpv has
  the game's own collision meshes around the drone, those within 40 m of
  where it is and will be in a second (400 pieces of up to 2000 triangles
  at most, the nearest first). They are read from the game's Havok world in
  memory and agree with the game's own rays to 1 cm.
  - Which: the bodies on the layers the map's rays hit, by the game's own
    CSCollisionFilter table (some layers hold meshes in thin air that the
    rays pass). A slice of the body array is looked through each frame, all of
    it about three times a second, so maps that load and unload, and
    doors, are followed.
  - On the game's thread, within about half a millisecond a frame: a mesh
    not seen before is copied as it is in memory (ReadProcessMemory: a wrong
    address is no mesh, never a crash). A worker thread decodes the copy,
    cuts it into pieces and gives libfpv one piece at a time, each a surface
    object (`fpv_surface_object_create`).
  - Why not one `fpv_static_surfaces_load`: libfpv keeps its world
    locked while it takes triangles, and the next tick waits for that on the
    game's thread, whichever thread loads. 400,000 triangles at once are a
    hitch of 100 ms, in pieces the worst tick is 1 ms
    (`collision_lab::loading`). It would also be all of them again each
    time the drone has flown on.
  - libfpv's collision view (F8 > Camera & sound > Show collision) projects,
    cuts and sorts all these triangles on the CPU for every frame of the
    game's: at The First Step's 142,000, about 80 ms in the FPV view, whose
    lens bends every edge, 90 ms there with the drone lying on the ground
    (the triangles right at the camera cost the most), and 28 ms in the
    chase view (`collision_lab::view`). Its sliders have no API. So once
    the overlay draws more than 100,000 vertices (libfpv's menu alone draws
    5000), until the view is off:
    - libfpv gets the pieces nearest the drone only, down to 4 m of its
      way, with rays for the rest; when it draws few, the distance grows
      back to 40 m within about 12 s (`mesh::drawn`);
    - its overlay gets a display of 480 lines, stretched over the picture
      (`input::overlay_display`): libfpv cuts a triangle finer the more
      pixels it has. The view's lines and its legend are larger for it. Not
      while the menu is open.

    That leaves 2 to 5 ms in the lab, and 9 to 14 with the drone lying on
    the ground. In the game (F34, 2560x1440) the whole flight runs at 47
    fps with the view on, 59 on rays and 14 with all the triangles; about
    22 in the FPV view of a drone lying on rocks, about 20 while the menu is
    open.
  - Moving surfaces: a body whose pose changes (lifts, doors, the walking
    mausoleums) takes its pieces along (`fpv_surface_object_move`, every
    frame until it has stood still for half a second), and libfpv carries a
    drone that rests on it. What can move, or was seen to, is of a material
    of its own (`FPV_MATERIAL_CARRIES`, `mesh::CARRIES`): the drone doesn't
    slide on it, as the game's characters don't. A lift can be two bodies,
    the plate's mesh and a plain slab on it that goes half a frame ahead: a
    ray that hits the second is a miss while libfpv has the triangles of
    the first (`mesh::covers_with`). Else a drone a few centimetres into
    the plate would meet a surface libfpv knows no speed of yet, one that
    stands still. The game's re-basing changes no pose in libfpv's frame.

    libfpv guesses whether a host moves its surfaces before or after its
    tick (its D39): by which of the two frames' times makes their way
    smooth. The game's frames are all told as 1/60 s long, and then both do:
    the guess changed every few seconds, and each time a lift at 13 m/s
    jumped by 0.22 m, at times up into the drone on it, which flew up to
    2 m off. So while something moves, libfpv is told of frames that are in
    turn 0.25 ms longer and shorter, and the pieces are put where they are at
    those times (`mesh::uneven`): the drone then stays within 0.1 m of its
    place on the plate (`collision_lab::lift`, and rides recorded in the
    game and played back to libfpv).

    When the game's frames falter, a lift can go 1 m in one of them, which
    is a teleport to libfpv: then the plate is over the drone that sat on
    it. A drone with more than 0.5 m of what it sat on in the last 2 s over
    its centre is put back on top (`flight.rs`, `swallowed`).
- World collision, rays (`src/rays.rs`): for what is no mesh (boxes,
  capsules, cylinders, hulls, compounds: 1 to 5 % of what rays hit), what
  isn't loaded yet and what is far, libfpv's rays are Havok rays against
  the map's collision, with a normal from two more rays beside each. A ray
  that hits a triangle libfpv has is answered as a miss: libfpv finds that
  one itself. With `mesh = 0` rays answer for everything. Havok's
  test is two-sided (a ray from under the ground hits it), so a ray that
  starts inside rock hits the rock's back. libfpv casts rays from each arm's
  sphere near a surface; a ray whose origin the drone's centre can't see
  (behind a surface) is answered as a miss, so a prop dipped into rock
  doesn't make planes that face into it.
- Moving surfaces by rays: each ray is the game's own Havok query, built and cast
  by the mod (`hknpWorld::castRay` with the query and collector
  `CSPhysWorld::cast_ray` uses, `game::hknp`), so it knows the body it hit.
  Every hit body's transform (its pose, the same for every ray of a tick)
  goes to libfpv through `fpv_world_set_raycast_callback_ex`, its id the
  body index + 1. libfpv carries a drone resting on a body whose pose
  changes: bodies with a motion of their own, and those the game moves by
  their transform (the walking mausoleums; `CARRIES` while they move).
- Through a surface: when the drone's centre crosses map collision between
  two frames (a turtle flip took it through a platform), it goes back to
  where it was with only its speed along the surface (`fpv_drone_reset`
  plus `fpv_drone_push`). After any teleport the check waits for a frame
  that shows the drone at its new spot. Not for a surface on the move: libfpv
  shows the drone where it was some milliseconds ago and the game draws a
  lift's plate where it is now, so at 13 m/s the plate can be over the
  centre of a drone that sits on it. Put back for that, the drone fell
  behind a lift going down, and through the plate of one going up. On
  triangles none of 240 flights at 10 to 50 m/s into a plate and rock got
  through (2 of 240 on rays; `collision_lab::tunnel`), but the check stays:
  for what isn't triangles, and for a mesh that comes or goes around the
  drone.
- Water and lava (`src/water.rs`): both are map floors; what a floor is
  made of is its HitMtrlParam row, which the game sets on the character
  when it touches the floor. The touchdowns (`flight.rs`) read it, and
  under 3 m they come every 0.1 s and every 2 m of travel. Water is
  shallow: its surface is a few tens of centimetres over the floor (by the
  row's foot effect height); under it the drone is held back and each prop
  under it takes 1 damage per second. Lava stays solid; props within
  0.3 m of it take 2 per second.
- Pressed against a wall (`src/pinned.rs`): after a crash the quad often
  lies with its props facing the rock. Every motor then pushes its own
  corner into it, friction holds the drone, the flight controller can't
  tilt it and winds up, and air mode keeps the motors high even at zero
  throttle: it stayed there for good. While its props face a wall or a
  ceiling within 15 cm and it is nearly still, the thrust that presses it
  in is taken back each frame (`fpv_drone_push`, 1.25 times the
  acceleration into the surface, after a 0.3 m/s kick). It then slides off
  or drops, and the flight controller can turn it away. The push needs the
  quad's mass: a least-squares fit of the thrust against the acceleration
  along the quad's up, in free flight with nothing within 0.6 m (0.55-0.57
  kg for the 5" Freestyler). Floors are left alone: on its back on the
  ground is for turtle mode.
  Triangles don't do without it: of 720 crashes into rock and a flat wall
  the drone stays on the wall in 2 % with it (4 % on rays), and in 14 %
  without it (`collision_lab::walls`, on the real libfpv).
- Legacy dungeons (`src/legacy.rs`, the entry steps in `src/flight.rs`):
  the game takes the collision the character stands on
  (ChrIns+0x2C8) as the map it is in, and updates it only when the
  character touches a floor with gravity on. The mod puts the hidden
  character down for a frame or two where the game needs it, then carries
  it on with the drone:
  - touchdowns: every 0.5 s on the ground under the drone (within 200 m,
    after 10 m of travel), so the map, region and music follow the drone.
    Floors and buildings have two collisions, a detailed one (what is seen,
    and what the drone hits) and a coarse one (what characters stand on),
    which can be metres apart where no player walks: the touchdown is on
    the coarse one (`RAY_FILTER_WALK`), or the game takes no notice of it.
    That matters for the drone too, as only the buildings of the
    character's room, and of floors within 15 to 25 m of it, have their
    detailed collision; the others have the coarse one alone, with walls
    where none are seen;
  - door: over a dungeon the game hasn't loaded, on a floor in front of it
    that makes the game load it. The doors are built in (`legacy.rs`): the
    game's own map data marks them, as ConnectCollision parts in the
    overworld tiles' MSBs (`msb.rs` reads the MSBs the game has in memory),
    and one point on each was measured in game with `hit_scan`. A door is
    matched to its tile ignoring the tile's variant byte (Leyndell's
    tiles are m60_45_52_16 and the like after Farum Azula). Doors are
    still learned for a dungeon with none built in (the game loads it
    right after a touchdown; `libfpv_eldenring_legacy.txt`);
  - entry: over a loaded dungeon (the outline of its graces plus 90 m), on
    the floor at its nearest lit grace above ground, until the game takes
    the dungeon's floor. The grace has an object of its own that lies some
    centimetres over that floor, and a character on it is still outside for
    the game: so it stands up to 3 m beside it, on the dungeon's floor. While
    in it, touchdowns only where the floor under the drone is the dungeon's
    own: over it also lies the overworld's stand-in model, which would take
    the character out again. Before the
    first grace, and after every second one that came to nothing, a
    touchdown under the drone if one is due: its own floor may be the
    dungeon's;
  - rooms (`src/rooms.rs`): in a dungeon the game draws, every frame, by
    the floor the character stands on. Each floor has the bit of its room
    (256 bits, at +0xf0 in a map collision's HitIns, +0x48 in an asset's
    CSWorldGeomHitIns), and each piece of the map lists the rooms it is
    seen from; what is loaded follows the character's copy (ChrIns+0x27c).
    A drone is in the next room within a second and sees several at once
    from the air, so the floors under it, along its next 3 s and up to 75 m
    ahead in its view get each other's bits until 4 s after they were last
    found, and their own back then, at the flight's end and in the pilot
    view. While the character stands on an asset (a roof, a bridge; in
    Belurat and Enir-Ilim every floor there is), the game draws by the
    map's own floor that the asset's part names, which is of the same room:
    so the map's floors of these rooms get the bits as well. They stand in
    one array by their numbers (HitIns, 0x368 bytes each), found by the
    body of any of them. (All rooms of Raya Lucaria at once: 30 frames a
    second, and in Belurat low-detail stand-ins over the real buildings);
  - exit: 130 m out, touchdowns anywhere again; with no ground under the
    drone, an overworld grace near the drone or one of the dungeon's doors,
    once their tile is loaded. Until then the anchor: the character in the
    dungeon at one of its ways out, because in a dungeon the game loads
    only the overworld by the way out next to the character. Of a dungeon's
    doors and graces mostly a single one is such: the known ones
    (`legacy::exits`) come first, then the others, nearest the drone first,
    2.5 s each. (Leyndell, Royal Capital: inside its main gate; none of its
    graces is one.) The Ashen Capital loads no overworld at all. Maps the game
    loads only from inside another dungeon (Enir-Ilim from Belurat, Shadow
    Keep's m21_01 and m21_02 from the keep) are no dungeons to the drone
    (`legacy::is_dungeon`): a character in one would have no way out;
  - a flight that starts in such a map: touchdowns only, no steps, so the
    character stays on the floors under the drone, also where those lead
    down into the dungeon. The storehouse (m21_01) has a way out and back
    in (`legacy::inner`). In a dungeon the game loads a map by the floor
    the character stands on: on the storehouse's upper floors it unloads
    the keep, on the first floor it loads it again, and by the foot of the
    lift in the keep it loads the storehouse. So the character goes to the
    first floor when the drone is outside with no ground under it, and to
    the foot of the lift when the drone is back in the storehouse's rooms
    (around its graces) or it goes home to a launch spot in there. Going
    home from the overworld it may enter the keep there too.
  - parked: with the drone on the ground, the character stands under it. On
    the overworld's ground by a dungeon it stays out there, without another
    entry: in the dungeon the game would unload that ground. On a distant
    view's floor over the dungeon it is in, it isn't put on that, which
    would take it out.
  A place that doesn't work is left alone for 10 minutes (some graces have
  none of the map's own floor around them). The mod writes overworld tiles as the
  player's block throughout (`legacy_block` test switch).
- Two overworlds: the Lands Between (m60) and Shadow of the Erdtree's
  Realm of Shadow (m61), on the same tile grid. A flight's world is the
  overworld of its launch block, or of its dungeon's
  WorldMapLegacyConvParam rows (the DLC's dungeons convert to m61); its
  global positions, forced blocks, graces, dungeons, doors and springs
  are that world's (`maps::is_world`, `maps::world_of`).
- Spirit springs (`src/springs.rs`): the MountJump regions (type 46) of
  the loaded tiles' MSBs, with the jump height the game gives Torrent,
  passed to libfpv as JET wind sources blowing straight up (outlet 5 m,
  20 + 0.3 x height m/s, at most 45). Newly loaded overworld tiles are
  read once a second; the springs within 300 m of the drone, nearest
  first, go to libfpv.
- Saves (`src/saves.rs`): KernelBase's CreateFileW, CreateFile2,
  MoveFileExW, ReplaceFileW, CopyFileW and DeleteFileW are detoured. While
  a flight runs, a write to a save in the game's `EldenRing` folder (a
  `.sl2`, or anything in an account's own folder there: Mod Engine 3's
  `savefile` can give the save any name)
  opens `libfpv_eldenring_flight.sl2` next to the DLL instead, and the
  backup rotation (delete `.sl2.bak`, copy `.sl2` to it) reports success
  without doing anything. So a game stopped mid-flight loads at the
  launch. The landing's save request is the first real save again.
- One thread at a time at the game's table of ciphers (`src/ciphers.rs`): for
  every encrypted file it opens and every part of a save it writes, the game
  enters the cipher in OpenSSL's table of names (`EVP_add_cipher`), which all
  threads share without a lock. The main thread does it for the map's
  archives, thousands of times in a flight; a worker does it for the saves.
  Two at once can free a block of the game's heap twice, and the game crashes
  much later, somewhere else. The game has that fault without the mod, but a
  flight loads far more than a walk does, and the mod asks for a save after
  each landing. So the mod detours the one function that writes to the table
  (OpenSSL's `OBJ_NAME_add`, checked by its first bytes, and in another version
  of the game looked for by them) with a lock around it, before the game opens
  its first file.
  The log tells each time a thread had to wait.
- No death while carried: `WorldChrManDbgFlags.player_no_dead` for the
  flight. What a flight changed (HUD option, the flag) is written to
  `libfpv_eldenring.flight` and put back at the next start if the game stopped
  mid-flight.
- End (F9): one ray down from the drone (up to 1.5 km). The character is
  pinned on the ground for 20 frames with gravity still off, then
  everything is restored (flags, gravity multiplier, HUD option, camera).
  Over the void F9 refuses; R and the test cleanup use the last ground the
  drone flew over.
- A flight whose player has left the game for a second (quit to the title
  from the pilot view, a loading screen) ends; the character is put right
  if it comes back.
- Return (Y): the drone is put 1 m over the launch feet and held there
  (reset whenever the sticks move it), and the flight's own steps load
  what the launch spot needs: touchdowns in the overworld; out of a dungeon
  the way out first, however far it is from the launch spot (the game loads
  no overworld while the character stands in some of them), with the 30 s
  below counted from there; and for a launch in a legacy dungeon the game
  has unloaded since, its door and then its grace, as for a flight into
  it. The character lands as F9 does once a ray finds ground within 2 m of
  the launch feet and the character's collision is in the launch spot's map
  (that dungeon, or the overworld); at least 0.5 s, 3.8 s back into
  Stormveil from 350 m out.
  After 30 s it gives up, and at once in the Ashen Capital, which nothing
  leads out of. Launched in a dungeon or a cave, or with the character still
  in one: the game's own warp takes it to the lit grace nearest to the launch
  spot, of that map or that overworld (`maps::lit_grace_near`), and the flight
  ends with its loading screen. Otherwise, or with no lit grace there, it
  lands where F9 would have when Y was pressed.
- F (the pilot view, libfpv's `FPV_VIEW_PILOT`): the character goes back
  to the launch spot the way Y's return does, but the drone flies on: the
  carry code takes the launch spot as its anchor (the character carried
  there, the map-loading steps working for it) until its ground and map
  are loaded. Then the character is put down and restored (flags,
  gravity, HUD option, PlayerNoDead, the camera released), the stand-in
  hidden, `shared::PILOT_VIEW` set: the game's input is no longer blocked
  and the carry, the camera writes and the HUD hiding stop, while the
  drone keeps ticking. After CameraStep the game's camera is libfpv's
  listener and the drone model's camera (view 3 for the renderer: no lens,
  OSD or feed). F or F9 makes the character's spot the launch spot
  (`Flight.home`; `fpv0` stays the frame of `global_of`) and carries it
  with the drone again; Y ends the flight there; a jump of more than 50 m
  ends it. A drone more than 20 m under the last ground it flew over
  while the character is away (its ground unloaded) goes back onto it.
- R: repair and set upright where the drone is, moved out of any wall,
  floor or ceiling closer than 0.5 m, or half way between two closer
  together than 1 m. Only to a place in sight of where it lies, with ground
  no more than 1 m lower, or else straight up: a drone wedged between two
  rocks isn't taken round the end of one (behind the rocks is nothing, and it
  would fall out of the world), nor off a ledge. Inside rock, at the last
  spot the centre was in the open. Where it would land without the launch's room for
  the props (beside a low ledge, on the edge of one), the nearest spot
  within 0.6 m that has it.
- Respawn (libfpv's, in F8): the drone starts again where it was launched.
  libfpv holds it there for up to 10 s, until a ray finds the ground: the
  character is carried there with it, and the game loads it.
- The pilot at the launch spot (`pilot.rs`): a second character, made by
  WorldChrMan's debug character creator as a PlayerIns (the init data's
  enemy type byte at 1) from Varré's NpcParam and CharaInitParam rows, no
  AI, the CharaInitParam row dressed in the player's armour (unarmed) for
  the request and put back once it is made, the player's face data copied
  on. Each frame of a flight it is written at the launch spot (Havok, so it
  follows the world's re-basing), facing the launch heading, without
  gravity, collision or hits, and not drawn in the LOS view. The pose: a
  gesture animation (80020) asked for through the event module, held 0.8 s
  in by the behaviour module's animation speed at 0, while
  `FPV_DRONE_RADIO_ACTIVE` and the player's F8 > Fly > Pilot choice
  (`fpv_pilot_set_support(FPV_PILOT_POSE)`); let go, the gesture ends and
  the idle animation comes back. Landing hides it; the next launch shows
  it again. It is made again when the game has dropped it (it is looked
  up in `debug_chr_set` each frame) or the player's armour changed.

## In play

What the player sees, where "The flight" above doesn't say it:

- Views: FPV through the fisheye lens with Betaflight's OSD (analog, or
  libfpv's HD OSD), the game's HUD off; C switches to the chase and LOS
  views, with libfpv's quad5 model and its shadow (the shadow in FPV too).
- Near the launch spot the character holds the piloting pose while the
  radio is active (armed, or a stick moved in the last 3 s) and stands
  idle otherwise. Beyond the stand-in distance a figure in its armour
  stands at the launch spot; nothing can hurt it. With the stand-in off
  (F8 > Fly > Pilot) the character stays at the launch spot however far
  the drone flies, and the world far off doesn't stream around the drone.
- Enemies near the drone notice and attack it. Flying into a boss arena
  can start the fight, and landing there leaves the player in it.
- With the goggles off (F) the player has the game's camera, controls and
  HUD, hears the drone from where they stand and sees it from the game's
  camera. Travelling (a grace, a waygate) ends the flight.
- Prop damage (crashes, hits, explosions, water, lava) is off by default
  (F8 > Drone). The RC link and the analog video's range count from the
  launch spot; F8 > Drone (RC link) and F8 > Camera & sound (analog video
  noise) turn them off for long flights.
- R in water puts the drone just above the surface.
- F8 > Camera & sound > Show collision draws the drone's own collision, the
  game's meshes near it and the surfaces the rays find.

## Replays

libfpv records every flight and plays it back in F8 > Replay, during a
flight: the simulation is paused and `fpv_drone_tick` returns the
recording's frames, with `FPV_DRONE_REPLAY` set (`src/replay.rs`,
`src/flight/replays.rs`). They are drawn as live ones are, in every view.
What Elden Ring needs besides:

- **Coordinates.** libfpv's origin is another one after each start of the
  game ("Coordinates"). Before each tick the flight gives libfpv's recorder
  its `Place` (`fpv_record_host_data`): the map it was launched in with
  libfpv's origin in that map and in the overworld, the map whose floor the
  character is on, and the drone's height above the ground. A replay's frame
  is moved by the difference between its flight's origin and the present
  one's: by the map's own coordinates for two flights from one map, else by
  the overworld's. libfpv works out a replay's sound in the recording's
  coordinates, so the ear given to it is moved the other way.
- **The world.** The game loads its land around the character, so the
  character goes with the replayed drone as with the live one: the same
  touchdowns, dungeon steps and rooms. It can't be hit meanwhile, and the
  game's enemies neither move nor attack (`WorldChrManDbgFlags`).
- **Waiting.** When the replayed drone jumps more than 30 m in a frame (the
  start, a seek), the mod pauses the replay until the character is on a floor
  of the map it was on then and the ground is as far under the drone (1.5 m
  and a tenth of its height), for 20 s at most (10 s over some other ground);
  the goggles say LOADING. Play in F8 goes on at once.
- **The live drone** stays where it is, paused, and nothing in the game
  happens to it: no tunnel guard, water, explosions, wind or repairs. When
  the replay stops (F8, F9 or Y), the character goes back to it, and its
  simulation goes on once its own surroundings are there again. Should they
  not come, libfpv (1.14.0 and later) still holds a drone that was on the
  ground, until there is ground under it or the pilot arms. Then the
  character is where it was before: with the drone, at the launch spot, or
  the player's (F).
- **Elsewhere.** A recording from the other overworld, or from a map the
  character can't be carried into from here (or this flight's own, which it
  couldn't be carried back into: caves, Farum Azula, the Haligtree), isn't
  played: the goggles say where it was flown. Launch a flight there to watch
  it.
- **The free camera** (F8 > Replay) shows from any of the drone's views, as
  a clean picture with the drone model in it. W A S D, Space, Ctrl, Shift
  and Alt reach libfpv as in flight; the mouse's movement is taken where it
  is held back from the game (`src/dinput.rs`).
- **The ghost** ("Fly with it"): the recorded drone beside the live one, the
  model drawn once more, see-through, in every view.

The rest of the world is the game's own at the time of the replay: the hour
and the weather, enemies, lifts, doors. libfpv's collision view draws the
live drone's surroundings. A recording made before the mod noted places plays
at its own coordinates, which are right only if the game began at the same
place.

## Input

- Keys and the mouse for libfpv are polled on the render thread
  (`src/input.rs`), letters by scan code, on edges, focused only: keys
  held as the window gets the focus are no presses.
- The game reads the keyboard and the mouse through DirectInput 8.
  `src/dinput.rs` detours the device methods (GetDeviceState,
  GetDeviceData: those of a mouse and a keyboard of its own, and of every
  device made later through CreateDevice; the Steam overlay wraps each
  kind of device with methods of its own) and user32's keyboard state, so
  the game gets nothing while the overlay wants input, during a flight (not
  in the pilot view), and until a key pressed then is released. The game's
  pads are also blocked (`FD4BasePad.allow_polling`, `flight.rs`). Each
  device the game polls is logged once; one named like a radio, or that
  libfpv reads as its radio (asked again every second: the player may map
  one any time), reads as centred. libfpv is never asked with the devices'
  lock held, nor on its own thread: it reads its devices through these
  detours with its input lock held.
  A replay's free camera gets the mouse's movement from here, before it is
  held back.
  libfpv's SDL reads the radio through DirectInput in the same process,
  on device objects of its own: one first read from libfpv.dll (the first
  return address outside this DLL) is left alone.

## Rendering

Detours on `IDXGISwapChain::Present`/`Present1`, `ResizeBuffers`/`1` and
`ID3D12CommandQueue::ExecuteCommandLists` (addresses from a throwaway device
and swap chain). The last DIRECT queue that ran command lists before
Present is the game's (of the device the game presents with; another GPU's
queues don't count); the mod's own command list goes on it, so it runs
after the game's frame and before the present. After a frame that fails, a
panic, or other back buffers (HDR switched on) the renderer starts afresh:
all of it is made again, after a failure at most once a second.

The drone model (`src/drone3d.rs`) has its own root signature (40 root
constants: view-projection, model matrix, ground plane, light, tint) and
four pipelines on a D24S8 depth-stencil buffer of the back buffer's size:
the shadow (the model flattened along -Y onto the ground's plane, a dark
tint, stencil so each pixel darkens once, no depth), the model (depth
test and write, ambient + one light), the spinning props' discs (blended,
depth test only), and a replay's ghost (the model blended, with depth
writes, so that only its near side shows). The flight task fills `shared::Scene3d` each
frame: the camera as written to the game, the drone's position,
rotation, motor rpm and prop damage, and the ground under it (one ray down,
up to 60 m, the normal from three rays). The model is drawn in the chase
and LOS views when a ray from the camera to the drone is clear, the
shadow in every view when its ground point is in sight: the game's own
depth buffer isn't used, so walls between the camera and the drone are
checked with rays instead. The OBJ is libfpv's quad5 (glTF axes: +X left,
mirrored into the game's frame), loaded from `libfpv-models\` the first
time a frame needs it. One root signature (12
constants, one SRV table, a linear clamp sampler), two pipelines (UI
triangles with alpha blending, a full-screen lens pass), per-back-buffer
allocators and upload buffers, a fence. The lens copies the back buffer
into a texture of the same format and draws it back through libfpv's
distortion. Shaders compile at runtime with `D3DCompile`.

## When something fails

The player must always get the character and the controls back:

- A panic in one of the mod's tasks is caught and logged, and the next frame
  goes on (`flight::with_mod`). After 30 in a row the flight ends: by a
  landing, or at once if that fails too (`Mod::rescue`).
- A frame of libfpv's with a number that is none, or a place beyond any world,
  goes nowhere near the game (`flight::somewhere`): the drone is put back where
  it was. Such rays aren't handed to Havok either (`rays::raycast_cb`).
- After 10 s without a usable frame the flight ends with a landing: libfpv's
  simulation has stopped (its helper, `libfpv-server.exe`, is gone).
- The save detours are all on, or none is.
- The drone's sound goes on on another output device when the first is lost,
  and starts when there is one (tried every 5 s).
- A game stopped in a flight: the next start puts the HUD option back
  (`libfpv_eldenring.flight`), and the character is where it was launched.

## Known limits

- The drone hits the game's own map collision only. Where the game has
  none (the open sea west of Liurnia) it falls through; R brings it back.
- Legacy dungeons (see "The flight") need one of the dungeon's sites of
  grace lit, or ground of the dungeon under the drone. Entering or leaving
  takes a second or two, during which the drone may pass through a wall.

  | Dungeon | From the air |
  |---|---|
  | Stormveil Castle, Raya Lucaria, Volcano Manor, the Divine Towers of Liurnia, West Altus, Caelid and East Altus | in and out |
  | The Ruin-Strewn Precipice | in and out, from down in its gorge (entry needs the drone within 150 m of the graces' height) |
  | Leyndell, Royal Capital (before Maliketh is dead) | in and out |
  | Leyndell, Ashen Capital (after) | in only (below) |
  | Shadow of the Erdtree: Belurat, Shadow Keep, Midra's Manse | in and out |
  | Shadow Keep's storehouse (m21_01) | no: the game loads it only from inside the keep; a flight started inside goes out and back in |
  | Enir-Ilim, Shadow Keep's back gate (m21_02) | no: the game loads them only from inside Belurat or Shadow Keep; a flight started inside stays on the floors under the drone |
  | The Haligtree, the Isolated Divine Tower, Farum Azula | no: the game only teleports there; a flight started inside stays on their floors |
  | The Divine Tower of Limgrave | no: its way in is inside Stormveil |

  The Ashen Capital is a world of its own: outside its walls is an ash
  plain with no ground, so F9 can't land there; fly back in. Y from it goes to
  the grace nearest to the launch spot, by the game's own warp.
- Landing in some places kills the character after the flight, as a fall
  there would (Stormveil's roofs, a gorge by the Ruin-Strewn Precipice).
