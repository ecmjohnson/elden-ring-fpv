//! The game-thread side of the mod: libfpv's init, launching and ending a
//! flight, carrying the hidden character with the drone, the camera, the
//! HUD, blocking the game's input, and the world shift.
//!
//! Every function here runs inside one of the game's own tasks
//! (CSTaskImp::run_recurring), on the game's threads, under the MOD lock.

use std::ffi::{CString, c_char, c_int, c_void};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::Ordering;

use eldenring::cs::{CSFeManHudState, ChrIns, HudType, PlayerIns};
use glam::{Quat, Vec3};

use crate::fpv::{self, Api, fpv_frame};
use crate::game::{self, cam_axes, hv};
use crate::shared::{
    self, FLYING, FREE_CAMERA, HOLD_INPUT_BLOCK, OVERLAY_WANTS_INPUT, PILOT_VIEW, REPLAY, REQ_END_FLIGHT, REQ_NEXT_VIEW, REQ_PILOT_VIEW,
    REQ_TOGGLE_FLIGHT,
};
use crate::{blasts, config, legacy, log, log_every, maps, mesh, pilot, pinned, rays, replay, springs, water, world};

#[cfg(feature = "debug-tools")]
mod debug;
#[cfg(feature = "debug-tools")]
mod inspect;
#[cfg(feature = "debug-tools")]
mod laps;
mod replays;

const UP: Vec3 = Vec3::Y;
/// libfpv's host forward: +Z (north) in Elden Ring's left-handed frame.
const HOST_FORWARD: Vec3 = Vec3::Z;

pub const CONTROL_REPAIR: u32 = 1;
pub const ACTION_TOGGLE_FLIGHT: u32 = 1;

/// What the character was before the flight, to restore it after.
#[derive(Debug, Clone, Copy)]
struct Saved {
    gravity_multiplier: f32,
    gravity_disabled: bool,
    no_gravity: bool,
    disabled_hit: bool,
    disabled_movement: bool,
    disabled_secondary: bool,
    disable_map_collision: bool,
    disable_capsule: bool,
    hud_type: Option<u8>,
    camera_mask: Option<u32>,
    player_no_dead: Option<bool>,
}

#[derive(Debug, Clone, Copy)]
struct CamWrite {
    right: Vec3,
    up: Vec3,
    forward: Vec3,
    pos: Vec3,
    fov: f32,
    near: f32,
}

#[derive(Debug, Clone, Copy)]
struct Landing {
    /// Havok position the character is put at.
    target: Vec3,
    /// Frames left with the character pinned there and gravity still off.
    frames_left: u32,
    /// The flight ended with Y (back at the launch, or the fallback).
    returned: bool,
}

/// Y: a return to the launch spot under way. The drone is held at the
/// launch spot, so the flight's own steps load the maps there (touchdowns
/// in the overworld; a dungeon's door, then its grace, as for a flight
/// into it); the character lands once the launch spot's ground is loaded
/// and the character is in its map.
#[derive(Debug, Clone, Copy)]
struct Return {
    /// When it began (`log::elapsed`).
    since: f64,
    /// Where the drone is held (libfpv coordinates): 1 m over the launch
    /// feet, where it carries the character to the feet.
    drone_at: Vec3,
    /// Where F9 would have landed (the ground under the drone then, Havok)
    /// and the block forced there: used if the launch spot never loads.
    fallback: Option<(Vec3, Option<(eldenring::cs::BlockId, Vec3)>)>,
    /// The game was asked for its own warp to a grace by the launch spot.
    warped: bool,
}

/// The character at the launch spot while the drone flies.
///
/// F: the goggles off. The character goes back to the launch spot (as for
/// Y, but the drone is left flying: the radio still flies it), then is the
/// player's: the game's camera, controls and HUD, the drone seen from the
/// game's camera (libfpv's pilot view). F or F9 goes back to the drone.
///
/// With `goggles`: the stand-in isn't on (libfpv's "Standing in for the
/// drone": the player turned it off in F8 > Fly > Pilot, or the drone is
/// within its distance of the launch spot). The character is itself at the
/// launch spot, in the piloting pose; the player still flies in the
/// goggles (the drone's views, the game's input blocked).
#[derive(Debug, Clone, Copy)]
struct PilotView {
    /// The stand-in off: the goggles stay on (not the pilot view).
    goggles: bool,
    /// When F was pressed (`log::elapsed`).
    since: f64,
    /// The character is at the launch spot and the player's (false: on its
    /// way there, carried while the spot loads).
    on: bool,
    /// Where the character was put down (Havok), and the frames left with
    /// it held there.
    put_at: Vec3,
    hold_frames: u32,
    /// The character's feet at the last frame (libfpv coordinates): a jump
    /// of more than `PILOT_WARP` is the game moving it (a grace, a portal).
    feet: Option<Vec3>,
}

/// A jump of the camera in one frame that the game's drawing can't take
/// (metres). The game's draw culling (`GXSG::GXDrawSceneJob`), on its first
/// frames at a place it hasn't drawn from, can collect more than its pool
/// holds: the game panics ("Transaction failed", eldenring.exe+0x1ebcef9).
/// Seen on Y from Liurnia to The First Step (3.3 km).
/// After such a jump the far plane is held at `CAM_GUARD_FAR` for at least
/// `CAM_GUARD_SECS` and `CAM_GUARD_FRAMES`, and while the character still
/// waits at the launch spot (Y, F), then given back.
const CAM_JUMP: f32 = 250.0;
const CAM_GUARD_FAR: f32 = 1.0;
const CAM_GUARD_SECS: f64 = 1.0;
const CAM_GUARD_FRAMES: u32 = 30;

/// The camera's long jumps and the far plane held after them.
#[derive(Debug, Default)]
struct CamGuard {
    /// The camera at the last frame (libfpv coordinates: the game's world
    /// shifts don't move it).
    last: Option<Vec3>,
    /// A hold under way: until when, the frames left, the far plane before.
    hold: Option<(f64, u32, f32)>,
}

impl CamGuard {
    /// One frame, after the camera is placed: `pos` (libfpv coordinates),
    /// the game's far plane `far`. A jump counts while `armed` (a flight);
    /// `busy` (a return still waiting) keeps a hold on. Returns the far
    /// plane to write.
    fn step(&mut self, pos: Vec3, far: f32, armed: bool, busy: bool, now: f64) -> Option<f32> {
        let jump = self.last.map(|l| (pos - l).length()).unwrap_or(0.0);
        self.last = Some(pos);
        if armed && jump > CAM_JUMP {
            let before = self.hold.map(|h| h.2).unwrap_or(far);
            if self.hold.is_none() {
                log!("camera: a {jump:.0} m jump; the far plane held at {CAM_GUARD_FAR} m (was {before:.0} m) while the game catches up");
            }
            self.hold = Some((now + CAM_GUARD_SECS, CAM_GUARD_FRAMES, before));
        }
        let (until, frames, before) = self.hold?;
        let until = if busy { until.max(now + CAM_GUARD_SECS) } else { until };
        if now < until || frames > 0 {
            self.hold = Some((until, frames.saturating_sub(1), before));
            Some(CAM_GUARD_FAR)
        } else {
            self.hold = None;
            log!("camera: the far plane back at {before:.0} m");
            Some(before)
        }
    }
}

/// Frames the character is held where it is put down in the pilot view.
const PILOT_HOLD_FRAMES: u32 = 10;
/// A jump of the character in one frame, in the pilot view, that ends the
/// flight: the player travelled (metres).
const PILOT_WARP: f32 = 50.0;
/// A flight without a player for this long (s) ends.
const PLAYER_GONE: f64 = 1.0;
/// The drone, left while the character is away, more than this under the
/// last ground it flew over: the ground under it isn't loaded any more
/// (metres). It goes back onto that ground.
const LEFT_DRONE_FALL: f32 = 20.0;

/// The shortest and longest wait for the launch spot to load. A dungeon
/// takes its door (up to 6 s) and its grace (up to 3 s) and their tiles.
const HOME_MIN_WAIT: f64 = 0.5;
const HOME_TIMEOUT: f64 = 30.0;
/// Without a usable frame of libfpv's for so long (seconds) the flight ends:
/// its simulation has stopped, and it says itself that it stays so until the
/// game is started again.
const NO_FRAME_MAX: f64 = 10.0;
/// So many panics in the mod's tasks, each within `PANICS_APART` seconds of the
/// one before, end the flight.
const PANICS_MAX: u32 = 30;
const PANICS_APART: f64 = 5.0;
/// The launch spot's ground: found within this of the feet at the launch.
const HOME_REACH: f32 = 2.0;

/// The next step of a return to the launch spot.
#[derive(Debug, Clone, Copy, PartialEq)]
enum HomeStep {
    /// Keep the character at the launch spot: its ground isn't loaded yet.
    Wait,
    /// The ground is there: land on it (the feet, Havok).
    Land(Vec3),
    /// Waited too long.
    GiveUp,
}

/// The character is where the launch spot's map is loaded: in that
/// dungeon (`home`'s area and block), or out of every dungeon for an
/// overworld launch. `hit`: the map of the character's collision (255:
/// none). An unknown launch block counts as the overworld.
fn home_map_ready(home: Option<eldenring::cs::BlockId>, hit: eldenring::cs::BlockId) -> bool {
    match home {
        Some(h) if !maps::is_world(h.area()) => hit.area() == h.area() && hit.block() == h.block(),
        _ => maps::is_world(hit.area()) || hit.area() == 255,
    }
}

/// `waited` of at most `longest` seconds into a return to `target` (the feet
/// at the launch, Havok), with `ground` the map surface a ray finds under it
/// (None while the character isn't in the launch spot's map).
fn home_step(waited: f64, longest: f64, target: Vec3, ground: Option<Vec3>) -> HomeStep {
    match ground {
        Some(g) if waited >= HOME_MIN_WAIT && (g.y - target.y).abs() <= HOME_REACH => HomeStep::Land(g + UP * 0.05),
        _ if waited >= longest => HomeStep::GiveUp,
        _ => HomeStep::Wait,
    }
}

/// What the hidden character goes to a site of grace for (`legacy.rs`).
#[derive(Debug, Clone, Copy, PartialEq)]
enum EntryKind {
    /// Into the legacy dungeon the drone is over: done once the game takes
    /// the dungeon's collision as the one the character stands on.
    Enter,
    /// Over a dungeon the game has not loaded: to one of its doors (an
    /// overworld floor in front of it) until the game loads it.
    Door,
    /// Out of a dungeon with no overworld loaded near the drone (the game
    /// loads it only around the way out the character stands next to): the
    /// dungeon's graces nearest the drone first, until one stands on a floor
    /// that makes the game load the overworld there (Stormveil's main gate
    /// does), so that an overworld grace near the drone can be reached.
    Anchor,
    /// Out of a dungeon to the overworld, at an overworld grace, when there
    /// is no ground under the drone to touch down on.
    Exit,
    /// From a dungeon into a map inside it, or out of that into the
    /// dungeon (`legacy::inner`): to the floor that makes the game load it.
    Inner,
}

/// The hidden character held on the floor at a site of grace until the
/// game does what `kind` is for.
#[derive(Debug, Clone, Copy)]
struct Entry {
    map: eldenring::cs::BlockId,
    kind: EntryKind,
    /// The grace or door, overworld metres, and its key (a grace's lit
    /// flag, a door's -1 - index) for the cooldown.
    grace: Vec3,
    key: i64,
    started: f64,
    /// When the floor at the grace was found (its collision is there).
    floor: Option<f64>,
}

/// How far up or down from the drone a grace may be for an entry, and how
/// high the topmost surface over a grace may be (deeper ones are
/// underground, like the Stranded Graveyard under The First Step).
const ENTRY_HEIGHT: f32 = 150.0;
const ENTRY_MAX_COVER: f32 = 40.0;
/// How long after a door loads its dungeon, or while the game still has the
/// character on an overworld floor, an entry keeps waiting at a grace, and
/// how soon such a grace is tried again: the dungeon's floor there can stream
/// in seconds after the dungeon loads.
const ENTER_AFTER_DOOR: f64 = 6.0;
const ENTER_RETRY: f64 = 15.0;
/// How far an overworld grace may be for a way out, and the frames without
/// ground under the drone before one is taken.
const EXIT_REACH: f32 = 800.0;
const EXIT_AFTER_FRAMES: u32 = 30;
/// How long after a door loads an inner map the touchdowns wait for its
/// floors (until then they would find the dungeon's, far below), and how
/// long before another visit to that door: a drone just outside its rooms
/// is over the dungeon's floors.
const INNER_SETTLE: f64 = 2.0;
const INNER_REST: f64 = 20.0;
/// Going home, the launch spot's own floor counts at once (its height under
/// the anchor, 1 m over it).
const INNER_NEAR: f32 = 3.0;

impl EntryKind {
    /// How long the character waits once on the floor there, and in all.
    /// The game takes a floor as the one the character stands on within a
    /// frame or two, but never some floors at some graces (objects, not map
    /// collision); it loads the overworld about 1 s after the character
    /// steps on a way out, and a dungeon 0.6 to 3.4 s after its door.
    fn waits(self) -> (f64, f64) {
        match self {
            EntryKind::Enter | EntryKind::Exit => (1.0, 3.0),
            EntryKind::Anchor => (2.5, 4.0),
            EntryKind::Door | EntryKind::Inner => (6.0, 6.0),
        }
    }

    /// Whether a floor of `block`'s will do for this step, in or out of the
    /// dungeon `map` in the overworld `world`.
    fn stands_on(self, block: eldenring::cs::BlockId, map: eldenring::cs::BlockId, world: u8) -> bool {
        match self {
            EntryKind::Exit => block.area() == world,
            // (One way out is on the overworld's floor already.)
            EntryKind::Anchor => block.0 == map.0 || block.area() == world,
            _ => block.0 == map.0,
        }
    }

    /// How long a place that did not work for this step is left alone. At
    /// a grace it rarely depends on timing (some have none of the map's own
    /// floor around them).
    fn rest(self) -> f64 {
        match self {
            EntryKind::Door | EntryKind::Inner => INNER_REST,
            _ => 600.0,
        }
    }
}

/// Where the character can go for an entry step: (map, spot, key, lit flag
/// to check or 0).
type Spot = (eldenring::cs::BlockId, Vec3, i64, u32);

/// The spots worth trying for a step, nearest first (level distance from
/// the drone at `dg`): none resting after a failure (`rests`: kind, key,
/// until), graces within ENTRY_HEIGHT up or down for an entry, ways out
/// within `reach` for an exit; for an anchor, a dungeon's measured ways
/// out before anything else.
fn rank_spots(spots: Vec<Spot>, kind: EntryKind, dg: Vec3, reach: f32, rests: &[(EntryKind, i64, f64)]) -> Vec<(f32, Spot)> {
    let mut cands: Vec<(f32, Spot)> = spots
        .into_iter()
        .filter(|(_, p, key, _)| {
            !rests.iter().any(|(k2, k, _)| *k2 == kind && k == key) && (kind != EntryKind::Enter || (p.y - dg.y).abs() <= ENTRY_HEIGHT)
        })
        .map(|s| (Vec3::new(s.1.x - dg.x, 0.0, s.1.z - dg.z).length(), s))
        .filter(|(d, _)| kind != EntryKind::Exit || *d <= reach)
        .collect();
    cands.sort_by(|a, b| a.0.total_cmp(&b.0));
    if kind == EntryKind::Anchor {
        cands.sort_by_key(|c| c.1.2 > legacy::EXIT_KEY);
    }
    cands
}

/// The legacy step the drone's place calls for.
#[derive(Debug, Clone, Copy, PartialEq)]
enum LegacyStep {
    /// Into a loaded dungeon the drone is over (the character is elsewhere).
    Enter(eldenring::cs::BlockId),
    /// Through a door of a dungeon the drone is over that isn't loaded.
    Door(eldenring::cs::BlockId),
    /// Out of the dungeon the character is in (`leaving` it).
    Out(eldenring::cs::BlockId),
    /// Into a map inside the dungeon the character is in, or out of that
    /// into the dungeon.
    Inner(eldenring::cs::BlockId),
    None,
}

/// `over`: the loaded dungeon the drone is over; `hit_map`: the map of the
/// character's collision; `current`: the dungeon the character is in;
/// `unloaded`: a dungeon the drone is over that isn't loaded; `leaving`:
/// the drone is far enough from `current`, with no ground under it.
fn legacy_step(
    over: Option<eldenring::cs::BlockId>,
    hit_map: eldenring::cs::BlockId,
    current: Option<eldenring::cs::BlockId>,
    unloaded: Option<eldenring::cs::BlockId>,
    leaving: bool,
) -> LegacyStep {
    match (over, current, unloaded) {
        (Some(m), _, _) if hit_map.0 != m.0 => LegacyStep::Enter(m),
        (_, _, Some(m)) => LegacyStep::Door(m),
        (_, Some(c), _) if leaving => LegacyStep::Out(c),
        _ => LegacyStep::None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum EntryCheck {
    Done,
    Wait,
    /// Not there again for this long (s).
    GiveUp(f64),
}

/// A visit to a grace under way: done once the game did what it is for
/// (`done`); otherwise given up after the step's waits (on the floor, in
/// all), never within ENTER_AFTER_DOOR of a door loading the dungeon for an
/// entry, nor of the entry's start while the character stands on the
/// overworld's floor (`on_overworld`: the dungeon's comes with time since
/// it loaded, at the next grace or the retry, and an entry under way keeps
/// a touchdown under the drone from coming first). An entry given up on
/// the overworld's floor is tried again after ENTER_RETRY.
fn entry_check(e: &Entry, done: bool, now: f64, door_done: Option<f64>, on_overworld: bool) -> EntryCheck {
    if done {
        return EntryCheck::Done;
    }
    let (on_floor, in_all) = e.kind.waits();
    let settling = e.kind == EntryKind::Enter
        && (door_done.is_some_and(|d| now - d < ENTER_AFTER_DOOR) || on_overworld && now - e.started < ENTER_AFTER_DOOR);
    if settling || !(now - e.started > in_all || e.floor.is_some_and(|t| now - t > on_floor)) {
        return EntryCheck::Wait;
    }
    // Still on the overworld's floor: the dungeon's had not streamed in
    // there yet (it does later, at the same grace).
    EntryCheck::GiveUp(if e.kind == EntryKind::Enter && on_overworld { ENTER_RETRY } else { e.kind.rest() })
}

struct Flight {
    /// The drone is in a spirit spring's column (for the log).
    in_spring: bool,
    drone: *mut fpv::fpv_drone,
    first_sim_time: Option<f64>,
    /// The frames show the drone where it is (50 ms past the first one).
    valid: bool,
    saved: Saved,
    landing: Option<Landing>,
    /// The drone, in Havok coordinates, at the last valid frame.
    drone_havok: Vec3,
    drone_rot: Quat,
    started: f64,
    cam: Option<CamWrite>,
    /// Where the mod put the character last frame (Havok), to notice the
    /// game moving it.
    char_written: Option<Vec3>,
    launched_by_script: bool,
    impacts_logged: u32,
    ticks: u64,
    /// Height above the ground under the drone (ray down, 300 m reach).
    agl: Option<f32>,
    /// The last ground found under the drone, libfpv coordinates (it
    /// survives world shifts): where R puts the drone over the void, and
    /// where a forced end puts the character.
    last_ground: Vec3,
    /// Seconds the drone has been armed and still (diagnostics).
    still_for: f32,
    /// Pressed against a wall or a ceiling by its own thrust (pinned.rs).
    pin: pinned::Pin,
    /// The rooms of a dungeon drawn around the drone.
    rooms: crate::rooms::Rooms,
    /// The drone's centre at the last frame, in the open (libfpv
    /// coordinates): a centre that crossed a surface since is put back.
    prev_fpv: Option<Vec3>,
    /// Put somewhere by the mod (libfpv position, frames left): the next
    /// frames can still show it where it was, so no crossing is checked
    /// until a frame shows it there.
    teleport: Option<(Vec3, u32)>,
    /// Where the drone was made: F8's Respawn puts it back there.
    spawn: Vec3,
    tunnels: u32,
    carrier: Option<Carrier>,
    /// Water drag and drowned props (water.rs), and what the ground under
    /// the drone is made of.
    water: water::Water,
    ground: Option<water::Ground>,
    /// The character has map collision this frame (on the ground under the
    /// drone in the ground experiments).
    collide: bool,
    /// Motors and contact logged every few frames until then, after a hit
    /// (against a "throttle stuck on max" after collisions).
    trace_until: f64,
    traces: u32,
    /// Frames in a row with no ground under the drone, and the longest run.
    no_ground: u32,
    no_ground_max: u32,
    /// Since when libfpv has given no usable frame (`Mod::no_frame`).
    no_frame_since: Option<f64>,
    distance: f32,
    /// The player's block and block position at launch, and its libfpv
    /// position then: the m60 tile under the drone is worked out from them.
    /// The overworld (60, or the Realm of Shadow 61), its tile and the
    /// tile-local position of the character at launch, worked out from its
    /// block (converted with WorldMapLegacyConvParam when it was in a legacy
    /// dungeon). None: no overworld position known.
    world_base: Option<(u8, i32, i32, Vec3)>,
    fpv0: Vec3,
    /// The game's block at the launch spot (Y goes back there); None when
    /// the game didn't know the player's map yet.
    home_block: Option<eldenring::cs::BlockId>,
    /// Y: the return under way.
    returning: Option<Return>,
    /// The way the pilot faces (radians from +Z): the camera's at launch.
    pilot_yaw: f32,
    block_written: Option<i32>,
    /// The block and block position the mod last wrote (re-applied at the
    /// frame's start, where the game is seen to put back its own).
    forced: Option<(eldenring::cs::BlockId, Vec3)>,
    /// The character's `block_origin_override` before the mod wrote it.
    override_orig: Option<eldenring::cs::BlockId>,
    block_resets: u32,
    /// Touchdowns: frames left with the character on the ground under the
    /// drone, when the next one is due, how many so far, and whether its
    /// gravity is on this frame.
    touch_left: u32,
    touch_next: f64,
    touches: u32,
    touch_gravity: bool,
    /// The drone (libfpv coordinates) at the last touchdown.
    touch_last: Option<Vec3>,
    /// Legacy dungeon graces (map, overworld position), an entry under way,
    /// when to look again, and graces (by lit flag) not to try again until
    /// a time.
    legacy: legacy::Footprints,
    entry: Option<Entry>,
    /// Test: a material scan in progress.
    #[cfg(feature = "debug-tools")]
    scan: Option<debug::Scan>,
    /// The loaded legacy dungeon the drone is over.
    over: Option<eldenring::cs::BlockId>,
    /// A dungeon the drone is over that the game has not loaded.
    unloaded: Option<eldenring::cs::BlockId>,
    /// Some overworld map is loaded (diagnostics).
    overworld_loaded: bool,
    /// When a door visit last loaded a dungeon.
    door_done: Option<f64>,
    entry_next: f64,
    /// The grace gone to is the one after a grace where nothing came of it.
    second_grace: bool,
    falls_reset: u32,
    /// The character's HP last logged.
    hp: Option<i32>,
    /// While it stands in for the drone: the character's HP to keep. A hit
    /// takes HP; the props take the damage instead (libfpv: "Damage to the
    /// character is damage to the drone") and the HP is put back.
    hp_base: Option<i32>,
    /// The game's attacks reach the character: it stands in at the drone
    /// (not on a touchdown under it, not landing or going home).
    hittable: bool,
    /// Hits on the drone so far.
    hits: u32,
    /// How long the drone has sat on the ground (s), and whether it counts
    /// as parked: the character standing in stands under it.
    parked_for: f32,
    parked: bool,
    /// The launch spot (libfpv coordinates): `fpv0`, or where the character
    /// stood when it went back to the drone from the pilot view. The
    /// stand-in, the LOS view and Y's return are there.
    home: Vec3,
    /// The character at the launch spot: F's pilot view, or with the goggles
    /// on while the stand-in isn't on.
    pilot: Option<PilotView>,
    /// The game's map at the launch and libfpv's origin in its coordinates
    /// (`replay::Place`).
    block0: Option<(eldenring::cs::BlockId, Vec3)>,
    /// F8 > Replay: a recording plays in the drone's place.
    playback: Option<replays::Playback>,
}

/// Switches the test scripts can flip in a running game (`set <key> <0|1>`),
/// with their defaults from libfpv_eldenring.ini.
#[derive(Debug, Clone, Copy)]
pub struct Switches {
    /// The hidden character on the ground under the drone (with map
    /// collision) instead of in the air with it.
    pub carry_ground: bool,
    /// Write the player's current block (m60 tile) from the drone's position.
    pub force_block: bool,
    /// The game's collision meshes for libfpv (`mesh.rs`) instead of rays
    /// for everything.
    pub mesh: bool,
    /// Push a drone off a wall or a ceiling its props are pressed against.
    pub unpin: bool,
    /// Experiment: within 350 m of this legacy map's origin (area number,
    /// 0 = off), write that map as the player's block instead of the tile.
    pub legacy: u8,
    /// Also write the forced block as the character's
    /// `block_origin_override` (on by default). The game works the player's
    /// block out from the block origin each frame (exe 2.7.2.0: the function
    /// at 0x14065B1B0); with the drone's tile as the origin it computes the
    /// drone's tile itself, all frame long, instead of putting the launch
    /// tile back each frame. Everything that reads the player's block then
    /// agrees (streaming, the per-map music and ambience of
    /// MapDefaultInfoParam). Raya Lucaria loaded in flight with it.
    pub origin_override: bool,
    /// Touchdowns: every this many seconds (0 = never) the hidden character
    /// is put on the ground under the drone for `touch_frames` frames, with
    /// map collision (and gravity with `touch_gravity`), when the ground is
    /// within `touch_reach` metres.
    pub touch: f32,
    pub touch_frames: u32,
    pub touch_gravity: bool,
    pub touch_reach: f32,
    /// ... and only after the drone has moved this far (level) since the
    /// last one.
    pub touch_move: f32,
    /// Enter loaded legacy dungeons near the drone (see `Entry`).
    pub legacy_entry: bool,
    /// In a legacy dungeon, write it as the player's block (as on foot)
    /// instead of the overworld tile under the drone.
    pub legacy_block: bool,
}

impl Switches {
    /// Whether a touchdown is due now, and when the next may come: the
    /// ground within `touch_reach`, every `touch` s once the drone has moved
    /// `touch_move` m (level) since the last one. Near the ground (under
    /// 3 m) every 2 m of travel instead, so that the ground's material is
    /// the one under the drone, at most every 0.1 s, and one every 2 s while
    /// hovering there keeps it known.
    fn touch_due(&self, agl: Option<f32>, pos: Vec3, last: Option<Vec3>, ground_time: Option<f64>, now: f64, next: f64) -> Option<f64> {
        if self.touch <= 0.0 || now < next {
            return None;
        }
        agl.filter(|a| *a <= self.touch_reach)?;
        let low = agl.is_some_and(|a| a < 3.0);
        let spacing = if low { 2.0 } else { self.touch_move };
        let moved = last.is_none_or(|p| Vec3::new(pos.x - p.x, 0.0, pos.z - p.z).length() >= spacing)
            || (low && ground_time.is_none_or(|t| now - t > 2.0));
        moved.then_some(now + if low { 0.1 } else { self.touch as f64 })
    }
}

pub struct Mod {
    pub dir: PathBuf,
    pub sw: Switches,
    /// The view (libfpv's fpv_view): 0 FPV, 1 chase, 2 line of sight. C
    /// cycles it; every flight starts in FPV.
    view: u32,
    /// Legacy dungeon doors (`legacy.rs`), known and learned; graces and
    /// doors not to try again for a step until a time (step, key, time).
    doors: legacy::Doors,
    legacy_rest: Vec<(EntryKind, i64, f64)>,
    /// Spirit springs near the drone (`springs.rs`).
    springs: springs::Springs,
    /// The pilot left at the launch spot (`pilot.rs`).
    stand_in: pilot::StandIn,
    /// The piloting pose on the character itself at the launch spot.
    home_pose: pilot::Poser,
    /// Explosions among the game's bullets (`blasts.rs`).
    blasts: blasts::Blasts,
    /// Logs the loaded maps (diagnostics for the legacy dungeons).
    maps: maps::Watch,
    pub(crate) api: Option<&'static Api>,
    fpv_ready: bool,
    fpv_failed: bool,
    pre_shift: Option<Vec3>,
    flight: Option<Flight>,
    frame: Box<fpv_frame>,
    in_game_logged: bool,
    blocking_pads: bool,
    host_strings: Vec<CString>,
    /// Test scripts and their on-foot walk (debug builds).
    #[cfg(feature = "debug-tools")]
    dbg: debug::State,
    #[cfg(feature = "debug-tools")]
    save_check_next: f64,
    /// F9 on Torrent: the dismount is requested until this time, and the
    /// drone launches once the character is off.
    dismount_until: Option<f64>,
    /// Since when a flight has no player (`end_without_player`).
    gone_since: Option<f64>,
    /// What to put back on the character of a flight that ended while the
    /// player (or a part of the character) was gone.
    owed: Option<Saved>,
    cam_overwrites_logged: u32,
    /// The far plane held short after a long jump of the camera.
    cam_guard: CamGuard,
    /// Why a replay isn't shown, for the goggles until a time.
    replay_note: Option<(String, f64)>,
    /// The character's current collision (ChrIns + 0x2C8) last frame.
    last_hit: u64,
    /// The character's floor material last frame, and how many changes
    /// were logged.
    last_material: i32,
    material_changes: u32,
}

// The drone pointer is only used under the MOD lock.
unsafe impl Send for Mod {}

pub static MOD: Mutex<Option<Mod>> = Mutex::new(None);

pub fn init(dir: PathBuf, api: Option<&'static Api>) {
    *MOD.lock().unwrap() = Some(Mod::new(dir, api));
}

impl Mod {
    /// The mod before the game is in a save: libfpv not set up yet.
    fn new(dir: PathBuf, api: Option<&'static Api>) -> Self {
        let doors = legacy::Doors::load(&dir);
        #[cfg(feature = "debug-tools")]
        let dbg = debug::State::new(&dir);
        let cfg = config::get();
        Mod {
            doors,
            view: 0,
            legacy_rest: Vec::new(),
            springs: springs::Springs::new(),
            stand_in: pilot::StandIn::new(),
            home_pose: pilot::Poser::default(),
            blasts: blasts::Blasts::default(),
            sw: Switches { carry_ground: cfg.carry_ground, force_block: cfg.force_block, mesh: cfg.mesh, unpin: cfg.unpin, legacy: 0, origin_override: true, touch: 0.5, touch_frames: 2, touch_gravity: true, touch_reach: 200.0, touch_move: 10.0, legacy_entry: true, legacy_block: false },
            maps: maps::Watch::default(),
            dir,
            api,
            fpv_ready: false,
            fpv_failed: false,
            pre_shift: None,
            flight: None,
            frame: fpv_frame::zeroed(),
            in_game_logged: false,
            blocking_pads: false,
            host_strings: Vec::new(),
            #[cfg(feature = "debug-tools")]
            dbg,
            #[cfg(feature = "debug-tools")]
            save_check_next: 0.0,
            dismount_until: None,
            gone_since: None,
            owed: None,
            cam_overwrites_logged: 0,
            cam_guard: CamGuard::default(),
            replay_note: None,
            last_hit: 0,
            last_material: -1,
            material_changes: 0,
        }
    }
}

/// Runs `f` on the mod state, catching panics so a bug never unwinds into
/// the game's task runner.
pub fn with_mod(name: &'static str, f: impl FnOnce(&mut Mod)) {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut g = match MOD.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if let Some(m) = g.as_mut() {
            f(m);
        }
    }));
    if r.is_err() {
        log_every!(5.0, "task {name}: panic caught (see PANIC above)");
        if again_and_again(log::elapsed()) {
            let _ = std::panic::catch_unwind(|| crate::input::locked(&MOD).as_mut().map(Mod::rescue));
        }
    }
}

/// Counts a panic at `now`: whether it is one of too many in a row.
fn again_and_again(now: f64) -> bool {
    static LAST: std::sync::Mutex<(u32, f64)> = std::sync::Mutex::new((0, f64::NEG_INFINITY));
    let mut last = crate::input::locked(&LAST);
    let n = if (0.0..PANICS_APART).contains(&(now - last.1)) { last.0 + 1 } else { 1 };
    *last = (n % PANICS_MAX, now);
    n == PANICS_MAX
}

/// Whether the drone and the cameras of a frame are anywhere. A number that is
/// none, or a place beyond any world, must not reach the game: it would be its
/// character's place and its camera.
fn somewhere(f: &fpv_frame) -> bool {
    // (Not a number compares as false.)
    let within = |v: &[f32]| v.iter().all(|x| x.abs() < 1.0e6);
    let seen = |c: &fpv::fpv_camera| [&c.position, &c.right, &c.up, &c.forward].iter().all(|v| within(*v)) && within(&[c.fov_y_degrees]);
    within(&f.position) && within(&f.rotation) && within(&f.velocity) && [&f.camera, &f.chase_camera, &f.los_camera].into_iter().all(seen)
}

impl Flight {
    /// Overworld metres of a libfpv position (from the block at launch).
    fn global_of(&self, fpv: Vec3) -> Option<Vec3> {
        let (_, gx0, gz0, pos0) = self.world_base?;
        let local = pos0 + (fpv - self.fpv0);
        Some(Vec3::new(gx0 as f32 * 256.0 + local.x, local.y, gz0 as f32 * 256.0 + local.z))
    }

    /// The launch spot (the character's feet then), Havok coordinates now.
    fn home_havok(&self) -> Vec3 {
        world::to_havok(self.home)
    }

    /// The character at the launch spot (not on the way there): in the
    /// pilot view, or itself with the goggles on.
    fn pilot_on(&self) -> bool {
        self.pilot.is_some_and(|p| p.on)
    }

    /// In the pilot view (F): the character is the player's.
    fn pilot_view(&self) -> bool {
        self.pilot.is_some_and(|p| p.on && !p.goggles)
    }

    /// The stand-in isn't on: the character at the launch spot (or on its
    /// way there) as itself, the goggles on.
    fn goggles_home(&self) -> bool {
        self.pilot.is_some_and(|p| p.goggles)
    }

    /// Carried with the drone: no one at the launch spot but the stand-in.
    fn standing_in(&self) -> bool {
        self.pilot.is_none()
    }

    /// A test scan is setting the character down on its grid.
    fn scanning(&self) -> bool {
        #[cfg(feature = "debug-tools")]
        return self.scan.is_some();
        #[cfg(not(feature = "debug-tools"))]
        false
    }

    /// The overworld of the flight: 60, or 61 (the Realm of Shadow).
    fn world(&self) -> u8 {
        self.world_base.map_or(60, |b| b.0)
    }

    /// libfpv's ear, in the flight's coordinates: a replay's sound is worked
    /// out in the recording's.
    fn set_listener(&self, api: &Api, at: [f32; 3], rot: [f32; 4]) {
        let by = self.playback.as_ref().filter(|p| p.playing).map_or(Vec3::ZERO, |p| p.shift);
        let at = (Vec3::from_array(at) - by).to_array();
        unsafe { (api.fpv_audio_set_listener)(at.as_ptr(), rot.as_ptr()) };
    }

    /// The mod put the drone at `to` (libfpv coordinates).
    fn teleported(&mut self, to: Vec3) {
        self.pin.moved();
        self.prev_fpv = None;
        self.teleport = Some((to, 10));
    }
}

/// Whether the drone's centre went through a surface on its way from `a`
/// to `b` (libfpv coordinates): the hit's distance and its normal (facing
/// `a`). Havok's ray test is two-sided, so `a` must be in the open. Not one
/// on the move (`rays::on_the_move`): on a lift it would hold back the drone
/// going down and take it under the plate going up.
fn crossed_surface(a: Vec3, b: Vec3) -> Option<(f32, Vec3)> {
    let d = b - a;
    let l = d.length();
    if !(0.002..20.0).contains(&l) {
        return None;
    }
    let dir = d / l;
    let from = world::to_havok(a);
    let hit = game::cast_ray_body(from, dir * l, game::RAY_FILTER_MAP).filter(|h| !rays::on_the_move(h.body))?;
    #[cfg(feature = "debug-tools")]
    if rays::let_through(hit.body) {
        return None;
    }
    let (t, n) = game::normal_at(from, dir, l, game::RAY_FILTER_MAP, hit.point);
    (t < l - 0.002 && n.dot(dir) < -0.05).then_some((t, n))
}

/// What moves under a drone that sits on it, a lift's plate: the body, when
/// the drone last sat on it, where it was last frame and how fast it goes
/// (libfpv coordinates), and for how many frames the drone has been in or
/// under it.
#[derive(Debug, Clone, Copy)]
struct Carrier {
    body: u32,
    sat: f64,
    pos: Vec3,
    velocity: Vec3,
    sunk: u32,
}

/// The top of what carried the drone, when that is over a drone at `pos`.
/// The game's frames falter at times, and a lift that was behind then goes
/// as far in one of them as in five: libfpv takes that for a teleport, and
/// the plate is over the drone that sat on it.
fn swallowed(c: &Carrier, pos: Vec3) -> Option<Vec3> {
    let from = world::to_havok(pos) + UP * SWALLOWED;
    let hit = game::cast_ray_body(from, -UP * (SWALLOWED - SUNK), game::RAY_FILTER_MAP)?;
    // (Or its other body: `mesh::covers_with`.)
    let its = hit.body == c.body || game::body_pose(hit.body).is_some_and(|p| (world::to_fpv(p.pos) - c.pos).length() < 0.5);
    its.then(|| world::to_fpv(hit.point))
}

/// Whether the drone went from `a` to `b` by F8's Respawn: libfpv puts it
/// back at `spawn`, at rest, in one frame.
fn respawned(a: Vec3, b: Vec3, velocity: Vec3, spawn: Vec3) -> bool {
    (b - spawn).length() < 0.5 && (b - a).length() > 1.0 && velocity.length() < 1.0
}

/// What a drone that doesn't move looks like: attitude, motors, and the
/// map around it.
fn still_report(frame: &fpv_frame, havok: Vec3) -> String {
    let rot = Quat::from_array(frame.rotation);
    let mut s = format!(
        "STILL: up {:.2?} fwd {:.2?} angvel {:.2?} sticks {:.2?} motors",
        rot * UP,
        rot * HOST_FORWARD,
        frame.angular_velocity,
        &frame.channels[..4]
    );
    for m in &frame.motors {
        s += &format!(" [{:.0} rpm {:.2} N cmd {:.2} dmg {:.1}]", m.rpm, m.thrust_newton, m.command, m.prop_damage);
    }
    s += " rays";
    let dirs = [
        Vec3::X,
        -Vec3::X,
        Vec3::Y,
        -Vec3::Y,
        Vec3::Z,
        -Vec3::Z,
        Vec3::new(1.0, 1.0, 1.0),
        Vec3::new(1.0, 1.0, -1.0),
        Vec3::new(1.0, -1.0, 1.0),
        Vec3::new(1.0, -1.0, -1.0),
        Vec3::new(-1.0, 1.0, 1.0),
        Vec3::new(-1.0, 1.0, -1.0),
        Vec3::new(-1.0, -1.0, 1.0),
        Vec3::new(-1.0, -1.0, -1.0),
    ];
    for d in dirs {
        let d = d.normalize();
        if let Some((t, n)) = game::cast_ray_with_normal(havok, d, 1.5, game::RAY_FILTER_MAP) {
            s += &format!(" {:.0?}:{t:.2}/{:.2?}", d * 9.0, n);
        }
    }
    s
}

/// `h` (Havok) moved `room` away from any wall, floor or ceiling, or half way
/// between two that are too close together for that. Never through one: each
/// step goes along a ray that met nothing that far.
fn clear_of_walls(mut h: Vec3, room: f32) -> Vec3 {
    let reach = room * 2.0;
    let axes = [Vec3::X, Vec3::Z, Vec3::new(1.0, 0.0, 1.0).normalize(), Vec3::new(1.0, 0.0, -1.0).normalize(), UP];
    for _ in 0..3 {
        let from = h;
        for d in axes {
            let free = |d: Vec3| game::cast_ray(h, d * reach, game::RAY_FILTER_MAP).map_or(reach, |hit| (hit - h).dot(d).max(0.0));
            let (ahead, behind) = (free(d), free(-d));
            h += d * if ahead + behind < reach { (ahead - behind) / 2.0 } else { (room - behind).max(0.0) - (room - ahead).max(0.0) };
        }
        if (h - from).length_squared() < 1e-6 {
            break;
        }
    }
    h
}

/// `h` (Havok) `by` higher, or under a low ceiling half way to it, less the
/// 5 cm that libfpv has a drone's centre over the spot it is put on.
fn raised(h: Vec3, by: f32) -> Vec3 {
    let free = game::cast_ray(h, UP * (by + 0.05) * 2.0, game::RAY_FILTER_MAP).map_or(f32::INFINITY, |hit| hit.y - h.y);
    h + UP * (free / 2.0 - 0.05).clamp(0.0, by)
}

fn chr_of(p: &mut PlayerIns) -> &mut ChrIns {
    &mut p.chr_ins
}

/// How far under a place (Havok), `agl` m over the ground as it looks, the
/// character has something to stand on: a building's coarse collision can be
/// metres higher than its detailed one, or [`WALK_UNDER`] lower at most.
fn walkable(from: Vec3, agl: f32) -> f32 {
    game::cast_ray(from, -UP * (agl + WALK_UNDER), game::RAY_FILTER_WALK).map_or(agl, |p| from.y - p.y)
}

const WALK_UNDER: f32 = 3.0;

/// The map collision or asset under a place (Havok), as the game has it for
/// the floor the character stands on.
fn floor_under(at: Vec3) -> Option<u64> {
    let hit = game::cast_ray_body(at, -UP * 300.0, game::RAY_FILTER_MAP)?;
    game::bodies()?.floor(hit.body)
}

/// Where the character stands at a grace (Havok coordinates), once there is
/// a floor: on one of a map that `counts`. The grace's own object lies some
/// centimetres over the floor there, and a character on that stands on no map
/// the game knows of: so beside it, if there is such a floor.
fn floor_at_grace(grace: Vec3, counts: impl Fn(eldenring::cs::BlockId) -> bool) -> Option<Vec3> {
    let floor = |at: Vec3| {
        let hit = game::cast_ray_body(at + UP * 1.5, -UP * 3.0, game::RAY_FILTER_MAP)?;
        let whose = game::bodies().and_then(|b| b.floor(hit.body));
        Some((hit.point, whose.is_some_and(|f| counts(maps::hit_block(f)))))
    };
    let (there, good) = floor(grace)?;
    if good {
        return Some(there);
    }
    let around = |r: f32| (0..8).map(move |i| grace + Quat::from_rotation_y(i as f32 * std::f32::consts::FRAC_PI_4) * (Vec3::X * r));
    let beside = [1.0, 2.0, 3.0].into_iter().flat_map(around).filter_map(floor).find(|(_, good)| *good);
    Some(beside.map_or(there, |(at, _)| at))
}

/// The map block the game has the player in, once it knows.
fn known_block(p: &PlayerIns) -> Option<eldenring::cs::BlockId> {
    (p.current_block_id.0 != -1).then_some(p.current_block_id)
}

/// The player's map and libfpv's origin in its coordinates, with the
/// character's feet at `feet` (Havok).
fn origin_in_block(p: &PlayerIns, feet: Vec3) -> Option<(eldenring::cs::BlockId, Vec3)> {
    let at = Vec3::new(p.block_position.x, p.block_position.y, p.block_position.z);
    known_block(p).map(|b| (b, at - world::to_fpv(feet)))
}

fn player_hp(chr: &ChrIns) -> Option<i32> {
    let modules = game::deref_owned(&chr.modules)?;
    let data = game::deref_owned(&modules.data)?;
    Some(data.hp)
}

fn is_riding(chr: &ChrIns) -> bool {
    game::deref_owned(&chr.modules)
        .and_then(|m| game::deref_owned(&m.ride))
        .map(|r| r.is_mounted || r.is_mounting)
        .unwrap_or(false)
}

/// Sets the in-game and menu pads' `allow_polling`, which the game checks
/// before reading any input: clearing it holds the camera and the character
/// still. Returns whether there was one to set: what was blocked is to be
/// given back, a menu pad alone too (the title screen).
fn set_pads_blocked(block: bool) -> bool {
    let mut done = false;
    for p in game::pads().into_iter().flatten() {
        *p = !block;
        done = true;
    }
    done
}

unsafe extern "C" fn fpv_log_cb(_user: *mut c_void, level: c_int, message: *const c_char) {
    let lvl = match level {
        0 => "debug",
        1 => "info",
        2 => "WARN",
        _ => "ERROR",
    };
    log::write_line(&format!("libfpv {lvl}: {}", fpv::cstr(message)));
}

impl Mod {
    // ------------------------------------------------------------------
    // Task: input (SystemStep and ChrIns_PrePhysics)
    // ------------------------------------------------------------------
    pub fn task_input(&mut self) {
        self.end_without_player();
        // In the pilot view the character walks: the game's pads too.
        let block = self.flight.as_ref().is_some_and(|f| !f.pilot_view())
            || OVERLAY_WANTS_INPUT.load(Ordering::Relaxed)
            || HOLD_INPUT_BLOCK.load(Ordering::Relaxed);
        if block {
            if set_pads_blocked(true) && !self.blocking_pads {
                log!("game input blocked (flight {}, overlay {})", self.flight.is_some(), OVERLAY_WANTS_INPUT.load(Ordering::Relaxed));
                self.blocking_pads = true;
            }
        } else if self.blocking_pads {
            set_pads_blocked(false);
            self.blocking_pads = false;
            log!("game input released");
        }
        // Keep the character as the flight needs it before physics runs, and
        // the forced block from the frame's start on (in the pilot view the
        // character is the game's).
        if let Some(f) = self.flight.as_mut().filter(|f| !f.pilot_on()) {
            if let Some(p) = game::main_player() {
                if self.sw.force_block && f.landing.is_none() {
                    if let Some((id, pos)) = f.forced {
                        if p.current_block_id.0 != id.0 {
                            f.block_resets += 1;
                            if f.block_resets <= 3 || f.block_resets.is_multiple_of(600) {
                                log!("force block (frame start): the game had put back {:?}; {} times", p.current_block_id, f.block_resets);
                            }
                        }
                        p.current_block_id = id;
                        p.block_position.x = pos.x;
                        p.block_position.y = pos.y;
                        p.block_position.z = pos.z;
                        if self.sw.origin_override {
                            p.chr_ins.block_origin_override = id;
                        }
                    }
                }
                let landing = f.landing.is_some();
                apply_flying_character(chr_of(p), landing, landing || f.collide, f.touch_gravity && f.landing.is_none(), f.hittable);
            }
        }
    }

    /// A flight whose player left the game (quit to the title from the
    /// pilot view, a loading screen): it ends. The main task doesn't run its
    /// flight without a player, so it would never end on its own: the game's
    /// saves held back, its HUD option and input as in a flight.
    fn end_without_player(&mut self) {
        if self.flight.is_none() || game::main_player().is_some() {
            self.gone_since = None;
            return;
        }
        let now = log::elapsed();
        if now - *self.gone_since.get_or_insert(now) < PLAYER_GONE {
            return;
        }
        self.gone_since = None;
        if let Some(api) = self.api {
            self.finish(api, "the player is gone");
        }
    }

    // ------------------------------------------------------------------
    // Task: the dismount request (ChrIns_PreBehaviorSafe: after the action
    // requests are read from the pad, before the behaviour uses them)
    // ------------------------------------------------------------------
    pub fn task_pre_behavior(&mut self) {
        if self.dismount_until.is_none() {
            return;
        }
        let Some(p) = game::main_player() else { return };
        let Some(modules) = game::deref_owned(&p.chr_ins.modules) else { return };
        let Some(ar) = game::deref_owned(&modules.action_request) else { return };
        // ACTION_ARM_RIDEOFF (31): the dismount, as if its button were pressed.
        ar.action_requests.set_rideoff(true);
        ar.new_action_presses.set_rideoff(true);
        ar.queued_action_inputs.set_rideoff(true);
    }

    // ------------------------------------------------------------------
    // Tasks: the world shift
    // ------------------------------------------------------------------
    pub fn task_pre_shift(&mut self) {
        self.pre_shift = game::main_player()
            .and_then(|p| game::physics(&p.chr_ins))
            .map(|ph| hv(&ph.position));
    }

    pub fn task_post_shift(&mut self) {
        let Some(pre) = self.pre_shift.take() else { return };
        let Some(post) = game::main_player().and_then(|p| game::physics(&p.chr_ins)).map(|ph| hv(&ph.position))
        else {
            return;
        };
        let d = post - pre;
        if d.length() >= world::MIN_SHIFT {
            world::apply_shift(d);
            if let Some(f) = &mut self.flight {
                f.drone_havok += d;
                if let Some(c) = &mut f.char_written {
                    *c += d;
                }
                if let Some(l) = &mut f.landing {
                    l.target += d;
                }
                if let Some((g, _)) = f.returning.as_mut().and_then(|r| r.fallback.as_mut()) {
                    *g += d;
                }
                if let Some(p) = &mut f.pilot {
                    p.put_at += d;
                }
            }
            log!("world shift by {:.2?} (Havok {:.1?} -> {:.1?}); offset now {:.2?}", d, pre, post, world::offset());
        }
    }

    // ------------------------------------------------------------------
    // Task: main (ChrIns_PreClothSafe: after physics, before CameraStep)
    // ------------------------------------------------------------------
    pub fn task_main(&mut self, dt: f32) {
        let Some(player) = game::main_player() else { return };
        let chr = chr_of(player);
        let Some(phys) = game::physics(chr) else { return };
        let Some(_cam) = game::render_cam() else { return };

        if !self.in_game_logged {
            self.in_game_logged = true;
            recover_interrupted_flight(&self.dir);
            log!("in game: player at Havok {:?}, block {:?}", hv(&phys.position), player.current_block_id);
        }
        // The character of a flight that ended without it is back.
        if let Some(s) = self.owed.filter(|_| self.flight.is_none()) {
            let chr = chr_of(player);
            self.home_pose.release(chr);
            if restore_character(chr, &s) {
                self.owed = None;
                log!("the player is back: the character as before the flight");
            }
        }
        if !self.fpv_ready && !self.fpv_failed {
            self.init_fpv();
        }
        #[cfg(feature = "debug-tools")]
        if config::get().probe || self.dbg.probes_left > 0 {
            self.probe();
        }
        #[cfg(feature = "debug-tools")]
        self.poll_save_request();
        self.maps.tick(player, self.flight.is_some());
        let hit = maps::current_hit(player);
        if hit != self.last_hit {
            log!(
                "hit {:#x} -> {:#x} ({}), chr block {}, block origin {}, at overworld {:.1?}, flying {}",
                self.last_hit,
                hit,
                maps::hit_name(hit),
                maps::name(player.chr_ins.block_id),
                maps::name(player.chr_ins.block_origin),
                player_global(player),
                self.flight.is_some()
            );
            self.last_hit = hit;
            #[cfg(feature = "debug-tools")]
            self.doors.stepped(log::elapsed(), hit, player_global(player));
        }
        // The material of the floor the character stands on (water, lava:
        // HitMtrlParam rows).
        let m = phys.material_info.hit_material;
        if m != self.last_material {
            self.material_changes += 1;
            if self.material_changes <= 300 {
                log!(
                    "material {} -> {m} under the character ({}), at overworld {:.1?}, flying {}",
                    self.last_material,
                    maps::hit_name(hit),
                    player_global(player),
                    self.flight.is_some()
                );
            }
            self.last_material = m;
        }
        #[cfg(feature = "debug-tools")]
        self.doors.tick(log::elapsed());
        #[cfg(feature = "debug-tools")]
        if self.flight.is_none() {
            self.walk_step(dt);
            self.start_step();
        }
        let Some(api) = self.api.filter(|_| self.fpv_ready) else { return };

        // Requests from the render thread and the overlay.
        let mut toggle = REQ_TOGGLE_FLIGHT.swap(false, Ordering::Relaxed);
        let idle = |f: &Flight| f.landing.is_none() && f.returning.is_none() && f.playback.as_ref().is_none_or(|p| p.playing);
        if REQ_END_FLIGHT.swap(false, Ordering::Relaxed) {
            match &self.flight {
                // The drone there is a recording: the replay stops.
                Some(f) if f.playback.is_some() => self.replay_stop(api, "Y"),
                // Y with the character itself at the launch spot: it is home.
                Some(f) if idle(f) && f.goggles_home() && f.pilot_on() => {
                    log!("Y: the character is at the launch spot already");
                    self.finish(api, "returned");
                }
                // Y in the pilot view: the character is already at home.
                Some(f) if idle(f) && f.pilot_on() => self.finish(api, "ended in the pilot view (Y)"),
                // On its way back to the launch spot (the stand-in ending): Y's
                // return takes over.
                Some(f) if idle(f) && f.goggles_home() => {
                    self.stand_in_start(0.0, "Y");
                    self.request_return();
                }
                Some(f) if idle(f) && f.pilot.is_none() => self.request_return(),
                _ => {}
            }
        }
        if REQ_NEXT_VIEW.swap(false, Ordering::Relaxed)
            && self.flight.as_ref().is_some_and(|f| idle(f) && (f.pilot.is_none() || f.goggles_home()))
        {
            self.set_view((self.view + 1) % 3);
        }
        if REQ_PILOT_VIEW.swap(false, Ordering::Relaxed) {
            match &self.flight {
                Some(f) if idle(f) && f.goggles_home() => self.goggles_off(api),
                Some(f) if idle(f) && f.pilot.is_none() => self.request_pilot_view(),
                Some(f) if idle(f) && f.pilot_view() => self.back_to_the_drone(api),
                _ => {}
            }
        }
        loop {
            let a = unsafe { (api.fpv_overlay_poll_action)() };
            if a == 0 {
                break;
            }
            if a == ACTION_TOGGLE_FLIGHT {
                toggle = true;
            }
        }
        // The scripted test (debug builds: `debug-tools`).
        #[cfg(feature = "debug-tools")]
        let scripted_launch = self.script_step(api, dt, &mut toggle);
        #[cfg(not(feature = "debug-tools"))]
        let scripted_launch = false;

        // A launch waiting for the character to get off Torrent.
        if let Some(until) = self.dismount_until {
            let mounted = game::main_player().is_some_and(|p| is_riding(&p.chr_ins));
            if !mounted {
                self.dismount_until = None;
                if self.flight.as_ref().is_some_and(|f| f.pilot_view()) {
                    log!("dismounted: back to the drone");
                    self.back_to_the_drone(api);
                } else {
                    log!("dismounted: launching");
                    if let Err(e) = self.launch(api, false) {
                        log!("launch refused: {e}");
                    }
                }
            } else if log::elapsed() > until {
                self.dismount_until = None;
                log!("launch refused: still on Torrent after the dismount request");
            }
        }

        if toggle {
            match &self.flight {
                None if self.dismount_until.is_none() && game::main_player().is_some_and(|p| is_riding(&p.chr_ins)) => {
                    // Launching from Torrent: get off first.
                    self.dismount_until = Some(log::elapsed() + 2.5);
                    log!("F9 on Torrent: requesting a dismount");
                }
                None => {
                    let scripted = scripted_launch;
                    match self.launch(api, scripted) {
                        Ok(()) => {}
                        Err(e) => log!("launch refused: {e}"),
                    }
                }
                Some(f) if f.playback.is_some() => self.replay_stop(api, "F9"),
                // F9 in the pilot view: back to the drone, as F.
                Some(f) if f.pilot_view() && f.returning.is_none() => self.back_to_the_drone(api),
                // F9 with the character itself at the launch spot: it lands at
                // the drone, as from the stand-in.
                Some(f) if f.goggles_home() && f.landing.is_none() && f.returning.is_none() => {
                    self.stand_in_start(0.0, "F9");
                    self.request_end(false);
                }
                // On the way to the launch spot: nothing yet.
                Some(f) if f.pilot.is_some() => {}
                Some(f) if f.landing.is_none() => self.request_end(false),
                Some(_) => {}
            }
        }

        if self.flight.is_some() {
            self.fly(api, dt);
        } else {
            self.stand_in.settle(log::elapsed());
        }
    }

    // ------------------------------------------------------------------
    // Task: camera check (DrawParamUpdate, right after CameraStep)
    // ------------------------------------------------------------------
    pub fn task_after_camera(&mut self) {
        self.camera_after_step();
        self.guard_camera();
    }

    /// After a long jump of the camera, the far plane is held short for a
    /// moment (`CamGuard`).
    fn guard_camera(&mut self) {
        let Some(cam) = game::render_cam() else { return };
        let pos = world::to_fpv(cam_axes(cam).3);
        let armed = self.flight.is_some();
        let busy = self.flight.as_ref().is_some_and(|f| {
            f.returning.is_some() || f.pilot.is_some_and(|p| !p.on) || f.playback.as_ref().is_some_and(|p| p.loading())
        });
        if let Some(far) = self.cam_guard.step(pos, cam.far_plane, armed, busy, log::elapsed()) {
            cam.far_plane = far;
        }
    }

    fn camera_after_step(&mut self) {
        let Some(f) = &self.flight else { return };
        if f.pilot_view() {
            self.pilot_view_camera();
            return;
        }
        let Some(cw) = f.cam else { return };
        let Some(cam) = game::render_cam() else { return };
        let (_, _, fw, p) = cam_axes(cam);
        if (p - cw.pos).length() > 0.01 || (fw - cw.forward).length() > 0.01 {
            if self.cam_overwrites_logged < 5 {
                self.cam_overwrites_logged += 1;
                log!("CameraStep overwrote the camera (pos {:.2?} vs {:.2?}); writing it again", p, cw.pos);
            }
        }
        write_camera(&cw);
    }

    /// The pilot view, after the game placed its camera: libfpv hears the
    /// drone (and draws its collision view) from it, and the renderer draws
    /// the drone model from it.
    fn pilot_view_camera(&mut self) {
        let (Some(api), Some(f)) = (self.api, &self.flight) else { return };
        let Some(cam) = game::render_cam() else { return };
        let (right, up, forward, pos) = cam_axes(cam);
        let cw = CamWrite { right, up, forward, pos, fov: cam.fov, near: cam.near_plane };
        let mut c: fpv::fpv_camera = unsafe { std::mem::zeroed() };
        c.position = world::to_fpv(pos).to_array();
        c.right = right.to_array();
        c.up = up.to_array();
        c.forward = forward.to_array();
        c.fov_y_degrees = cam.fov.to_degrees();
        let (p, r) = listener_of(&c);
        f.set_listener(api, p, r);
        let scene = scene3d(&self.frame, 3, &cw, &c, f.drone_havok);
        shared::with(|s| s.scene3d = Some(scene));
    }

    // ------------------------------------------------------------------
    // libfpv init, at the first frame in game
    // ------------------------------------------------------------------
    fn init_fpv(&mut self) {
        let Some(api) = self.api else {
            self.fpv_failed = true;
            return;
        };
        let mut cfg: fpv::fpv_global_config = unsafe { std::mem::zeroed() };
        unsafe { (api.fpv_global_config_defaults)(&mut cfg) };
        let mut buf = vec![0 as c_char; 1024];
        let r = unsafe { (api.fpv_shared_data_dir)(buf.as_mut_ptr(), buf.len() as u32) };
        // Never an empty folder: the marker of `first_run_defaults` would go
        // to the game's working folder.
        let data_dir = Some(fpv::cstr(buf.as_ptr()))
            .filter(|d| r == fpv::FPV_OK && !d.is_empty())
            .unwrap_or_else(|| self.dir.join("libfpv-data").to_string_lossy().into_owned());
        let mut flags = 0;
        if !config::get().lens {
            flags |= fpv::FPV_INIT_NO_LENS_DISTORTION;
        }
        if config::get().video_feed && config::get().render && crate::render::VIDEO_FEED_SUPPORTED {
            flags |= fpv::FPV_INIT_VIDEO_FEED;
        }
        let strings = [
            data_dir.clone(),
            "elden-ring-fpv".to_string(),
            crate::build_info::MOD_BUILD.to_string(),
            crate::HOST_URL.to_string(),
            "libfpv for ELDEN RING".to_string(),
        ];
        self.host_strings = strings.iter().map(|s| CString::new(s.as_str()).unwrap()).collect();
        cfg.data_dir = self.host_strings[0].as_ptr();
        cfg.host_name = self.host_strings[1].as_ptr();
        cfg.host_build = self.host_strings[2].as_ptr();
        cfg.host_url = self.host_strings[3].as_ptr();
        cfg.host_title = self.host_strings[4].as_ptr();
        // X east, Y up, Z north, metres: left-handed (world.rs).
        cfg.coords = unsafe { (api.fpv_coords_preset)(1, 1.0) };
        cfg.log = Some(fpv_log_cb);
        cfg.log_level = fpv::FPV_LOG_INFO;
        cfg.flags = flags;
        let r = unsafe { (api.fpv_global_init)(&cfg) };
        if r != fpv::FPV_OK {
            log!("fpv_global_init failed: {} ({})", fpv::result_name(api, r), fpv::last_error(api));
            self.fpv_failed = true;
            // The overlay still draws libfpv's own message (a missing
            // runtime): keep the render side going.
            shared::with(|s| s.fpv_ready = false);
            return;
        }
        self.fpv_ready = true;
        log!(
            "libfpv {} initialised: data dir {data_dir}, flags {flags:#x}",
            fpv::cstr(unsafe { (api.fpv_version_string)() })
        );
        unsafe { (api.fpv_world_set_raycast_callback_ex)(Some(rays::raycast_cb), std::ptr::null_mut()) };
        mesh::set_materials(api);
        // The pilot (the player's choices in F8 > Fly > Pilot): the
        // stand-in (the character carried with the drone beyond 20 m from
        // the launch spot, itself there again within 10 m) and the piloting
        // pose.
        let r = unsafe {
            (api.fpv_pilot_set_support)(fpv::FPV_PILOT_STAND_IN | fpv::FPV_PILOT_POSE, STAND_IN_DISTANCE, STAND_IN_RETURN)
        };
        if r != fpv::FPV_OK {
            log!("fpv_pilot_set_support: {}", fpv::result_name(api, r));
        }

        // R: repair and set upright where it is (a game control, so the
        // player can also put it on a radio button in F8 > Radio).
        let name = CString::new("elden-ring-fpv.repair").unwrap();
        let label = CString::new("Repair and set upright").unwrap();
        let c = fpv::fpv_control_desc {
            struct_size: std::mem::size_of::<fpv::fpv_control_desc>() as u32,
            id: CONTROL_REPAIR,
            name: name.as_ptr(),
            label: label.as_ptr(),
            kind: fpv::FPV_CONTROL_INSTANT,
            key: 'R' as i32,
            gamepad_button: fpv::FPV_GAMEPAD_NONE,
        };
        let r = unsafe { (api.fpv_controls_set)(&c, 1) };
        if r != fpv::FPV_OK {
            log!("fpv_controls_set: {}", fpv::result_name(api, r));
        }
        set_action_label(api, false);
        self.first_run_defaults(api);

        let n = unsafe { (api.fpv_preset_count)() };
        let names: Vec<String> = (0..n).map(|i| fpv::cstr(unsafe { (api.fpv_preset_name)(i) })).collect();
        log!("presets: {}", names.join(", "));
        shared::with(|s| s.fpv_ready = true);
        if config::get().audio {
            crate::audio::start(api);
        }
    }

    /// The defaults this mod wants on a fresh libfpv setup, applied once:
    /// no prop damage. It is the player's setting in F8 afterwards, so it is
    /// only set the first time. (The RC link simulation keeps libfpv's own
    /// default: the links are from the pilot at the launch spot.)
    fn first_run_defaults(&mut self, api: &Api) {
        // The marker lives in libfpv's data folder, so every data folder (each
        // Windows user, a sandboxed AppData) gets the defaults once.
        let dir = std::path::PathBuf::from(self.host_strings[0].to_string_lossy().into_owned());
        let marker = dir.join("elden-ring-fpv.state");
        let state = std::fs::read_to_string(&marker).unwrap_or_default();
        if state.lines().any(|l| l.trim() == "defaults_applied=1") {
            return;
        }
        let opts = unsafe { (api.fpv_sim_get_options)() } | fpv::FPV_SIM_NO_DAMAGE;
        unsafe { (api.fpv_sim_set_options)(opts) };
        log!("first run: prop damage off (options {opts:#x})");
        // The fallback data folder may not be there yet.
        let _ = std::fs::create_dir_all(&dir);
        if let Err(e) = std::fs::write(&marker, "defaults_applied=1\n") {
            log!("first run: {} not written ({e}): the defaults come again next start", marker.display());
        }
    }

    // ------------------------------------------------------------------
    // Launch
    // ------------------------------------------------------------------
    fn launch(&mut self, api: &Api, scripted: bool) -> Result<(), String> {
        let player = game::main_player().ok_or("no player")?;
        let chr = chr_of(player);
        if player_hp(chr).unwrap_or(0) <= 0 {
            return Err("the character is dead".into());
        }
        if is_riding(chr) {
            return Err("still on Torrent".into());
        }
        let phys = game::physics(chr).ok_or("no physics module")?;
        let feet = hv(&phys.position);
        let cam = game::render_cam().ok_or("no camera")?;
        let (_, _, cam_fwd, _) = cam_axes(cam);
        let mut fwd = Vec3::new(cam_fwd.x, 0.0, cam_fwd.z);
        fwd = if fwd.length_squared() > 1e-4 { fwd.normalize() } else { HOST_FORWARD };

        let (ahead, ground) = launch_spot(feet, fwd);

        let rot = Quat::from_rotation_arc(HOST_FORWARD, fwd);
        let pos = world::to_fpv(ground);
        let mut desc: fpv::fpv_drone_desc = unsafe { std::mem::zeroed() };
        unsafe { (api.fpv_drone_desc_defaults)(&mut desc) };
        // The player's preset (libfpv's own choice in F8).
        desc.preset = std::ptr::null();
        desc.position = pos.to_array();
        desc.rotation = rot.to_array();
        // The pilot at the launch spot: the RC and video links from there.
        desc.pilot_position = (world::to_fpv(feet) + UP * PILOT_EYE).to_array();
        let mut drone: *mut fpv::fpv_drone = std::ptr::null_mut();
        rays::reset();
        rays::new_batch();
        let r = unsafe { (api.fpv_drone_create)(&desc, &mut drone) };
        if r != fpv::FPV_OK || drone.is_null() {
            return Err(format!("fpv_drone_create: {} ({})", fpv::result_name(api, r), fpv::last_error(api)));
        }
        unsafe { (api.fpv_set_view)(fpv::FPV_VIEW_FPV) };
        self.view = 0;
        // R counts from now on: libfpv keeps the presses since the last
        // poll, a radio switch flipped on foot too.
        let mut before = 0u32;
        unsafe { (api.fpv_control_poll)(CONTROL_REPAIR, &mut before) };

        let saved = save_character(chr);
        log!(
            "launch block {:?} blockpos ({:.1},{:.1},{:.1}) chunk ({:.1},{:.1},{:.1}) chr block {:?} origin {:?}",
            player.current_block_id,
            player.block_position.x,
            player.block_position.y,
            player.block_position.z,
            player.chr_ins.chunk_position.0,
            player.chr_ins.chunk_position.1,
            player.chr_ins.chunk_position.2,
            player.chr_ins.block_id,
            player.chr_ins.block_origin
        );
        log!(
            "LAUNCH{}: feet {:.2?}, drone at {:.2?} (Havok {:.2?}, {ahead:.1} m ahead), heading {:.2?}; saved {:?}",
            if scripted { " (autotest)" } else { "" },
            feet,
            pos,
            ground,
            fwd,
            saved
        );
        rays::log_two_sided(ground);
        // The bullets already there are no new blasts.
        self.blasts.clear();
        let _ = self.blasts.scan(ground);
        self.flight = Some(Flight {
            drone,
            first_sim_time: None,
            valid: false,
            saved,
            landing: None,
            drone_havok: ground,
            drone_rot: rot,
            started: log::elapsed(),
            cam: None,
            char_written: None,
            launched_by_script: scripted,
            impacts_logged: 0,
            ticks: 0,
            agl: None,
            last_ground: pos,
            still_for: 0.0,
            pin: pinned::Pin::default(),
            rooms: Default::default(),
            prev_fpv: None,
            teleport: None,
            spawn: pos,
            tunnels: 0,
            carrier: None,
            water: water::Water::default(),
            in_spring: false,
            ground: None,
            collide: false,
            trace_until: 0.0,
            traces: 0,
            no_ground: 0,
            no_ground_max: 0,
            no_frame_since: None,
            distance: 0.0,
            world_base: world_base(
                player.current_block_id,
                Vec3::new(player.block_position.x, player.block_position.y, player.block_position.z),
                true,
            ),
            fpv0: world::to_fpv(feet),
            returning: None,
            home_block: known_block(player),
            pilot_yaw: fwd.x.atan2(fwd.z),
            block_written: None,
            forced: None,
            override_orig: None,
            block_resets: 0,
            touch_left: 0,
            touch_next: 0.0,
            touches: 0,
            touch_gravity: false,
            touch_last: None,
            legacy: legacy::Footprints::new(),
            entry: None,
            #[cfg(feature = "debug-tools")]
            scan: None,
            over: None,
            unloaded: None,
            overworld_loaded: false,
            door_done: None,
            entry_next: 0.0,
            second_grace: false,
            falls_reset: 0,
            hp: None,
            hp_base: None,
            hittable: false,
            hits: 0,
            parked_for: 0.0,
            parked: false,
            home: world::to_fpv(feet),
            pilot: None,
            block0: origin_in_block(player, feet),
            playback: None,
        });
        // The recording's place in F8 > Replay's list.
        let level = CString::new(known_block(player).map_or("", replay::level)).unwrap_or_default();
        unsafe { (api.fpv_record_set_level)(level.as_ptr()) };
        FLYING.store(true, Ordering::Relaxed);
        set_action_label(api, true);
        let fl = self.flight.as_mut().unwrap();
        hide_hud(true, &mut fl.saved);
        // The stand-in (F8 > Fly > Pilot): until the drone is farther than
        // its distance (or with it off), the character stays itself where it
        // stands, in the piloting pose.
        let pc = pilot_config(api);
        let d = (pos - fl.home).length();
        if stand_in_wanted(false, &pc, d) {
            fl.hp_base = game::main_player().and_then(|p| player_hp(&p.chr_ins));
            // No death while the character stands in for the drone: the game
            // sets HP to 1 instead (events can still kill: logged).
            if let Some(d) = dbg_flags() {
                d.player_no_dead = true;
            }
            log!("stand-in: from the launch ({d:.1} m out, the stand-in from {:.0} m)", pc.stand_in_distance);
        } else {
            fl.pilot = Some(PilotView { goggles: true, since: log::elapsed(), on: true, put_at: feet, hold_frames: 0, feet: None });
            fl.pilot_yaw = game::main_player().and_then(|p| chr_yaw(&p.chr_ins)).unwrap_or(fl.pilot_yaw);
            log!("stand-in: {}; the character stays itself at the launch spot", stand_in_why(&pc));
        }
        write_flight_marker(&self.dir, &fl.saved);
        Ok(())
    }

    // ------------------------------------------------------------------
    // Each frame of a flight
    // ------------------------------------------------------------------
    fn fly(&mut self, api: &Api, dt: f32) {
        let Some(player) = game::main_player() else { return };
        let chr = chr_of(player);
        if player_hp(chr).unwrap_or(0) <= 0 {
            self.finish(api, "the character died");
            return;
        }
        let Some(phys) = game::physics(chr) else { return };
        let f = self.flight.as_mut().unwrap();

        // The landing: the character is put down, the drone is gone.
        if let Some(l) = &mut f.landing {
            phys.position = game::to_hv(l.target);
            phys.chr_proxy_pos_update_requested = true;
            phys.is_falling = false;
            if l.frames_left == 0 {
                let why = if l.returned { "returned" } else { "landed" };
                self.finish(api, why);
            } else {
                l.frames_left -= 1;
            }
            return;
        }

        // Did the game move the character (a warp, a cutscene)?
        let now = hv(&phys.position);
        if let Some(w) = f.char_written {
            if (now - w).length() > 5.0 {
                log!("the game moved the character from {:.1?} to {:.1?} during the flight", w, now);
            }
        }

        // (The frame of the last tick: none yet at the first.)
        let velocity = if f.valid { Vec3::from_array(self.frame.velocity) } else { Vec3::ZERO };
        let dt = mesh::uneven(dt.clamp(0.0, 0.25));
        // (In a replay the drone's surroundings stay the ones where it waits.)
        if !f.replaying() {
            mesh::frame(api, self.sw.mesh, f.drone_havok, velocity);
        }
        self.record_place(api);
        let f = self.flight.as_mut().unwrap();
        rays::new_batch();
        let start = std::time::Instant::now();
        let r = unsafe { (api.fpv_drone_tick)(f.drone, dt, &mut *self.frame) };
        mesh::took(start.elapsed(), start);
        if r != fpv::FPV_OK {
            log_every!(2.0, "fpv_drone_tick: {}", fpv::result_name(api, r));
            self.no_frame();
            return;
        }
        if !somewhere(&self.frame) {
            log_every!(2.0, "libfpv's drone is nowhere: at {:?}, turned {:?}", self.frame.position, self.frame.rotation);
            // The last good one again, and the live drone back where it was.
            shared::with(|s| self.frame.clone_from(&s.frame));
            if f.no_frame_since.is_none() && !f.replaying() {
                let back = f.prev_fpv.unwrap_or(f.last_ground + UP * 0.5);
                unsafe { (api.fpv_drone_reset)(f.drone, back.to_array().as_ptr(), Quat::IDENTITY.to_array().as_ptr()) };
                f.teleported(back);
            }
            self.no_frame();
            return;
        }
        f.no_frame_since = None;
        f.ticks += 1;
        if !self.replay_tick(api) {
            return;
        }
        let f = self.flight.as_mut().unwrap();
        let frame = &*self.frame;
        // A replay's frames are the recording's: drawn, and the world loaded
        // around them, but nothing in the game happens to that drone.
        let replaying = f.replaying();
        // Skip the first frames: they can still show the origin. (Not a
        // replay's, whose clock is the recording's, nor those after one, when
        // the drone's own is held.)
        match f.first_sim_time {
            _ if f.playback.is_some() => {}
            None => {
                f.first_sim_time = Some(frame.sim_time);
                return;
            }
            Some(t0) if !f.valid => {
                if frame.sim_time < t0 + 0.05 {
                    return;
                }
                f.valid = true;
                log!("flight frames valid at sim time {:.3}", frame.sim_time);
            }
            _ => {}
        }

        // A replay's drone is where the recording says.
        let mut pos = if replaying { Vec3::from_array(frame.position) } else { self.live_position(api) };
        let f = self.flight.as_mut().unwrap();
        let frame = &*self.frame;
        if frame.flags & fpv::FPV_DRONE_WAITING_FOR_GROUND != 0 {
            log_every!(2.0, "libfpv holds the drone until the ground under it loads (after a respawn or a replay)");
        }
        let new_havok = world::to_havok(pos);
        if f.playback.is_none() {
            f.distance += (new_havok - f.drone_havok).length().min(50.0);
        }
        f.drone_havok = new_havok;
        f.drone_rot = Quat::from_array(frame.rotation);
        // Ground under the drone: the test scripts' height hold, and a sign
        // of collision not loaded yet (no ground within 300 m over land).
        // Riding a lift its centre can seem to be under the plate for a frame
        // (`rays::on_the_move`): from over it.
        let over = if f.parked && frame.velocity[1].abs() > RIDING { RIDING_SLACK } else { 0.0 };
        let under = game::cast_ray_body(f.drone_havok + UP * over, -UP * 300.0, game::RAY_FILTER_MAP);
        f.agl = under.map(|g| f.drone_havok.y - g.point.y);
        let now = log::elapsed();
        f.carrier = f.carrier.filter(|c| now - c.sat < CARRIED_FOR).and_then(|c| {
            let to = world::to_fpv(game::body_pose(c.body)?.pos);
            Some(Carrier { pos: to, velocity: if dt > 0.0 { (to - c.pos) / dt } else { c.velocity }, ..c })
        });
        if let Some(g) = under.filter(|_| !replaying && f.agl.is_some_and(|a| a.abs() < PARK_AGL)).filter(|g| rays::on_the_move(g.body)) {
            f.carrier = match f.carrier {
                Some(c) if c.body == g.body => Some(Carrier { sat: now, ..c }),
                _ => game::body_pose(g.body).map(|p| Carrier { body: g.body, sat: now, pos: world::to_fpv(p.pos), velocity: Vec3::ZERO, sunk: 0 }),
            };
        }
        #[cfg(feature = "debug-tools")]
        debug::lift_frame(f);
        if let Some(a) = f.agl {
            if a < 150.0 {
                f.last_ground = pos - UP * a;
            }
        }
        if f.agl.is_none() {
            f.no_ground += 1;
            if f.no_ground == 1 {
                log!("no ground under the drone at {:.1?} ({:.0} km/h)", pos, frame.speed_kmh);
            }
            if f.no_ground % 60 == 1 {
                diagnose_filters(f.drone_havok);
            }
        } else if f.no_ground > 0 {
            f.no_ground_max = f.no_ground_max.max(f.no_ground);
            log!("ground under the drone again after {} frames", f.no_ground);
            f.no_ground = 0;
        }

        self.replay_wait(api);
        // The live drone, flying: not in a replay, nor on the way back to it.
        let live = self.flight.as_ref().is_some_and(|f| f.playback.is_none());

        // R: repair and set upright where it is.
        let mut presses = 0u32;
        unsafe { (api.fpv_control_poll)(CONTROL_REPAIR, &mut presses) };
        if presses > 0 && live {
            self.repair(api);
        }
        let f = self.flight.as_mut().unwrap();

        // The pilot at the launch spot (where the character stands there, or
        // the stand-in): the RC and video links from there, and the GPS home
        // (libfpv's "The pilot", "GPS and the home point").
        let pilot_feet = if f.pilot_on() { world::to_fpv(hv(&phys.position)) } else { f.home };
        let pilot = (pilot_feet + UP * PILOT_EYE).to_array();
        unsafe { (api.fpv_drone_set_pilot_position)(f.drone, pilot.as_ptr()) };
        unsafe { (api.fpv_gps_set_home)(pilot.as_ptr()) };

        // The stand-in (F8 > Fly > Pilot): beyond its distance from the
        // launch spot the character stands in for the drone; back within the
        // return distance it goes back there as itself.
        // (A replay needs the character with its drone, for the world there.)
        if !live && f.goggles_home() {
            self.stand_in_start(0.0, "a replay");
        } else if live && f.landing.is_none() && f.returning.is_none() && (f.standing_in() || f.goggles_home()) {
            let pc = pilot_config(api);
            let d = (pos - f.home).length();
            let want = stand_in_wanted(f.standing_in(), &pc, d);
            if want && !f.standing_in() {
                self.stand_in_start(d, "the distance");
            } else if !want && f.standing_in() {
                self.stand_in_end(d, &pc);
            }
        }
        let f = self.flight.as_mut().unwrap();
        let frame = &*self.frame;

        // F: the drone left flying while the character is away. Where the
        // ground under it isn't loaded any more it would fall through the
        // world: back onto the last ground it flew over.
        if live && f.pilot.is_some() && f.agl.is_none() {
            let g = f.last_ground;
            if pos.y < g.y - LEFT_DRONE_FALL {
                let to = g + UP * 0.3;
                log_every!(2.0, "pilot view: the drone fell through ground that isn't loaded ({pos:.1?}); back on the last ground at {to:.1?}");
                let rot = frame.rotation;
                rays::new_batch();
                unsafe { (api.fpv_drone_reset)(f.drone, to.to_array().as_ptr(), rot.as_ptr()) };
                f.teleported(to);
                pos = to;
                f.drone_havok = world::to_havok(to);
            }
        }
        // The pilot view: the character is the game's; held where it was put
        // down for its first frames; a jump (a grace, a portal) ends the
        // flight.
        let pilot_on = f.pilot_on();
        let pilot_view = f.pilot_view();
        let mut travelled = None;
        if let Some(p) = f.pilot.as_mut().filter(|p| p.on) {
            if p.hold_frames > 0 {
                p.hold_frames -= 1;
                phys.position = game::to_hv(p.put_at);
                phys.chr_proxy_pos_update_requested = true;
                phys.is_falling = false;
            }
            let feet = world::to_fpv(hv(&phys.position));
            if let Some(prev) = p.feet.filter(|prev| (feet - *prev).length() > PILOT_WARP) {
                travelled = Some((prev, feet));
            }
            p.feet = Some(feet);
        }
        if let Some((from, to)) = travelled {
            log!("pilot view: the character went from {from:.1?} to {to:.1?} (a grace, a portal)");
            self.finish(api, "the character travelled in the pilot view");
            return;
        }
        // Itself at the launch spot with the goggles on: not drawn in the LOS
        // view (the camera is at its eyes).
        if self.flight.as_ref().is_some_and(|f| f.goggles_home() && f.pilot_on()) {
            chr.chr_flags1c5.set_enable_render(self.view != 2);
        }
        let f = self.flight.as_mut().unwrap();
        let frame = &*self.frame;

        // The carry: not in the pilot view (the character is the game's).
        // On the way there (F) the character is carried to the launch spot
        // instead of the drone, which flies on: the anchor of the steps that
        // load the maps (touchdowns, a dungeon's door and grace).
        if pilot_on {
            f.rooms.end();
        } else {
            let going = f.pilot.is_some();
            let apos = if going { f.home + UP * 1.0 } else { pos };
            let from = if going { world::to_havok(apos) } else { f.drone_havok };
            let agl = if going { game::cast_ray(from, -UP * 300.0, game::RAY_FILTER_MAP).map(|g| from.y - g.y) } else { f.agl };
            // The hidden character goes with the drone: the world streams and
            // the enemies react around it.
            // Never inside the ground: on low passes the root stays on it.
            let below = agl.unwrap_or(f32::MAX).max(0.0);
            let mut carry = from - UP * config::get().carry_height.min(below);
            let mut on_ground = false;
            if self.sw.carry_ground {
                // On the ground under the drone: the detailed collision first,
                // the coarse one where that isn't loaded.
                let g = match agl {
                    Some(a) => Some(from - UP * a),
                    None => game::cast_ray(from, -UP * 1000.0, 0x0200_0000),
                };
                if let Some(g) = g {
                    carry = g + UP * 0.05;
                    on_ground = true;
                }
            }
            let now = log::elapsed();
            // Launched before the game knew the player's map (right after
            // loading into a legacy dungeon): take it as soon as it does.
            if f.world_base.is_none() {
                if let Some(pl) = game::main_player().filter(|p| p.current_block_id.0 != -1) {
                    let bp = Vec3::new(pl.block_position.x, pl.block_position.y, pl.block_position.z);
                    if f.block0.is_none() {
                        f.block0 = origin_in_block(pl, hv(&phys.position));
                    }
                    if let Some(b) = world_base(pl.current_block_id, bp, false) {
                        // Where the character is now (with the drone), not
                        // where it was launched: the launch spot stays.
                        f.world_base = Some(b);
                        f.fpv0 = world::to_fpv(hv(&phys.position));
                        f.home_block = Some(pl.current_block_id);
                        log!("the player's block is known now: {}", maps::name(pl.current_block_id));
                    }
                }
            }
            let dg = f.global_of(apos);
            let hit_now = game::main_player().map(|p| maps::current_hit(p)).unwrap_or(u64::MAX);
            let hit_map = maps::hit_block(hit_now);
            let world = f.world();
            let in_legacy = hit_map.area() != world && hit_map.area() != 255;
            let loaded = maps::loaded();
            let overworld_loaded = loaded.iter().any(|b| b.area() == world);
            if in_legacy && overworld_loaded != f.overworld_loaded {
                log!(
                    "legacy: the overworld is {} (the character's collision: {})",
                    if overworld_loaded { "loaded" } else { "not loaded" },
                    maps::hit_name(hit_now)
                );
            }
            f.overworld_loaded = overworld_loaded;
            // Lit overworld graces near the drone whose map is loaded: ways out
            // of a dungeon where there is no ground under the drone.
            let overworld_graces = &f.legacy.overworld;
            let exit_spots = |dg: Vec3| -> Vec<maps::LegacyGrace> {
                overworld_graces
                    .iter()
                    .filter(|g| {
                        Vec3::new(g.pos.x - dg.x, 0.0, g.pos.z - dg.z).length() <= EXIT_REACH
                            && loaded.iter().any(|l| l.0 == g.map.0)
                            && maps::event_flag(g.flag)
                    })
                    .copied()
                    .collect()
            };
            // A visit to a grace under way: done once the game did what it is
            // for, given up after a while.
            let mut next_grace = false;
            if let Some(e) = f.entry {
                let done = match e.kind {
                    EntryKind::Enter => hit_map.0 == e.map.0,
                    // Any of the door's dungeons (Leyndell's two capitals).
                    EntryKind::Door => {
                        let door = self.doors.list.get((-1 - e.key) as usize).copied();
                        loaded.iter().any(|l| door.map_or(l.0 == e.map.0, |d| d.leads_to(*l)))
                    }
                    // An overworld grace near the drone, or a door of the
                    // dungeon on an overworld tile, is loaded.
                    EntryKind::Anchor => {
                        hit_map.area() == world
                            || dg.is_some_and(|dg| !exit_spots(dg).is_empty())
                            || self.doors.list.iter().any(|d| d.leads_to(e.map) && d.tile_loaded(&loaded))
                    }
                    EntryKind::Exit => hit_map.area() == world,
                    EntryKind::Inner => loaded.iter().any(|l| l.0 == e.map.0),
                };
                let check = entry_check(&e, done, now, f.door_done, hit_map.area() == world);
                if check == EntryCheck::Done {
                    log!(
                        "legacy {:?}: done at the grace {:.1?} after {:.2} s, the character's collision {}; back with the drone",
                        e.kind,
                        e.grace,
                        now - e.started,
                        maps::hit_name(hit_now)
                    );
                    if e.kind == EntryKind::Door {
                        f.door_done = Some(now);
                        self.doors.visited((-1 - e.key) as usize, true);
                        #[cfg(feature = "debug-tools")]
                        if crate::msb::DUMP_DOORS.load(Ordering::Relaxed) {
                            crate::msb::dump_hit(hit_now);
                        }
                    }
                    if e.kind == EntryKind::Inner {
                        f.door_done = Some(now);
                        // The map's floors come in now: a touchdown on the one
                        // under the drone, before any grace.
                        f.entry_next = now + INNER_SETTLE;
                        self.legacy_rest.push((e.kind, e.key, now + INNER_REST));
                    }
                    // Going home: outside now, the launch spot has its time
                    // to load from here.
                    if let Some(r) = f.returning.as_mut().filter(|_| e.kind == EntryKind::Exit) {
                        r.since = now;
                    }
                    f.second_grace = false;
                    f.entry = None;
                } else if let EntryCheck::GiveUp(rest) = check {
                    log!(
                        "legacy {:?}: nothing at {:.1?} for {} after {:.1} s (floor found: {}, collision {}); not there again for {:.0} s",
                        e.kind,
                        e.grace,
                        maps::name(e.map),
                        now - e.started,
                        e.floor.is_some(),
                        maps::hit_name(hit_now),
                        rest
                    );
                    self.legacy_rest.push((e.kind, e.key, now + rest));
                    if e.kind == EntryKind::Door {
                        self.doors.visited((-1 - e.key) as usize, false);
                    }
                    next_grace = e.kind == EntryKind::Enter && !f.second_grace;
                    f.second_grace = next_grace;
                    f.entry = None;
                }
            }
            // On a floor of a map that is no dungeon to the drone (Shadow Keep's
            // storehouse, over the keep itself, or a cave): no steps, which would
            // take the character out of it, and the game would unload it around
            // the drone. The touchdowns keep it on the floors under the drone,
            // wherever those lead. Out of it over nothing at all: into the dungeon
            // it is in, which the game may have to load first.
            let inside = in_legacy && !legacy::is_dungeon(hit_map);
            let inside_of = legacy::inner(hit_map).filter(|_| f.no_ground > EXIT_AFTER_FRAMES).map(|i| i.parent);
            // The other way: the character is in the dungeon, and the map inside
            // it is wanted: the launch spot's, going home, or the one whose rooms
            // the drone is in.
            let homeward = going || f.returning.is_some();
            let wanted = if homeward { f.home_block } else { dg.and_then(|dg| f.legacy.inner_at(dg, world)) };
            let wanted = wanted.filter(|m| legacy::inner(*m).is_some_and(|i| i.parent.0 == hit_map.0));
            let wanted_loaded = wanted.is_some_and(|m| loaded.iter().any(|l| l.0 == m.0));
            // Which loaded dungeon the drone is over, and how far it is from the
            // one the character is in.
            let over = dg.and_then(|dg| f.legacy.over(dg, &loaded, hit_map, world)).map(|fp| fp.map);
            if over != f.over {
                log!(
                    "legacy: the drone is {} (the character's collision: {})",
                    match over {
                        Some(m) => format!("over {}", maps::name(m)),
                        None => "over no legacy dungeon".into(),
                    },
                    maps::hit_name(hit_now)
                );
                f.over = over;
            }
            let current = if in_legacy { f.legacy.maps.iter().find(|fp| fp.map.0 == hit_map.0) } else { None };
            // Near the dungeon the character is in: touchdowns only on its own
            // floors. The overworld's low-detail stand-in over it would take
            // the character out again.
            // (But into a map inside it, once that is there.)
            let into = wanted_loaded
                && (f.door_done.is_none_or(|t| now - t > INNER_SETTLE) && !homeward || agl.is_some_and(|a| a < INNER_NEAR));
            let stay = !into && current.is_some_and(|fp| dg.is_some_and(|dg| fp.distance(dg) <= legacy::LEAVE_MARGIN));
            // A dungeon the drone is over that the game has not loaded (only
            // from the overworld: its doors are overworld floors).
            let unloaded =
                if hit_map.area() == world { dg.and_then(|dg| f.legacy.unloaded_near(dg, &loaded, world)).map(|fp| fp.map) } else { None };
            if unloaded != f.unloaded {
                if let Some(m) = unloaded {
                    let doors = self.doors.list.iter().filter(|d| d.leads_to(m)).count();
                    log!("legacy: the drone is over {} (not loaded; {doors} doors known)", maps::name(m));
                }
                f.unloaded = unloaded;
            }
            // A touchdown due now goes before a step: the ground under the drone
            // may be the dungeon's own floor, where a grace takes seconds. But
            // where a grace came to nothing, one more goes first: by then the
            // dungeon's floors are there, and at a grace the game often keeps
            // the land around it loaded.
            let touch = if f.entry.is_none() && !next_grace && !f.scanning() && f.touch_left == 0 {
                self.sw
                    .touch_due(agl, apos, f.touch_last, f.ground.map(|g| g.time), now, f.touch_next)
                    .filter(|_| !stay || floor_under(from).is_some_and(|h| maps::hit_block(h).0 == hit_map.0))
            } else {
                None
            };
            // Not during a scan (test): its touches would undo each entry.
            if self.sw.legacy_entry && touch.is_none() && f.entry.is_none() && !f.scanning() && f.touch_left == 0 && now >= f.entry_next {
                f.entry_next = now + 0.25;
                // (Going home the map inside is wanted at once.)
                self.legacy_rest.retain(|(k, _, t)| *t > now && !(homeward && *k == EntryKind::Inner));
                if let Some(dg) = dg {
                    // Where the character can go: (map, spot, key, lit flag to
                    // check or 0).
                    let graces = |gs: &[maps::LegacyGrace]| -> Vec<(eldenring::cs::BlockId, Vec3, i64, u32)> {
                        gs.iter().map(|g| (g.map, g.pos, g.flag as i64, g.flag)).collect()
                    };
                    let home_outside = homeward && f.home_block.is_some_and(|b| maps::is_world(b.area()));
                    let leaving = !stay
                        && f.no_ground > EXIT_AFTER_FRAMES
                        && current.is_some_and(|fp| home_outside || fp.distance(dg) <= legacy::EXIT_NEAR);
                    let not_loaded = |m: &eldenring::cs::BlockId| !loaded.iter().any(|l| l.0 == m.0);
                    let step = match wanted.or(inside_of).filter(not_loaded) {
                        Some(m) => LegacyStep::Inner(m),
                        None => {
                            let over = if inside { inside_of } else { over };
                            legacy_step(over, hit_map, current.map(|fp| fp.map), unloaded, leaving)
                        }
                    };
                    // On the ground outside, by the dungeon: the character stands
                    // there too, and with it in the dungeon the game would
                    // unload that ground under the drone.
                    let outside = || agl.is_some_and(|a| a < PARK_AGL) && floor_under(from).is_some_and(|h| maps::is_near_tile(maps::hit_block(h)));
                    let step = if matches!(step, LegacyStep::Enter(_)) && outside() { LegacyStep::None } else { step };
                    let (spots, kind) = match step {
                        LegacyStep::Enter(m) => {
                            let mut spots = f.legacy.maps.iter().find(|fp| fp.map.0 == m.0).map(|fp| graces(&fp.graces)).unwrap_or_default();
                            // Going home to a map inside it: the floor that
                            // loads that one is the dungeon's too.
                            let home = f.home_block.filter(|_| homeward).and_then(legacy::inner);
                            spots.extend(home.filter(|i| i.parent.0 == m.0).map(|i| (m, i.door, legacy::INNER_KEY, 0)));
                            (spots, EntryKind::Enter)
                        }
                        LegacyStep::Door(m) => (
                            self.doors
                                .list
                                .iter()
                                .enumerate()
                                .filter(|(i, d)| d.leads_to(m) && self.doors.usable(*i))
                                .map(|(i, d)| (d.map, d.pos, -1 - i as i64, 0))
                                .collect(),
                            EntryKind::Door,
                        ),
                        // Out: an overworld grace near the drone, or the
                        // dungeon's doors (overworld floors at its gates) once
                        // their tiles are loaded. Until then the anchor: the
                        // character in the dungeon at its doors or graces, where
                        // the game loads the overworld by the way out (only
                        // Stormveil's graces stand on its ways out).
                        LegacyStep::Out(_) => {
                            let fp = current.expect("a way out of the dungeon the character is in");
                            let doors = |loaded_only: bool| -> Vec<(eldenring::cs::BlockId, Vec3, i64, u32)> {
                                self.doors
                                    .list
                                    .iter()
                                    .enumerate()
                                    .filter(|(_, d)| d.leads_to(fp.map) && (!loaded_only || d.tile_loaded(&loaded)))
                                    .map(|(i, d)| (d.map, d.pos, -1 - i as i64, 0))
                                    .collect()
                            };
                            let mut out = graces(&exit_spots(dg));
                            out.extend(doors(true));
                            if out.is_empty() {
                                let mut anchor: Vec<(eldenring::cs::BlockId, Vec3, i64, u32)> = legacy::exits(fp.map)
                                    .into_iter()
                                    .enumerate()
                                    .map(|(i, p)| (fp.map, p, legacy::EXIT_KEY - i as i64, 0))
                                    .collect();
                                anchor.extend(doors(false));
                                anchor.extend(graces(&fp.graces));
                                (anchor, EntryKind::Anchor)
                            } else {
                                (out, EntryKind::Exit)
                            }
                        }
                        LegacyStep::Inner(m) => {
                            let way = legacy::inner_way(hit_map, m).map(|(at, key)| (m, at, key, 0));
                            (way.into_iter().collect(), EntryKind::Inner)
                        }
                        LegacyStep::None => (Vec::new(), EntryKind::Enter),
                    };
                    let reach = if home_outside { f32::MAX } else { EXIT_REACH };
                    for (d, (map, spot, key, flag)) in rank_spots(spots, kind, dg, reach, &self.legacy_rest) {
                        // Graces: lit ones above ground only.
                        let mut cover = None;
                        if flag != 0 {
                            if !maps::event_flag(flag) {
                                continue;
                            }
                            let at = from + (spot - dg);
                            cover = game::cast_ray(at + UP * 120.0, -UP * 118.0, game::RAY_FILTER_MAP).map(|h| h.y - at.y);
                            if cover.is_some_and(|c| c > ENTRY_MAX_COVER) {
                                continue;
                            }
                        }
                        log!(
                            "legacy {kind:?}: the character goes to {} {} at {:.1?} ({d:.0} m from the drone, {:?} m under cover)",
                            match key {
                                _ if flag != 0 => "the lit grace of",
                                _ if kind == EntryKind::Enter => "the door inside",
                                legacy::INNER_KEY | legacy::INNER_OUT_KEY => "the floor that loads",
                                ..=legacy::EXIT_KEY => "the way out of",
                                _ => "the door of",
                            },
                            maps::name(map),
                            spot,
                            cover.map(|c| c.round())
                        );
                        f.entry = Some(Entry { map, kind, grace: spot, key, started: now, floor: None });
                        break;
                    }
                }
            }
            f.touch_gravity = false;
            if let (Some(mut e), Some(dg)) = (f.entry, dg) {
                let at = from + (e.grace - dg);
                #[cfg(feature = "debug-tools")]
                debug::floors_at(&e, at, hit_now, now);
                // At a door (a door visit, or an anchor or exit there): the floor
                // may be lower or higher than the one it was measured on, or that
                // one is not loaded now (a distant view's). Some known ways out
                // are at graces.
                let near = if e.key < 0 && !legacy::is_exit(e.key) {
                    game::cast_ray(at + UP * 1.5, -UP * 3.0, game::RAY_FILTER_MAP)
                        .or_else(|| game::cast_ray(at + UP * 60.0, -UP * 120.0, game::RAY_FILTER_MAP))
                } else {
                    floor_at_grace(at, |b| e.kind.stands_on(b, e.map, world))
                };
                match near {
                    Some(g) => {
                        if e.floor.is_none() {
                            log!("legacy: the floor there is found ({:+.2} m) after {:.2} s", g.y - at.y, now - e.started);
                            e.floor = Some(now);
                        }
                        carry = g + UP * 0.03;
                        f.touch_gravity = true;
                    }
                    // Not streamed in yet: held there without gravity.
                    None => carry = at + UP * 0.1,
                }
                on_ground = true;
                f.entry = Some(e);
            }
            // Test: the floor material on a grid around the drone.
            #[cfg(feature = "debug-tools")]
            if f.entry.is_none() {
                if let Some(c) = debug::scan_frame(f, phys.material_info.hit_material, dg, hit_now) {
                    carry = c;
                    on_ground = true;
                }
            }
            // What the ground under the drone is made of (water.rs): the floor
            // the character stood on at the last touchdown.
            let material = phys.material_info.hit_material;
            if material > 0 && f.entry.is_none() && !f.scanning() {
                if let Some(at) = f.touch_last {
                    f.ground = Some(water::Ground { material, at, time: now });
                }
            }
            // Near the ground, touchdowns every 2 m of travel instead, so that
            // the ground's material is the one under the drone.
            // Hovering there, one every 2 s keeps it known; and they come up to
            // every 0.1 s there instead of every 0.5 s.
            // Touchdowns: the character on the ground under the drone for a few
            // frames, as if it walked there, so the game takes the collision
            // there as the one it stands on (its map, draw groups, region, and
            // the legacy dungeon it leads to).
            if let Some(next) = touch {
                let a = agl.unwrap_or(0.0);
                f.touch_next = next;
                f.touch_last = Some(apos);
                f.touch_left = self.sw.touch_frames.max(1);
                f.touches += 1;
                if f.touches <= 5 || f.touches.is_multiple_of(200) {
                    log!("touch #{} at {:.1} m under the drone, hit {}", f.touches, a, maps::hit_name(hit_now));
                }
            }
            // Parked: the drone sitting on the ground (landed, set down on a
            // lift) for a moment. The character stands under it the whole
            // time, on its feet: what the game wants the player standing on
            // (a lift's plate, a trigger) sees it there, and it rides what
            // the drone rides.
            let resting = !going && f.landing.is_none() && f.entry.is_none() && agl.is_some_and(|a| a < PARK_AGL);
            f.parked_for = if resting { f.parked_for + dt } else { 0.0 };
            let parked = f.parked_for >= PARK_TIME;
            let on = if parked { floor_under(from) } else { None };
            // Not on a distant view's floor over the dungeon it is in: that
            // would take it out of there, as touchdowns on it would.
            let stands = !stay || on.map(maps::hit_block).is_none_or(|b| b.0 == hit_map.0 || maps::is_near_tile(b));
            if parked != f.parked {
                f.parked = parked;
                if parked {
                    log!(
                        "parked: the drone sits on {}; the character {}",
                        maps::hit_name(on.unwrap_or(hit_now)),
                        if stands { "stands under it" } else { "stays in the dungeon" }
                    );
                } else {
                    log!("parked: the drone is off the ground again");
                }
            }
            if parked && stands && !f.scanning() {
                f.touch_left = f.touch_left.max(1);
            }
            if f.touch_left > 0 && f.entry.is_none() && !f.scanning() {
                f.touch_left -= 1;
                if let Some(a) = agl {
                    // On what the character stands on there, or the game
                    // wouldn't take it for its floor: over a roof the drone
                    // would have the room it came from around it.
                    let a = if parked { a } else { walkable(from, a) };
                    carry = from - UP * (a - 0.03);
                    on_ground = true;
                    f.touch_gravity = self.sw.touch_gravity;
                }
            }
            // Never falling: a fall the game times or measures would end in
            // its scripted fall death, which PlayerNoDead doesn't stop.
            if phys.is_falling || game::fall(chr).is_some_and(|fl| fl.fall_timer > 0.0) {
                f.falls_reset += 1;
                if f.falls_reset <= 5 {
                    log!(
                        "the character was falling (timer {:.2} s); reset",
                        game::fall(chr).map(|fl| fl.fall_timer).unwrap_or(-1.0)
                    );
                }
            }
            phys.is_falling = false;
            if let Some(fl) = game::fall(chr) {
                fl.fall_timer = 0.0;
            }
            phys.position = game::to_hv(carry);
            phys.chr_proxy_pos_update_requested = true;
            f.char_written = Some(carry);
            f.collide = on_ground;
            // The game's attacks reach the character only where it stands in
            // for the drone: at the drone, not on a touchdown under it or on
            // its way home.
            f.hittable = live && !going && (!on_ground || f.parked) && f.entry.is_none() && f.landing.is_none() && f.returning.is_none();
            apply_flying_character(chr, self.sw.carry_ground && on_ground, on_ground, f.touch_gravity, f.hittable);
            if in_legacy {
                let view = Vec3::from_array(frame.camera.forward);
                f.rooms.frame(chr, hit_map, hit_now, from, Vec3::from_array(frame.velocity), view, now);
            } else {
                f.rooms.end();
            }
            let standing = phys.standing_on_solid_ground;
            let hp = player_hp(chr);
            // A hit on the character is a hit on the drone: the props take
            // it and the character keeps its HP (and anything else that took
            // HP while it stood in: the drone's business).
            if f.landing.is_none() && f.returning.is_none() && !going {
                if let (Some(base), Some(now_hp)) = (f.hp_base, hp) {
                    if now_hp < base {
                        let lost = base - now_hp;
                        let max = player_max_hp(chr).unwrap_or(base).max(1);
                        match hit_damage(lost, max).filter(|_| f.hittable) {
                            Some(amount) => {
                                f.hits += 1;
                                let r = unsafe { (api.fpv_drone_damage_props)(f.drone, -1, amount) };
                                log!(
                                    "hit #{}: the drone was hit ({lost} HP of {max}): {amount:.2} damage to each prop ({})",
                                    f.hits,
                                    fpv::result_name(api, r)
                                );
                            }
                            None => log_every!(5.0, "the character lost {lost} HP standing in (not a hit on the drone); put back"),
                        }
                        set_player_hp(chr, base);
                    } else if now_hp > base {
                        f.hp_base = Some(now_hp);
                    }
                }
            }
            let hp = player_hp(chr);
            if hp != f.hp {
                if f.hp.is_some() {
                    log!("the character's HP {:?} -> {:?}", f.hp, hp);
                }
                f.hp = hp;
            }
            if let Some(pl) = game::main_player() {

                if self.sw.force_block {
                    // In a legacy dungeon (its collision under the character):
                    // that map is the player's block, as on foot.
                    let area = if self.sw.legacy_block && in_legacy { hit_map.area() } else { self.sw.legacy };
                    let legacy = (area != 0)
                        .then(|| maps::legacy_maps().into_iter().find(|l| l.block.area() == area))
                        .flatten();
                    force_block(pl, f, world::to_fpv(carry), legacy, self.sw.origin_override);
                }
                log_every!(
                    2.0,
                    "character: block {:?} blockpos ({:.1},{:.1},{:.1}) chr block {:?} chunk ({:.1},{:.1},{:.1}) origin {:?} on ground {} (ground mode {})",
                    pl.current_block_id,
                    pl.block_position.x,
                    pl.block_position.y,
                    pl.block_position.z,
                    pl.chr_ins.block_id,
                    pl.chr_ins.chunk_position.0,
                    pl.chr_ins.chunk_position.1,
                    pl.chr_ins.chunk_position.2,
                    pl.chr_ins.block_origin,
                    standing,
                    on_ground
                );
            }

        }

        // The camera: the goggles, the chase camera, or the pilot's eyes at
        // the launch spot watching the drone.
        // In the pilot view the game's own camera and HUD (the drone model
        // and the listener from it: `task_after_camera`).
        let eye = f.home + UP * PILOT_EYE;
        // A replay's free camera, flown around the drone by the player: from
        // any of the drone's views.
        let free = replaying && frame.camera_kind == fpv::FPV_CAMERA_FREE && !pilot_view;
        FREE_CAMERA.store(free, Ordering::Relaxed);
        #[cfg(feature = "debug-tools")]
        if free {
            self.dbg.replay_seen.camera(&frame.camera);
        }
        // What the renderer draws: the drone's (lens and OSD in FPV only, 0),
        // or the game's in the pilot view (3) with the drone model from its
        // camera. The free camera's picture is a clean one, as the chase
        // view's (1).
        let shown = if pilot_view { 3 } else if free { 1 } else { self.view };
        let scene = if pilot_view {
            f.cam = None;
            None
        } else {
            let (cw, cam) = if free {
                (camera_from(frame, &frame.camera, false), frame.camera)
            } else {
                camera_from_frame(frame, self.view, if replaying { replays::recorded_eye(frame) } else { eye })
            };
            f.cam = Some(cw);
            write_camera(&cw);
            hide_hud_frame();
            // In the LOS view libfpv hears the drone and draws its collision
            // view from the mod's own camera (at home, not under the drone);
            // in the others the player can choose to hear it from the pilot
            // (F8), who faces as at the launch.
            // (The free camera has libfpv's own ear.)
            let (p, r) = if libfpv_view(self.view) == fpv::FPV_VIEW_PILOT { listener_of(&cam) } else { pilots_ears(eye, f.pilot_yaw) };
            if !free {
                f.set_listener(api, p, r);
            }
            Some(scene3d(frame, shown, &cw, &cam, f.drone_havok))
        };
        if let Some(cw) = f.cam.filter(|_| self.view != 0) {
            let got = game::render_cam().map(|c| cam_axes(c));
            log_every!(
                2.0,
                "view {}: camera written at {:.2?} looking {:.2?} fov {:.1}; the render camera is at {:.2?} looking {:.2?}",
                self.view,
                cw.pos,
                cw.forward,
                cw.fov.to_degrees(),
                got.map(|g| g.3),
                got.map(|g| g.2)
            );
        }

        if live {
            self.live_effects(api, dt, pos);
        }
        let f = self.flight.as_mut().unwrap();
        let frame = &*self.frame;
        // The pilot at the launch spot, in the piloting pose while the radio
        // is in use (and the player has the pose on).
        let pose = frame.flags & fpv::FPV_DRONE_RADIO_ACTIVE != 0 && pilot_pose_on(api);
        // Until the character takes its place in the pilot view. While the
        // character is itself at the launch spot the stand-in is kept there
        // hidden and posed, for a hand-over without a jump.
        if f.returning.is_none() && !pilot_view {
            self.stand_in.fly(log::elapsed(), f.home_havok(), f.pilot_yaw, pose, self.view != 2 && !pilot_on);
        }
        // The character's own pose: at the launch spot as itself, and kept
        // while it is carried, so it comes back posed.
        if pilot_view {
            self.home_pose.release(chr);
        } else {
            self.home_pose.step(chr, log::elapsed(), pose);
        }

        // Y: land once the launch spot is loaded.
        if let Some(r) = f.returning {
            let waited = log::elapsed() - r.since;
            let target = f.home_havok() + UP * 0.05;
            let hit = game::main_player().map(|p| maps::current_hit(p)).unwrap_or(u64::MAX);
            let ready = home_map_ready(f.home_block, maps::hit_block(hit));
            let ground =
                if ready { game::cast_ray(target + UP * HOME_REACH, -UP * (2.0 * HOME_REACH), game::RAY_FILTER_MAP) } else { None };
            // (Out of the Ashen Capital no step leads: no use in waiting.)
            let longest = if !ready && !r.warped && legacy::shut(maps::hit_block(hit)) { HOME_MIN_WAIT } else { HOME_TIMEOUT };
            match home_step(waited, longest, target, ground) {
                HomeStep::Wait => {
                    log_every!(
                        1.0,
                        "Y: waiting {waited:.1} s at the launch spot: the character's collision {}{}",
                        maps::hit_name(hit),
                        if ready { ", no ground within 2 m yet" } else { ", not the launch spot's map yet" }
                    );
                }
                HomeStep::Land(g) => {
                    log!("Y: the launch spot is loaded after {waited:.1} s; landing at {g:.2?}");
                    self.land_at(g, true);
                    return;
                }
                HomeStep::GiveUp => {
                    // Launched in a dungeon (or a cave) nothing leads back into
                    // from here, or in one nothing leads out of (the Ashen
                    // Capital): the game's own warp to the lit grace nearest to
                    // the launch spot. The flight ends as the player goes.
                    let here = maps::hit_block(hit).area();
                    let grace = f
                        .home_block
                        .filter(|b| !r.warped && !(maps::is_world(b.area()) && (maps::is_world(here) || here == 255)))
                        .zip(f.global_of(f.home))
                        .and_then(|(b, at)| maps::lit_grace_near(b, at).map(|(map, pos, entity)| (map, pos.distance(at), entity)));
                    if let Some((map, d, entity)) = grace.filter(|(map, _, entity)| maps::warp(*map, *entity)) {
                        log!(
                            "Y: the launch spot didn't load in {waited:.0} s; the game takes the character to the grace {entity} in {}, {d:.0} m from it",
                            maps::name(map)
                        );
                        f.returning = Some(Return { since: log::elapsed(), warped: true, ..r });
                        return;
                    }
                    match r.fallback {
                        Some((g, forced)) => {
                            log!("Y: the launch spot didn't load in {waited:.0} s; landing where the drone was instead");
                            if let Some((id, pos)) = forced {
                                p_block(id, pos);
                            }
                            self.land_at(g, true);
                            // the block where it lands (restore_block_override)
                            if let (Some((id, _)), Some(p)) = (forced, game::main_player()) {
                                p.chr_ins.block_origin_override = id;
                            }
                        }
                        None => {
                            log!("Y: the launch spot didn't load in {waited:.0} s and there was no ground under the drone; landing here");
                            self.request_end(true);
                        }
                    }
                    return;
                }
            }
        }

        // F: in the pilot view once the launch spot is loaded (or the
        // stand-in's end: the character itself there).
        if let Some(p) = f.pilot.filter(|p| !p.on) {
            let who = if p.goggles { "stand-in end" } else { "F" };
            let waited = log::elapsed() - p.since;
            let target = f.home_havok() + UP * 0.05;
            let hit = game::main_player().map(|p| maps::current_hit(p)).unwrap_or(u64::MAX);
            let ready = home_map_ready(f.home_block, maps::hit_block(hit));
            let ground =
                if ready { game::cast_ray(target + UP * HOME_REACH, -UP * (2.0 * HOME_REACH), game::RAY_FILTER_MAP) } else { None };
            match home_step(waited, HOME_TIMEOUT, target, ground) {
                HomeStep::Wait => {
                    log_every!(
                        1.0,
                        "{who}: waiting {waited:.1} s at the launch spot: the character's collision {}{}",
                        maps::hit_name(hit),
                        if ready { ", no ground within 2 m yet" } else { ", not the launch spot's map yet" }
                    );
                }
                HomeStep::Land(g) if p.goggles => {
                    self.enter_home(g, waited);
                    return;
                }
                HomeStep::Land(g) => {
                    log!("F: the launch spot is loaded after {waited:.1} s; the character is the player's at {g:.2?}");
                    self.enter_pilot_view(api, g);
                    return;
                }
                HomeStep::GiveUp => {
                    log!("{who}: the launch spot didn't load in {waited:.0} s; back to the drone");
                    f.pilot = None;
                }
            }
        }

        self.replay_notes();
        shared::with(|s| {
            s.frame.clone_from(&self.frame);
            s.frame_time = log::elapsed();
            s.fpv_view = true;
            s.lens = config::get().lens && shown == 0;
            s.view = shown;
            if let Some(sc) = scene {
                s.scene3d = Some(sc);
            }
        });
    }

    /// A frame without a drone: the flight stands still, and ends when it
    /// goes on like that. (Only F9 would end it otherwise: the way back, Y,
    /// is a part of the frames that don't come.)
    fn no_frame(&mut self) {
        let f = self.flight.as_mut().expect("in a flight");
        let now = log::elapsed();
        if now - *f.no_frame_since.get_or_insert(now) >= NO_FRAME_MAX {
            log!("libfpv has given no drone for {NO_FRAME_MAX:.0} s: the flight ends");
            self.request_end(true);
        }
    }

    /// The mod's tasks fail again and again: the flight ends, as the player
    /// would have no character and no controls until the game is stopped. By
    /// a landing first; by the end at once if that fails as well.
    fn rescue(&mut self) {
        log!("the mod keeps failing (see PANIC above): the flight ends");
        match (&self.flight, self.api) {
            (Some(f), _) if f.landing.is_none() => return self.request_end(true),
            (Some(_), Some(api)) => self.finish(api, "the mod failed"),
            _ => {}
        }
        // (Also after an end that failed half way.)
        PILOT_VIEW.store(false, Ordering::Relaxed);
        FLYING.store(false, Ordering::Relaxed);
    }

    /// Where the drone is, live: held at the launch spot on the way back (Y),
    /// and put back when it went through a surface or into the lift it sat on.
    fn live_position(&mut self, api: &Api) -> Vec3 {
        let f = self.flight.as_mut().expect("in a flight");
        let frame = &*self.frame;
        let mut pos = Vec3::from_array(frame.position);
        // Through a surface since the last frame? Seen once in a
        // flight: a drone flipped in turtle mode on a thin platform ended up
        // 2 m under it, inside the rock, for 10 s. A real one can't: it goes
        // back to where it was, keeping only its speed along the surface.
        if let Some(r) = f.returning {
            // Y: held at the launch spot (the sticks can't take it away).
            if (pos - r.drone_at).length() > 0.2 {
                let rot = frame.rotation;
                rays::new_batch();
                unsafe { (api.fpv_drone_reset)(f.drone, r.drone_at.to_array().as_ptr(), rot.as_ptr()) };
            }
            pos = r.drone_at;
            f.teleport = None;
            f.prev_fpv = Some(pos);
        } else {
            match f.teleport {
                Some((to, left)) => {
                    if (pos - to).length() < 0.5 || left == 0 {
                        f.teleport = None;
                        f.prev_fpv = Some(pos);
                    } else {
                        f.teleport = Some((to, left - 1));
                    }
                }
                None => {
                    let respawned = f.prev_fpv.is_some_and(|a| respawned(a, pos, Vec3::from_array(frame.velocity), f.spawn));
                    if respawned {
                        log!("respawn: the drone is back where it started");
                        f.prev_fpv = Some(pos);
                    } else if let Some((t, n)) = f.prev_fpv.and_then(|a| crossed_surface(a, pos)) {
                        let back = f.prev_fpv.unwrap();
                        let v = Vec3::from_array(frame.velocity);
                        let slide = v - n * v.dot(n).min(0.0);
                        f.tunnels += 1;
                        if f.tunnels <= 10 || f.tunnels.is_multiple_of(100) {
                            log!(
                                "tunnel guard #{}: the drone went through a surface {t:.2} m from {back:.2?} (normal {n:.2?}, {:.1} m/s, flags {:#x}); put back",
                                f.tunnels,
                                v.length(),
                                frame.flags
                            );
                        }
                        let rot = frame.rotation;
                        rays::new_batch();
                        unsafe {
                            (api.fpv_drone_reset)(f.drone, back.to_array().as_ptr(), rot.as_ptr());
                            (api.fpv_drone_push)(f.drone, slide.to_array().as_ptr(), 1);
                        }
                        f.teleported(back);
                        pos = back;
                    } else {
                        f.prev_fpv = Some(pos);
                        let top = f.carrier.as_ref().and_then(|c| swallowed(c, pos));
                        if let Some(c) = &mut f.carrier {
                            c.sunk = if top.is_some() { c.sunk + 1 } else { 0 };
                        }
                        if let (Some(top), Some(c)) = (top, f.carrier.filter(|c| c.sunk >= SUNK_FRAMES)) {
                            let at = top + UP * 0.1;
                            log!("the drone is {:.2} m inside or under what it sat on (body {}, {:.1} m/s); put back on it", top.y - pos.y, c.body, c.velocity.length());
                            let rot = frame.rotation;
                            rays::new_batch();
                            unsafe {
                                (api.fpv_drone_reset)(f.drone, at.to_array().as_ptr(), rot.as_ptr());
                                (api.fpv_drone_push)(f.drone, c.velocity.to_array().as_ptr(), 1);
                            }
                            f.carrier = Some(Carrier { sunk: 0, ..c });
                            f.teleported(at);
                            pos = at;
                        }
                    }
                }
            }
        }
        pos
    }

    /// What the world does to the live drone, and what is logged of it: hits,
    /// water, explosions, spirit springs, walls it is pressed against.
    fn live_effects(&mut self, api: &Api, dt: f32, pos: Vec3) {
        let f = self.flight.as_mut().expect("in a flight");
        let frame = &*self.frame;
        let now = log::elapsed();
        for im in &frame.impacts[..(frame.impact_count as usize).min(fpv::FPV_MAX_IMPACTS)] {
            if f.impacts_logged < 20 {
                f.impacts_logged += 1;
                log!(
                    "impact {:.1} m/s at {:.2?} normal {:.2?} motor {}, on object {} of material {}",
                    im.speed,
                    im.position,
                    im.normal,
                    im.motor_index,
                    im.object_id,
                    im.material
                );
            }
            if im.speed >= 3.0 && now > f.trace_until && f.traces < 5 {
                f.traces += 1;
                f.trace_until = now + 1.2;
                log!("trace #{} after a {:.1} m/s hit", f.traces, im.speed);
            }
        }
        if now <= f.trace_until && f.ticks.is_multiple_of(3) {
            let rot = Quat::from_array(frame.rotation);
            let mut m = String::new();
            for mo in &frame.motors {
                m += &format!(" {:.2}/{:.0}", mo.command, mo.rpm);
            }
            log!(
                "trace {:+.2}s: {:.1} m/s up {:.2?} angvel {:.1?} sticks {:.2?} cmd/rpm{m} pinned {} flags {:#x}",
                now - (f.trace_until - 1.2),
                Vec3::from_array(frame.velocity).length(),
                rot * UP,
                frame.angular_velocity,
                &frame.channels[..4],
                f.pin.pushing(),
                frame.flags
            );
        }
        log_every!(
            2.0,
            "drone {:.1?} (Havok {:.1?}) {:.0} km/h agl {:.1?} dist {:.0} m flags {:#x} thr {:.2} arm-block '{}' fov {:.1} near {:.3} t {:.1} rays {:?} mesh {} mass {:?} pinned {}",
            pos,
            f.drone_havok,
            frame.speed_kmh,
            f.agl,
            f.distance,
            frame.flags,
            frame.channels[2],
            frame.arming_text(),
            f.cam.map_or(0.0, |c| c.fov.to_degrees()),
            f.cam.map_or(0.0, |c| c.near),
            log::elapsed() - f.started,
            rays::counts(),
            mesh::summary(),
            f.pin.mass(),
            f.pin.episodes
        );
        // Props pressed against a wall or a ceiling: take that thrust back.
        let drone = f.drone;
        f.water.frame(api, drone, frame, f.drone_havok, f.agl, f.ground, log::elapsed(), dt);
        // Explosions near the drone: a gust from each (it runs out to about
        // twelve radii), and every prop broken within the radius.
        for b in self.blasts.scan(f.drone_havok) {
            let at = world::to_fpv(b.pos);
            let d = (at - pos).length();
            if d > BLAST_REACH * b.radius {
                continue;
            }
            unsafe { (api.fpv_wind_add_blast)(at.to_array().as_ptr(), b.radius) };
            let hit = d <= b.radius;
            if hit {
                unsafe { (api.fpv_drone_damage_props)(f.drone, -1, 1.0) };
            }
            log!(
                "blast: bullet {} {d:.1} m from the drone, radius {:.1} m{}",
                b.bullet,
                b.radius,
                if hit { ": the props hit" } else { "" }
            );
        }
        // Spirit springs near the drone blow it up.
        self.springs.tick(log::elapsed(), f.world());
        if let (Some(dg), Some(off)) = (f.global_of(pos), f.global_of(Vec3::ZERO)) {
            let near = self.springs.near(dg);
            let sources: Vec<fpv::fpv_wind_source> = near.iter().map(|s| springs::source(s, s.pos - UP * 1.0 - off)).collect();
            if !sources.is_empty() || self.springs.given > 0 {
                unsafe { (api.fpv_wind_set_sources)(sources.as_ptr(), sources.len() as u32) };
                self.springs.given = sources.len();
            }
            if let Some(s) = near.first() {
                let level = Vec3::new(s.pos.x - dg.x, 0.0, s.pos.z - dg.z).length();
                let inside = level < s.radius + 0.1 * (dg.y - s.pos.y).max(0.0) + 2.0;
                if inside {
                    log_every!(
                        1.0,
                        "spirit spring: the drone {:.1} m above it, {:.1} m off its axis, {:.0} km/h, wind at the drone {:.1?}",
                        dg.y - s.pos.y,
                        level,
                        frame.speed_kmh,
                        frame.wind
                    );
                }
                if inside != f.in_spring {
                    f.in_spring = inside;
                    log!(
                        "spirit spring at {:.1?} (jump {:.0} m, jet {:.0} m/s): the drone {} its column, {:.1} m above it, wind at the drone {:.1?}",
                        s.pos,
                        s.height,
                        s.speed(),
                        if inside { "is in" } else { "left" },
                        dg.y - s.pos.y,
                        frame.wind
                    );
                }
            }
        }
        f.pin.frame(api, drone, frame, f.drone_havok, f.agl, dt, self.sw.unpin);
        // Diagnostics: armed, commanded and not moving.
        let armed = frame.flags & fpv::FPV_DRONE_ARMED != 0;
        if armed && frame.speed_kmh < 1.0 && (f.agl.is_some_and(|a| a > 0.5) || frame.channels[2] > -0.5) {
            f.still_for += dt;
        } else {
            f.still_for = 0.0;
        }
        if f.still_for > 1.0 {
            log_every!(2.0, "{}", still_report(frame, f.drone_havok));
        }
    }

    fn repair(&mut self, api: &Api) {
        let Some(f) = &mut self.flight else { return };
        // Where it is; over the void (nothing under it), back at the last
        // ground it flew over.
        // Inside a rock (the centre behind a surface seen from where it last
        // was in the open), from that last open spot. Then away from walls.
        let mut here = Vec3::from_array(self.frame.position);
        if let Some(free) = rays::free_centre_if_hidden(here) {
            log!("repair: the drone is inside the map's collision; back to {:.2?}", free);
            here = free;
        }
        if f.agl.is_none() {
            log!("repair: no ground under the drone; back to the last ground at {:.1?}", f.last_ground);
        }
        let pos = repair_spot(here, f.agl, f.last_ground, f.water.is_under());
        let fwd = f.drone_rot * HOST_FORWARD;
        let flat = Vec3::new(fwd.x, 0.0, fwd.z);
        let yaw = if flat.length_squared() > 1e-4 {
            Quat::from_rotation_arc(HOST_FORWARD, flat.normalize())
        } else {
            Quat::IDENTITY
        };
        f.teleported(pos);
        rays::new_batch();
        unsafe {
            (api.fpv_drone_repair)(f.drone);
            (api.fpv_drone_reset)(f.drone, pos.to_array().as_ptr(), yaw.to_array().as_ptr());
        }
        log!("repair: drone repaired and set upright at {:.2?}", pos);
    }

    /// The view: libfpv hears the drone from it, the renderer draws the lens
    /// and the OSD in FPV only and the drone model in the others.
    fn set_view(&mut self, view: u32) {
        let Some(api) = self.api else { return };
        self.view = view;
        // (The next frame gives it the ears that go with it.)
        unsafe { (api.fpv_set_view)(libfpv_view(view)) };
        log!("view: {}", ["FPV", "chase", "line of sight"][view as usize % 3]);
    }

    /// Y while flying: the character goes back to where the flight started.
    /// The drone is moved to the launch spot and held there until the
    /// launch spot is loaded (see `Return`), then the character lands.
    fn request_return(&mut self) {
        let Some(api) = self.api else { return };
        let Some(f) = &mut self.flight else { return };
        // F9's landing spot, in case the launch spot never loads.
        let from = f.drone_havok + UP * 0.3;
        let fallback = game::cast_ray(from, -UP * 1500.0, game::RAY_FILTER_MAP).map(|g| (g + UP * 0.05, f.forced));
        let drone_at = f.home + UP * 1.0;
        log!(
            "Y: back to the launch spot ({:.0} m away; block {}){}",
            Vec3::new(f.home.x - world::to_fpv(f.drone_havok).x, 0.0, f.home.z - world::to_fpv(f.drone_havok).z).length(),
            f.home_block.map(maps::name).unwrap_or_else(|| "unknown".into()),
            if fallback.is_none() { "; no ground under the drone to fall back on" } else { "" }
        );
        f.returning = Some(Return { since: log::elapsed(), drone_at, fallback, warped: false });
        // Ways out that came to nothing before get another try.
        self.legacy_rest.retain(|(k, ..)| !matches!(k, EntryKind::Anchor | EntryKind::Exit));
        let fwd = f.drone_rot * HOST_FORWARD;
        let yaw = Quat::from_rotation_arc(HOST_FORWARD, Vec3::new(fwd.x, 0.0, fwd.z).normalize_or(HOST_FORWARD));
        rays::new_batch();
        unsafe { (api.fpv_drone_reset)(f.drone, drone_at.to_array().as_ptr(), yaw.to_array().as_ptr()) };
        f.teleported(drone_at);
        // The character takes the stand-in's place.
        self.stand_in.hide();
    }

    /// F while flying: the goggles off. The character goes back to the
    /// launch spot (carried there while its map loads, as for Y); the drone
    /// flies on, the radio still flying it.
    fn request_pilot_view(&mut self) {
        let Some(f) = &mut self.flight else { return };
        let here = world::to_fpv(f.drone_havok);
        log!(
            "F: goggles off: the character goes back to the launch spot ({:.0} m from the drone; block {}); the drone flies on",
            Vec3::new(f.home.x - here.x, 0.0, f.home.z - here.z).length(),
            f.home_block.map(maps::name).unwrap_or_else(|| "unknown".into())
        );
        f.pilot = Some(PilotView { goggles: false, since: log::elapsed(), on: false, put_at: Vec3::ZERO, hold_frames: 0, feet: None });
        // A dungeon visit for the drone is over: the steps work for the
        // launch spot now.
        f.entry = None;
        f.touch_left = 0;
    }

    /// The stand-in starts (`why`: the distance, or a key that needs the
    /// character at the drone): the character is carried with the drone
    /// from the next frame; the stand-in pilot takes its place at the
    /// launch spot (where it stood, facing as it faced).
    fn stand_in_start(&mut self, d: f32, why: &str) {
        let Some(f) = &mut self.flight else { return };
        let Some(pl) = game::main_player() else { return };
        let block = known_block(pl);
        let chr = chr_of(pl);
        if let Some(p) = f.pilot.take() {
            if p.on {
                if let Some(ph) = game::physics(chr) {
                    f.home = world::to_fpv(hv(&ph.position));
                }
                f.pilot_yaw = chr_yaw(chr).unwrap_or(f.pilot_yaw);
                if block.is_some() {
                    f.home_block = block;
                }
            }
        }
        f.char_written = None;
        f.hp_base = player_hp(chr);
        if let Some(d) = dbg_flags() {
            d.player_no_dead = true;
        }
        let at = if d > 0.0 { format!("; the drone {d:.1} m from the launch spot") } else { String::new() };
        log!("stand-in: started ({why}{at}): the character stands in for the drone");
    }

    /// The drone is back within the stand-in's return distance (or the
    /// player turned it off): the character goes back to the launch spot
    /// (carried there while it loads, as for F) and is itself there.
    fn stand_in_end(&mut self, d: f32, pc: &fpv::fpv_pilot_config) {
        let Some(f) = &mut self.flight else { return };
        f.pilot = Some(PilotView { goggles: true, since: log::elapsed(), on: false, put_at: Vec3::ZERO, hold_frames: 0, feet: None });
        f.entry = None;
        f.touch_left = 0;
        f.hittable = false;
        log!("stand-in: ended ({}; the drone {d:.1} m from the launch spot): the character goes back there", stand_in_why(pc));
    }

    /// The stand-in has ended and the launch spot is loaded: the character
    /// is put down at `at` (Havok), itself (visible, solid, the game's
    /// damage), in the piloting pose; the player still flies in the goggles.
    fn enter_home(&mut self, at: Vec3, waited: f64) {
        let Some(f) = &mut self.flight else { return };
        let Some(p) = f.pilot.as_mut() else { return };
        p.on = true;
        p.put_at = at;
        p.hold_frames = PILOT_HOLD_FRAMES;
        p.feet = None;
        if let Some(pl) = game::main_player() {
            let chr = chr_of(pl);
            if let Some(ph) = game::physics(chr) {
                ph.position = game::to_hv(at);
                ph.chr_proxy_pos_update_requested = true;
                ph.is_falling = false;
            }
            restore_character(chr, &f.saved);
            pilot::face(chr, f.pilot_yaw);
        }
        restore_block_override(f, Some(world::to_fpv(at)));
        f.forced = None;
        f.block_written = None;
        f.char_written = None;
        f.collide = false;
        f.touch_gravity = false;
        f.hittable = false;
        f.hp_base = None;
        if let (Some(d), Some(v)) = (dbg_flags(), f.saved.player_no_dead) {
            d.player_no_dead = v;
        }
        log!("stand-in: the character is itself at the launch spot {at:.2?} (after {waited:.1} s)");
    }

    /// F with the character itself at the launch spot: the goggles off (the
    /// pilot view); on its way there: the pilot view once it is there.
    fn goggles_off(&mut self, api: &Api) {
        let Some(f) = &mut self.flight else { return };
        let Some(p) = f.pilot.as_mut() else { return };
        if !p.on {
            p.goggles = false;
            log!("F: goggles off: the character is on its way to the launch spot");
            return;
        }
        // (No pilot view of a character that isn't there.)
        let Some(ph) = game::main_player().and_then(|pl| game::physics(chr_of(pl))) else { return };
        p.goggles = false;
        log!("F: goggles off at the launch spot");
        self.enter_pilot_view(api, hv(&ph.position));
    }

    /// The launch spot is loaded: the character is put down at `at` (Havok)
    /// and is the player's, with the game's camera, controls and HUD; the
    /// drone is seen from the game's camera (libfpv's pilot view).
    fn enter_pilot_view(&mut self, api: &Api, at: Vec3) {
        let Some(f) = &mut self.flight else { return };
        let Some(p) = f.pilot.as_mut() else { return };
        p.on = true;
        p.put_at = at;
        p.hold_frames = PILOT_HOLD_FRAMES;
        p.feet = None;
        if let Some(pl) = game::main_player() {
            let chr = chr_of(pl);
            if let Some(ph) = game::physics(chr) {
                ph.position = game::to_hv(at);
                ph.chr_proxy_pos_update_requested = true;
                ph.is_falling = false;
            }
            restore_character(chr, &f.saved);
            self.home_pose.release(chr);
        }
        restore_block_override(f, Some(world::to_fpv(at)));
        f.forced = None;
        f.block_written = None;
        f.char_written = None;
        f.collide = false;
        f.touch_gravity = false;
        f.hittable = false;
        f.hp_base = None;
        f.cam = None;
        release_camera(&f.saved);
        hide_hud(false, &mut f.saved);
        if let (Some(d), Some(v)) = (dbg_flags(), f.saved.player_no_dead) {
            d.player_no_dead = v;
        }
        PILOT_VIEW.store(true, Ordering::Relaxed);
        // The character takes the stand-in's place.
        self.stand_in.hide();
        unsafe { (api.fpv_set_view)(fpv::FPV_VIEW_PILOT) };
        set_action_label(api, true);
        log!("view: pilot (F): the character is the player's; F or F9: back to the drone, Y: end the flight here");
    }

    /// F or F9 in the pilot view: back to the drone. Where the character
    /// stands is the launch spot now (the stand-in, the LOS view, Y); the
    /// character is carried with the drone again. On Torrent: off it first.
    fn back_to_the_drone(&mut self, api: &Api) {
        let Some(player) = game::main_player() else { return };
        if is_riding(&player.chr_ins) {
            if self.dismount_until.is_none() {
                self.dismount_until = Some(log::elapsed() + 2.5);
                log!("F on Torrent: requesting a dismount");
            }
            return;
        }
        let Some(feet) = game::physics(&player.chr_ins).map(|ph| hv(&ph.position)) else { return };
        let fwd = game::render_cam().map(|c| cam_axes(c).2).unwrap_or(HOST_FORWARD);
        let block = known_block(player);
        let Some(f) = &mut self.flight else { return };
        let home = world::to_fpv(feet);
        let drone = world::to_fpv(f.drone_havok);
        f.home = home;
        f.pilot_yaw = fwd.x.atan2(fwd.z);
        if block.is_some() {
            f.home_block = block;
        }
        f.char_written = None;
        hide_hud(true, &mut f.saved);
        // The stand-in, as at a launch: the character stays itself where it
        // stands while the drone is near (or with the stand-in off).
        let pc = pilot_config(api);
        let stand_in = stand_in_wanted(false, &pc, (drone - home).length());
        if stand_in {
            f.pilot = None;
            f.hp_base = player_hp(&player.chr_ins);
            if let Some(d) = dbg_flags() {
                d.player_no_dead = true;
            }
        } else {
            f.pilot = Some(PilotView { goggles: true, since: log::elapsed(), on: true, put_at: feet, hold_frames: 0, feet: None });
            f.pilot_yaw = chr_yaw(&player.chr_ins).unwrap_or(f.pilot_yaw);
        }
        PILOT_VIEW.store(false, Ordering::Relaxed);
        self.set_view(self.view);
        set_action_label(api, true);
        log!(
            "F: back to the drone ({:.0} m away); the launch spot is where the character stood, {home:.1?}; {}",
            Vec3::new(home.x - drone.x, 0.0, home.z - drone.z).length(),
            if stand_in { "the character stands in for the drone".to_string() } else { format!("{}; the character stays itself there", stand_in_why(&pc)) }
        );
    }

    /// Ends the flight with the character put on the ground at `target`
    /// (Havok): the drone goes and the view is the game's again.
    fn land_at(&mut self, target: Vec3, returned: bool) {
        if let Some(api) = self.api {
            self.replay_dropped(api);
        }
        let Some(f) = &mut self.flight else { return };
        f.returning = None;
        f.landing = Some(Landing { target, frames_left: 20, returned });
        restore_block_override(f, Some(world::to_fpv(target)));
        FLYING.store(true, Ordering::Relaxed);
        release_camera(&f.saved);
        shared::with(|s| {
            s.fpv_view = false;
            s.scene3d = None;
        });
        if let Some(api) = self.api {
            unsafe { (api.fpv_drone_delete)(f.drone) };
            f.drone = std::ptr::null_mut();
            set_action_label(api, false);
        }
    }

    /// F9 while flying: put the character on the ground under the drone.
    fn request_end(&mut self, forced: bool) {
        let Some(f) = &mut self.flight else { return };
        let from = f.drone_havok + UP * 0.3;
        let ground = game::cast_ray(from, -UP * 1500.0, game::RAY_FILTER_MAP);
        match end_target(ground, forced, world::to_havok(f.last_ground)) {
            EndTarget::Ground(g) => {
                log!("END requested: ground {:.1} m under the drone at {:.2?}", (from - g).length() - 0.3, g);
                self.land_at(g + UP * 0.05, false);
            }
            EndTarget::LastGround(g) => {
                log!("END (forced): no ground under the drone; the character goes to the last ground at {:.1?}", world::to_fpv(g));
                self.land_at(g + UP * 0.05, false);
            }
            EndTarget::Refuse => log!("END refused: no ground under the drone at {:.1?}", f.drone_havok),
        }
    }

    /// Ends the flight: everything back as it was.
    fn finish(&mut self, api: &Api, why: &str) {
        self.replay_dropped(api);
        let Some(f) = self.flight.take() else { return };
        // F asked to get off Torrent in this flight: no launch after it.
        self.dismount_until = None;
        self.stand_in.hide();
        unsafe { (api.fpv_audio_set_listener)(std::ptr::null(), std::ptr::null()) };
        if !f.drone.is_null() {
            unsafe { (api.fpv_drone_delete)(f.drone) };
        }
        mesh::clear();
        let mut f = f;
        let at = game::main_player().and_then(|p| game::physics(&p.chr_ins)).map(|ph| world::to_fpv(hv(&ph.position)));
        restore_block_override(&mut f, at);
        #[cfg(feature = "debug-tools")]
        if let Some(s) = f.scan.take() {
            debug::scan_summary(&s);
        }
        let whole = game::main_player().is_some_and(|p| {
            self.home_pose.release(chr_of(p));
            restore_character(chr_of(p), &f.saved)
        });
        // Gone, or not all of it there: put right once it is (`task_main`).
        self.owed = (!whole).then_some(f.saved);
        unsafe { (api.fpv_gps_set_home)(std::ptr::null()) };
        // The pilot view has the game's camera already: no reset.
        if !f.pilot_view() {
            release_camera(&f.saved);
        }
        PILOT_VIEW.store(false, Ordering::Relaxed);
        let mut saved = f.saved;
        // (The pilot view shows the HUD already.)
        if !f.pilot_view() {
            hide_hud(false, &mut saved);
        }
        if let (Some(d), Some(v)) = (dbg_flags(), saved.player_no_dead) {
            d.player_no_dead = v;
        }
        let _ = std::fs::remove_file(flight_marker(&self.dir));
        FLYING.store(false, Ordering::Relaxed);
        shared::with(|s| {
            s.fpv_view = false;
            s.scene3d = None;
        });
        set_action_label(api, false);
        // Keep where the character landed if the game stops before its next
        // autosave (a living one: the game saves a death itself, and there
        // is nothing to save at the title screen).
        let alive = game::main_player().is_some_and(|p| player_hp(&p.chr_ins).is_some_and(|hp| hp > 0));
        if alive && (why == "landed" || why == "returned" || f.pilot_on()) {
            request_save("landed");
        }
        log!(
            "FLIGHT ENDED ({why}) after {:.1} s, {} ticks, {:.0} m flown, longest run without ground {} frames, {} hits",
            log::elapsed() - f.started,
            f.ticks,
            f.distance,
            f.no_ground_max.max(f.no_ground),
            f.hits
        );
        if f.launched_by_script {
            unsafe { (api.fpv_input_clear_channels)() };
        }
        if self.springs.given > 0 {
            unsafe { (api.fpv_wind_set_sources)(std::ptr::null(), 0) };
            self.springs.given = 0;
        }
    }

}

/// Where a drone starts, for a character at `feet` facing `fwd` (level,
/// unit; Havok): (how far ahead, the ground there). 2 m ahead, shortened by
/// a wall or a rock in the way (checked at the frame's height and at the
/// chest's), and back towards the character until the frame has room
/// ([`launch_room`]): with none all round it, at least at the camera's
/// height, and with none of that either, at the character's feet.
pub(crate) fn launch_spot(feet: Vec3, fwd: Vec3) -> (f32, Vec3) {
    let mut far: f32 = 2.0;
    for hgt in [0.3f32, 1.0] {
        let from = feet + UP * hgt;
        if let Some(h) = game::cast_ray(from, fwd * 2.4, game::RAY_FILTER_MAP) {
            far = far.min(((h - from).length() - 0.4).max(0.0));
        }
    }
    for low in [true, false] {
        let mut ahead = far;
        while ahead > 0.0 {
            let (ground, n) = launch_ground(feet + fwd * ahead);
            if launch_room(ground, n, low) {
                return (ahead, ground);
            }
            ahead = (ahead - 0.4).max(0.0);
        }
    }
    (0.0, launch_ground(feet).0)
}

/// The ground at a launch spot and its normal: one ray down from 2 m above
/// `spot` (or under a ceiling there) to 4 m below it; the spot itself if
/// there is none.
fn launch_ground(spot: Vec3) -> (Vec3, Vec3) {
    let mut top = spot + UP * 2.0;
    if let Some(h) = game::cast_ray(spot + UP * 0.3, UP * 1.7, game::RAY_FILTER_MAP) {
        top = h - UP * 0.1;
    }
    match game::cast_ray_with_normal(top, -UP, top.y - spot.y + 4.0, game::RAY_FILTER_MAP) {
        // (The normal of an edge says nothing.)
        Some((t, n)) => (top - UP * t, if n.y > 0.5 { n } else { UP }),
        None => (spot, UP),
    }
}

/// Whether a drone has room to take off from `ground` (its normal `n`): no
/// rock within 0.35 m around it, and with `low`, none as low as its props
/// either and ground under all of it. The props reach 17 cm: one next to a
/// ledge catches under it at the take-off and flips the drone
/// (`collision_lab::ledge`).
fn launch_room(ground: Vec3, n: Vec3, low: bool) -> bool {
    let (u, v) = n.any_orthonormal_pair();
    let heights: &[f32] = if low { &[0.08, 0.16, 0.25] } else { &[0.25] };
    (0..8).map(|i| i as f32 * std::f32::consts::FRAC_PI_4).all(|a| {
        // Along the ground: a slope is no rock.
        let d = u * a.cos() + v * a.sin();
        let clear = heights.iter().all(|h| game::cast_ray(ground + n * *h, d * 0.35, game::RAY_FILTER_MAP).is_none());
        clear && (!low || game::cast_ray(ground + d * 0.2 + n * 0.1, -n * 0.2, game::RAY_FILTER_MAP).is_some())
    })
}

/// Where R puts a drone at `here` (libfpv's frame, out of any rock): over
/// the void (no ground under it), 0.5 m over the last ground it flew over;
/// else where it is, away from walls. Either way with room where it lands
/// ([`room_to_land`]); 1 m higher in water, or it drowns again before it can
/// climb. Never on the other side of a wall or a ceiling: only to where the
/// drone can be seen from, over ground no more than 1 m lower than its own (a
/// gap between two rocks can lead round one of them and out of the world, a
/// ledge ends at a cliff). Where there is no such place, straight up.
pub(crate) fn repair_spot(here: Vec3, agl: Option<f32>, last_ground: Vec3, under_water: bool) -> Vec3 {
    let pos = match agl {
        // (From a little over the ground, which the ray would hit.)
        None => room_to_land(raised(world::to_havok(last_ground) + UP * 0.05, 0.45)),
        Some(agl) => {
            let h = world::to_havok(here);
            let near = |to: &Vec3| {
                game::cast_ray(h, *to - h, game::RAY_FILTER_MAP).is_none()
                    && game::cast_ray(*to, -UP * (to.y - h.y + agl + 1.0), game::RAY_FILTER_MAP).is_some()
            };
            let up = raised(h, 0.2);
            let spot = [0.5, 0.35, 0.2].map(|room| clear_of_walls(up, room)).into_iter().find(near).unwrap_or(up);
            Some(room_to_land(spot)).filter(near).unwrap_or(spot)
        }
    };
    world::to_fpv(if under_water { raised(pos, 1.0) } else { pos })
}

/// Where a drone put at `h` (Havok) falls to the ground with room to take off
/// again ([`launch_room`]; R beside a low ledge, or by the edge of one): `h`,
/// or else the nearest spot up to 0.6 m beside it, with no rock on the way.
/// `h` too where there is none, or no ground within 1 m under it.
fn room_to_land(h: Vec3) -> Vec3 {
    let room = |at: Vec3| {
        let (t, n) = game::cast_ray_with_normal(at, -UP, 1.0, game::RAY_FILTER_MAP)?;
        // (The normal of an edge says nothing.)
        Some(launch_room(at - UP * t, if n.y > 0.5 { n } else { UP }, true))
    };
    if room(h) != Some(false) {
        return h;
    }
    for r in [0.2f32, 0.4, 0.6] {
        for a in (0..8).map(|i| i as f32 * std::f32::consts::FRAC_PI_4) {
            let d = Vec3::new(a.cos(), 0.0, a.sin());
            let way = game::cast_ray(h, d * (r + 0.35), game::RAY_FILTER_MAP);
            if way.is_none() && room(h + d * r) == Some(true) {
                return h + d * r;
            }
        }
    }
    h
}

/// Where F9 (or a forced end) puts the character.
#[derive(Debug, Clone, Copy, PartialEq)]
enum EndTarget {
    /// The ground under the drone.
    Ground(Vec3),
    /// Forced (test cleanup, a lost drone) with no ground under the drone:
    /// the last ground it flew over (where it was launched, at least).
    LastGround(Vec3),
    /// Not forced, no ground under the drone: the flight goes on.
    Refuse,
}

fn end_target(ground: Option<Vec3>, forced: bool, last_ground: Vec3) -> EndTarget {
    match (ground, forced) {
        (Some(g), _) => EndTarget::Ground(g),
        (None, true) => EndTarget::LastGround(last_ground),
        (None, false) => EndTarget::Refuse,
    }
}

/// The character's overworld position (tile x * 256 + x, y, tile z * 256 + z).
fn player_global(p: &PlayerIns) -> Option<Vec3> {
    let pos = Vec3::new(p.block_position.x, p.block_position.y, p.block_position.z);
    let (_, gx, gz, local) = world_base(p.current_block_id, pos, false)?;
    Some(Vec3::new(gx as f32 * 256.0 + local.x, local.y, gz as f32 * 256.0 + local.z))
}

impl Mod {
}

/// The overworld (60, 61), its tile (grid x, grid z) and the tile-local
/// position of a block position: as it is for an m60 or m61 small tile;
/// through the game's own WorldMapLegacyConvParam for a legacy dungeon
/// (Stormveil m10, Raya Lucaria m14, Belurat m20...), whose rows pair a
/// point in the dungeon with the same point in the overworld.
fn world_base(block: eldenring::cs::BlockId, pos: Vec3, verbose: bool) -> Option<(u8, i32, i32, Vec3)> {
    use eldenring::cs::{SoloParamRepository, WorldMapLegacyConvParam};
    if maps::is_world(block.area()) && block.index() == 0 {
        return Some((block.area(), block.block() as i32, block.region() as i32, pos));
    }
    let repo = crate::game::instance::<SoloParamRepository>()?;
    let rows: Vec<ConvRow> = repo
        .rows::<WorldMapLegacyConvParam>()
        .map(|(id, r)| {
            let row = ConvRow {
                src: (r.src_area_no(), r.src_grid_x_no(), r.src_grid_z_no()),
                src_pos: Vec3::new(r.src_pos_x(), r.src_pos_y(), r.src_pos_z()),
                dst: (r.dst_area_no(), r.dst_grid_x_no(), r.dst_grid_z_no()),
                dst_pos: Vec3::new(r.dst_pos_x(), r.dst_pos_y(), r.dst_pos_z()),
            };
            if verbose && row.src == (block.area(), block.block(), block.region()) {
                log!(
                    "legacy conversion row {id}: m{:02}_{:02}_{:02} {:?} -> m{}_{:02}_{:02} {:?}",
                    row.src.0, row.src.1, row.src.2, row.src_pos, row.dst.0, row.dst.1, row.dst.2, row.dst_pos
                );
            }
            row
        })
        .collect();
    match convert_legacy(block, pos, &rows) {
        Some(c) => {
            if verbose {
                log!("launch in {block:?}: overworld tile m{}_{:02}_{:02} at {:.1?}", c.0, c.1, c.2, c.3);
            }
            Some(c)
        }
        None => {
            if verbose {
                log!("launch in {block:?}: no overworld conversion found; the block is left to the game");
            }
            None
        }
    }
}

/// A WorldMapLegacyConvParam row: a point in a map (area, grid x, grid z)
/// and the same point in another.
#[derive(Debug, Clone, Copy)]
struct ConvRow {
    src: (u8, u8, u8),
    src_pos: Vec3,
    dst: (u8, u8, u8),
    dst_pos: Vec3,
}

/// A legacy block position in the overworld: through the row of that
/// block nearest to it whose other end is an overworld tile.
fn convert_legacy(block: eldenring::cs::BlockId, pos: Vec3, rows: &[ConvRow]) -> Option<(u8, i32, i32, Vec3)> {
    let mut best: Option<(f32, (u8, i32, i32, Vec3))> = None;
    for r in rows {
        if r.src != (block.area(), block.block(), block.region()) || !maps::is_world(r.dst.0) {
            continue;
        }
        let d = (pos - r.src_pos).length();
        if best.is_none_or(|(bd, _)| d < bd) {
            best = Some((d, (r.dst.0, r.dst.1 as i32, r.dst.2 as i32, r.dst_pos + (pos - r.src_pos))));
        }
    }
    best.map(|(_, c)| c)
}

/// The block and block-local position for a point `local` metres from the
/// centre of overworld tile (gx0, gz0): the tile it is in (tiles are 256 m,
/// centred), or a legacy dungeon's block when its origin is within 800 m
/// level. None off the 0-255 grid.
fn forced_block(world: u8, gx0: i32, gz0: i32, local: Vec3, legacy: Option<maps::Legacy>) -> Option<(eldenring::cs::BlockId, Vec3)> {
    let global = Vec3::new(gx0 as f32 * 256.0 + local.x, local.y, gz0 as f32 * 256.0 + local.z);
    if let Some(l) = legacy {
        let d = global - l.origin;
        if Vec3::new(d.x, 0.0, d.z).length() < 800.0 {
            return Some((l.block, d));
        }
    }
    let dgx = ((local.x + 128.0) / 256.0).floor() as i32;
    let dgz = ((local.z + 128.0) / 256.0).floor() as i32;
    let (gx, gz) = (gx0 + dgx, gz0 + dgz);
    if !(0..=255).contains(&gx) || !(0..=255).contains(&gz) {
        return None;
    }
    let id = eldenring::cs::BlockId::from_parts(world, gx as u8, gz as u8, 0);
    Some((id, Vec3::new(local.x - dgx as f32 * 256.0, local.y, local.z - dgz as f32 * 256.0)))
}

/// The m60 tile under `char_fpv`, worked out from the block at launch
/// (tiles are 256 m, block-local coordinates centred on the tile), written
/// as the player's current block (an experiment: does the game stream the
/// detailed collision of the tile then?).
fn force_block(
    player: &mut PlayerIns,
    f: &mut Flight,
    char_fpv: Vec3,
    legacy: Option<maps::Legacy>,
    origin_override: bool,
) {
    let Some((world, gx0, gz0, pos0)) = f.world_base else { return };
    if origin_override && f.override_orig.is_none() {
        f.override_orig = Some(player.chr_ins.block_origin_override);
        log!(
            "character's block_origin_override was {:?} (block_origin {:?})",
            player.chr_ins.block_origin_override,
            player.chr_ins.block_origin
        );
    }
    let write_override = |player: &mut PlayerIns, id: eldenring::cs::BlockId| {
        if origin_override {
            player.chr_ins.block_origin_override = id;
        }
    };
    let local = pos0 + (char_fpv - f.fpv0);
    let Some((id, at)) = forced_block(world, gx0, gz0, local, legacy) else { return };
    let to_legacy = legacy.is_some_and(|l| l.block.0 == id.0);
    if !to_legacy {
        if let Some((prev, _)) = f.forced {
            if player.current_block_id.0 != prev.0 {
                f.block_resets += 1;
                if f.block_resets <= 3 || f.block_resets.is_multiple_of(600) {
                    log!("force block: the game had put back {:?} (we wrote {:?}); {} times", player.current_block_id, prev, f.block_resets);
                }
            }
        }
    }
    write_override(player, id);
    player.current_block_id = id;
    player.block_position.x = at.x;
    player.block_position.y = at.y;
    player.block_position.z = at.z;
    f.forced = Some((id, at));
    if f.block_written != Some(id.0) {
        f.block_written = Some(id.0);
        log!("force block: {} at local ({:.1}, {:.1}, {:.1})", maps::name(id), at.x, at.y, at.z);
    }
}

/// Writes the player's block and block position (the game streams the maps
/// around them).
fn p_block(id: eldenring::cs::BlockId, pos: Vec3) {
    if let Some(p) = game::main_player() {
        p.current_block_id = id;
        p.block_position.x = pos.x;
        p.block_position.y = pos.y;
        p.block_position.z = pos.z;
    }
}

/// The character's block override at a landing or at the end of a flight
/// at `at` (libfpv coordinates): back to the game's own from the launch for
/// a landing near the launch point; else the tile the flight forced last,
/// the one the character lands in. (The launch's value elsewhere is a map
/// the character is not in: a landing at Stormveil with Volcano Manor's,
/// left there by an earlier flight, killed the character a second later.)
fn restore_block_override(f: &mut Flight, at: Option<Vec3>) {
    let Some(origin) = f.override_orig.take() else { return };
    let Some(p) = game::main_player() else { return };
    let near_launch = at.is_none_or(|a| Vec3::new(a.x - f.home.x, 0.0, a.z - f.home.z).length() < 100.0);
    if near_launch || f.forced.is_none() {
        p.chr_ins.block_origin_override = origin;
        log!("character's block_origin_override back to {} (the launch's)", maps::name(origin));
    } else {
        log!(
            "character's block_origin_override left at {} where it lands (it was {} at the launch)",
            maps::name(p.chr_ins.block_origin_override),
            maps::name(origin)
        );
    }
}

/// Whether the player has the piloting pose on (F8 > Fly > Pilot).
fn pilot_pose_on(api: &Api) -> bool {
    let mut pc = fpv::fpv_pilot_config { struct_size: std::mem::size_of::<fpv::fpv_pilot_config>() as u32, ..Default::default() };
    let r = unsafe { (api.fpv_pilot_get_config)(&mut pc) };
    r != fpv::FPV_OK || pc.features & fpv::FPV_PILOT_POSE != 0
}

/// F8 > Fly > Pilot as the player has it (the stand-in off if libfpv
/// doesn't answer).
fn pilot_config(api: &Api) -> fpv::fpv_pilot_config {
    let mut pc = fpv::fpv_pilot_config { struct_size: std::mem::size_of::<fpv::fpv_pilot_config>() as u32, ..Default::default() };
    if unsafe { (api.fpv_pilot_get_config)(&mut pc) } != fpv::FPV_OK {
        pc.features = 0;
    }
    #[cfg(feature = "debug-tools")]
    {
        let d = f32::from_bits(STAND_IN_TEST.load(Ordering::Relaxed));
        if d > 0.0 {
            pc.stand_in_distance = d;
            pc.stand_in_return_distance = d / 2.0;
        }
    }
    pc
}

/// Test scripts (`set stand_in_distance`): the stand-in's distance instead
/// of F8's (0: F8's).
#[cfg(feature = "debug-tools")]
static STAND_IN_TEST: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Whether the character stands in for the drone `d` from the launch spot:
/// with the stand-in on, beyond its distance, and once standing in
/// (`standing`) until it is back within the return distance.
fn stand_in_wanted(standing: bool, pc: &fpv::fpv_pilot_config, d: f32) -> bool {
    if pc.features & fpv::FPV_PILOT_STAND_IN == 0 {
        return false;
    }
    if standing { d >= pc.stand_in_return_distance } else { d > pc.stand_in_distance }
}

fn stand_in_why(pc: &fpv::fpv_pilot_config) -> String {
    if pc.features & fpv::FPV_PILOT_STAND_IN == 0 {
        "the stand-in is off (F8 > Fly > Pilot)".into()
    } else {
        format!("the drone within {:.0} m", pc.stand_in_distance)
    }
}

/// The way the character faces (radians, 0 = +Z; its model faces -Z).
fn chr_yaw(chr: &ChrIns) -> Option<f32> {
    let ph = game::physics(chr)?;
    let o = ph.orientation;
    let q = Quat::from_xyzw(o.0, o.1, o.2, o.3);
    let f = q * Vec3::NEG_Z;
    (f.x.abs() + f.z.abs() > 1e-3).then(|| f.x.atan2(f.z))
}

fn player_max_hp(chr: &ChrIns) -> Option<i32> {
    let modules = game::deref_owned(&chr.modules)?;
    Some(game::deref_owned(&modules.data)?.max_hp)
}

fn set_player_hp(chr: &mut ChrIns, hp: i32) {
    if let Some(data) = game::deref_owned(&chr.modules).and_then(|m| game::deref_owned(&m.data)) {
        data.hp = hp;
    }
}

/// The prop damage (to each prop) for a hit that took `lost` HP of `max`
/// from the character standing in: a quarter of its HP breaks every prop,
/// a graze takes a quarter of each; less than 1 % is no hit (a tick of
/// poison, rot or the like).
fn hit_damage(lost: i32, max: i32) -> Option<f32> {
    if lost <= 0 || (lost as i64) * 100 < max as i64 {
        return None;
    }
    Some((4.0 * lost as f32 / max.max(1) as f32).clamp(0.25, 1.0))
}

/// The character as the flight needs it: invisible, no damage, no gravity
/// (the game's own gravity under a position-writing controller builds a
/// hidden fall that kills on touchdown), no collision, no movement from
/// input.
fn apply_flying_character(chr: &mut ChrIns, visible: bool, collide: bool, gravity: bool, hittable: bool) {
    let landing = collide;
    chr.chr_flags1c5.set_enable_render(visible);
    chr.debug_flags.set_disabled_hit(!hittable);
    chr.debug_flags.set_disabled_movement(true);
    chr.debug_flags.set_disabled_secondary_actions(true);
    chr.chr_flags1c4.set_no_gravity(!gravity);
    if let Some(ph) = game::physics(chr) {
        ph.gravity_disabled = !gravity;
        ph.gravity_multiplier = if gravity { 1.0 } else { 0.0 };
    }
    if let Some(ctrl) = game::deref_owned(&chr.chr_ctrl) {
        ctrl.flags.set_disable_map_collision(!landing);
        ctrl.flags.set_disable_character_capsule_collision(!landing);
    }
}

fn save_character(chr: &mut ChrIns) -> Saved {
    let ph = game::physics(chr);
    let ctrl = game::deref_owned(&chr.chr_ctrl);
    Saved {
        gravity_multiplier: ph.as_ref().map(|p| p.gravity_multiplier).unwrap_or(1.0),
        gravity_disabled: ph.as_ref().map(|p| p.gravity_disabled).unwrap_or(false),
        no_gravity: chr.chr_flags1c4.no_gravity(),
        disabled_hit: chr.debug_flags.disabled_hit(),
        disabled_movement: chr.debug_flags.disabled_movement(),
        disabled_secondary: chr.debug_flags.disabled_secondary_actions(),
        disable_map_collision: ctrl.as_ref().map(|c| c.flags.disable_map_collision()).unwrap_or(false),
        disable_capsule: ctrl.as_ref().map(|c| c.flags.disable_character_capsule_collision()).unwrap_or(false),
        hud_type: None,
        camera_mask: game::camera().map(|c| c.camera_mask),
        player_no_dead: dbg_flags().map(|d| d.player_no_dead),
    }
}

/// The game's debug flags (GameData.PlayerNoDead and others).
fn dbg_flags() -> Option<&'static mut eldenring::cs::WorldChrManDbgFlags> {
    crate::game::instance::<eldenring::cs::WorldChrManDbgFlags>()
}

/// `libfpv_eldenring.flight` next to the DLL: what to put back if the game
/// stops during a flight (the HUD option is saved with the game's settings).
fn flight_marker(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join("libfpv_eldenring.flight")
}

fn write_flight_marker(dir: &std::path::Path, s: &Saved) {
    let _ = std::fs::write(flight_marker(dir), marker_text(s));
}

/// The flight marker: what a flight changed that outlives the game (the
/// HUD option, saved with the game's options) or that the next start must
/// put back; -1 for unknown.
fn marker_text(s: &Saved) -> String {
    format!(
        "hud_type={}\nplayer_no_dead={}\n",
        s.hud_type.map(|v| v as i32).unwrap_or(-1),
        s.player_no_dead.map(|v| v as i32).unwrap_or(-1)
    )
}

/// The HUD option and PlayerNoDead a marker holds (`key=value` lines; -1,
/// absent or unreadable: unknown).
fn marker_values(text: &str) -> (Option<u8>, Option<bool>) {
    let get = |k: &str| {
        text.lines()
            .filter_map(|l| l.split_once('='))
            .find(|(a, _)| a.trim() == k)
            .and_then(|(_, v)| v.trim().parse::<i32>().ok())
            .filter(|v| *v >= 0)
    };
    (get("hud_type").and_then(|h| u8::try_from(h).ok()), get("player_no_dead").map(|v| v != 0))
}

/// At the first frame in game: a flight that never ended (the game was
/// stopped mid-flight) left its marker; put the HUD option back.
fn recover_interrupted_flight(dir: &std::path::Path) {
    let path = flight_marker(dir);
    let Ok(text) = std::fs::read_to_string(&path) else { return };
    let (hud, no_dead) = marker_values(&text);
    if let Some(h) = hud {
        let mut saved = Saved {
            gravity_multiplier: 1.0,
            gravity_disabled: false,
            no_gravity: false,
            disabled_hit: false,
            disabled_movement: false,
            disabled_secondary: false,
            disable_map_collision: false,
            disable_capsule: false,
            hud_type: Some(h),
            camera_mask: None,
            player_no_dead: None,
        };
        hide_hud(false, &mut saved);
    }
    if let (Some(v), Some(d)) = (no_dead, dbg_flags()) {
        d.player_no_dead = v;
    }
    log!("an interrupted flight was found ({}): HUD option and flags restored", text.replace('\n', " "));
    let _ = std::fs::remove_file(&path);
}

/// The character as `s` has it. False when the game had no physics or
/// controller of it to put back: to be done again.
fn restore_character(chr: &mut ChrIns, s: &Saved) -> bool {
    chr.chr_flags1c5.set_enable_render(true);
    chr.debug_flags.set_disabled_hit(s.disabled_hit);
    chr.debug_flags.set_disabled_movement(s.disabled_movement);
    chr.debug_flags.set_disabled_secondary_actions(s.disabled_secondary);
    chr.chr_flags1c4.set_no_gravity(s.no_gravity);
    let ph = game::physics(chr);
    let ctrl = game::deref_owned(&chr.chr_ctrl);
    let whole = ph.is_some() && ctrl.is_some();
    if let Some(ph) = ph {
        ph.gravity_disabled = s.gravity_disabled;
        ph.gravity_multiplier = if s.gravity_multiplier > 0.0 { s.gravity_multiplier } else { 1.0 };
    }
    if let Some(ctrl) = ctrl {
        ctrl.flags.set_disable_map_collision(s.disable_map_collision);
        ctrl.flags.set_disable_character_capsule_collision(s.disable_capsule);
    }
    whole
}

/// The game's camera from libfpv's FPV camera. The vertical FOV is redone
/// for the screen's aspect, since libfpv widened it for the lens at its
/// own aspect_hint (INTEGRATION.md, "Recompute the lens FOV").
fn camera_from_frame(frame: &fpv_frame, view: u32, eye: Vec3) -> (CamWrite, fpv::fpv_camera) {
    let c = match view {
        1 => frame.chase_camera,
        2 => los_camera(frame, eye),
        _ => frame.camera,
    };
    let mut cw = camera_from(frame, &c, view == 0);
    // The chase and LOS cameras have no lens: libfpv's FOV as it is.
    if view != 0 {
        cw.fov = c.fov_y_degrees.to_radians().clamp(0.2, 170f32.to_radians());
    }
    (cw, c)
}

/// The view libfpv is told for the mod's: the mod's LOS view is from the
/// launch spot, not from libfpv's pilot (who follows the drone here), so
/// it is libfpv's pilot view, with the mod's camera as the listener.
fn libfpv_view(view: u32) -> fpv::fpv_view {
    match view {
        2 => fpv::FPV_VIEW_PILOT,
        v => v as fpv::fpv_view,
    }
}

/// A camera as libfpv's listener: its position and its rotation (the
/// quaternion turning +X, +Y, +Z to its right, up and forward).
fn listener_of(c: &fpv::fpv_camera) -> ([f32; 3], [f32; 4]) {
    let (r, u, f) = (Vec3::from_array(c.right), Vec3::from_array(c.up), Vec3::from_array(c.forward));
    let q = Quat::from_mat3(&glam::Mat3::from_cols(r, u, f)).normalize();
    (c.position, q.to_array())
}

/// The pilot's head as libfpv's listener: at `eye`, facing `yaw` (radians
/// from +Z). Without one libfpv has its pilot face north.
fn pilots_ears(eye: Vec3, yaw: f32) -> ([f32; 3], [f32; 4]) {
    (eye.to_array(), Quat::from_rotation_y(yaw).to_array())
}

/// The pilot's eyes above the feet, as libfpv's own LOS camera.
const PILOT_EYE: f32 = 1.6;

/// Parked: the drone's centre this close over the ground (m) for this long
/// (s).
const PARK_AGL: f32 = 0.3;
const PARK_TIME: f32 = 0.5;
/// Parked, and going up or down faster than this (m/s): on a lift, whose
/// plate is looked for from this much over the drone's centre (m).
const RIDING: f32 = 0.5;
const RIDING_SLACK: f32 = 0.3;
/// A drone that sat on something moving less than this long ago (s) and has
/// this much of it over its centre (m, more than libfpv's delay makes of a
/// lift), for this many frames, was swallowed by it; looked for this far up
/// (m).
const CARRIED_FOR: f64 = 2.0;
const SUNK: f32 = 0.5;
const SUNK_FRAMES: u32 = 6;
const SWALLOWED: f32 = 3.0;

/// A blast farther from the drone than this many radii is not passed on
/// (libfpv's gust is nothing past twelve).
const BLAST_REACH: f32 = 12.0;

/// The stand-in's distances from the launch spot (libfpv's defaults; the
/// player changes them in F8 > Fly > Pilot): it starts beyond 20 m and ends
/// back within 10 m.
const STAND_IN_DISTANCE: f32 = 20.0;
const STAND_IN_RETURN: f32 = 10.0;

/// The line of sight camera from the launch spot: libfpv's own (pilot's
/// head, facing the drone, 50°) but from the pilot at home. libfpv's pilot
/// position follows the drone in this mod (no range limits).
fn los_camera(frame: &fpv_frame, eye: Vec3) -> fpv::fpv_camera {
    let pos = Vec3::from_array(frame.position);
    let fwd = (pos - eye).try_normalize().unwrap_or(HOST_FORWARD);
    // Left-handed: X right = up x forward.
    let right = UP.cross(fwd).try_normalize().unwrap_or(Vec3::X);
    let up = fwd.cross(right);
    let mut c = frame.los_camera;
    c.position = eye.to_array();
    c.forward = fwd.to_array();
    c.right = right.to_array();
    c.up = up.to_array();
    c.fov_y_degrees = 50.0;
    c.distortion_k1 = 0.0;
    c.distortion_k2 = 0.0;
    c.distortion_zoom = 1.0;
    c
}

/// The drone model and shadow for the renderer: the model in the chase
/// and LOS views when nothing of the world stands between it and the
/// camera; the shadow on the ground under the drone in every view, darker
/// the closer the drone is to it.
fn scene3d(frame: &fpv_frame, view: u32, cw: &CamWrite, cam: &fpv::fpv_camera, drone_havok: Vec3) -> shared::Scene3d {
    let mut s = shared::Scene3d {
        cam_pos: cam.position,
        right: cw.right.to_array(),
        up: cw.up.to_array(),
        forward: cw.forward.to_array(),
        fov_y: cw.fov,
        pos: frame.position,
        rot: frame.rotation,
        ..Default::default()
    };
    for i in 0..4 {
        s.rpm[i] = frame.motors[i].rpm;
        s.prop_damage[i] = frame.motors[i].prop_damage;
    }
    // In sight: a ray from the camera to the point hits nothing before it.
    let sight = |to: Vec3| {
        let d = to - cw.pos;
        let len = d.length();
        len < 0.3 || game::cast_ray(cw.pos, d * ((len - 0.3) / len), game::RAY_FILTER_MAP).is_none()
    };
    s.model = view != 0 && sight(drone_havok);
    let ground = game::cast_ray_with_normal(drone_havok, -UP, SHADOW_REACH, game::RAY_FILTER_MAP);
    let mut seen = None;
    if let Some((t, n)) = ground {
        let g = drone_havok - UP * t;
        let fade = ((SHADOW_REACH - t) / (SHADOW_REACH - 3.0)).clamp(0.0, 1.0);
        seen = Some(sight(g + n * 0.2));
        if fade > 0.0 && n.y > 0.2 && seen == Some(true) {
            s.ground = world::to_fpv(g).to_array();
            s.normal = n.to_array();
            s.shadow = 0.55 * fade;
        }
    }
    let g = &frame.ghost;
    let ghost = world::to_havok(Vec3::from_array(g.position));
    // (Not from inside it: it starts where the drone does.)
    if g.active != 0 && (ghost - cw.pos).length() > GHOST_NEAR && sight(ghost) {
        s.ghost = Some(shared::Ghost3d { pos: g.position, rot: g.rotation, rpm: g.motor_rpm, prop_damage: g.prop_damage });
        log_every!(2.0, "ghost: drawn at {ghost:.1?}, {:.1} m from the drone, at {:.1} s of its flight", (ghost - drone_havok).length(), g.time);
    }
    log_every!(5.0, "drone model: view {view}, model drawn {}, ground {:.2?}, shadow in sight {:?}, shadow {:.2}", s.model, ground, seen, s.shadow);
    s
}

/// A ghost closer to the camera than this isn't drawn (metres).
const GHOST_NEAR: f32 = 0.6;

/// Above this height the drone casts no shadow.
const SHADOW_REACH: f32 = 60.0;

fn camera_from(frame: &fpv_frame, c: &fpv::fpv_camera, fpv_view: bool) -> CamWrite {
    let pos = world::to_havok(Vec3::from_array(c.position));
    let aspect = game::render_cam().map(|cam| cam.aspect_ratio).filter(|a| *a > 0.5 && *a < 5.0).unwrap_or(16.0 / 9.0);
    let edge = |a: f32| {
        let r2 = 1.0 / (1.0 + a * a);
        (1.0 + c.distortion_k1 * r2 + c.distortion_k2 * r2 * r2) / c.distortion_zoom.max(0.01)
    };
    let fov_y = c.fov_y_degrees.to_radians();
    let hint = if c.aspect_hint > 0.1 { c.aspect_hint } else { aspect };
    // With the video feed's resolution effect the lens works at the camera's
    // own aspect (aspect_hint), so libfpv's FOV is already exact.
    let feed_res = fpv_view
        && config::get().video_feed
        && config::get().render
        && frame.video_feed.flags & fpv::FPV_VIDEO_FEED_RESOLUTION != 0;
    let fov = if fpv_view && !feed_res && (c.distortion_k1 != 0.0 || c.distortion_k2 != 0.0) {
        2.0 * ((fov_y * 0.5).tan() * edge(hint) / edge(aspect)).atan()
    } else {
        fov_y
    };
    let fov = fov.clamp(0.2, 170f32.to_radians());
    let (right, up, forward) = (Vec3::from_array(c.right), Vec3::from_array(c.up), Vec3::from_array(c.forward));
    CamWrite { right, up, forward, pos, fov, near: near_plane(pos, right, up, forward, fov, aspect.max(16.0 / 9.0)) }
}

/// The near plane for this frame (INTEGRATION.md, "Choose the near plane
/// per frame"): rays through the frustum's centre, edge midpoints and
/// corners, 0.8 x the closest depth along the view axis, 0.01 to 0.2 m.
fn near_plane(pos: Vec3, right: Vec3, up: Vec3, forward: Vec3, fov_y: f32, aspect: f32) -> f32 {
    let ty = (fov_y * 0.5).tan();
    let tx = ty * aspect;
    let mut closest = f32::MAX;
    for (sx, sy) in [(0.0, 0.0), (1.0, 0.0), (-1.0, 0.0), (0.0, 1.0), (0.0, -1.0), (1.0, 1.0), (1.0, -1.0), (-1.0, 1.0), (-1.0, -1.0)] {
        let d = (forward + right * (sx * tx) + up * (sy * ty)).normalize_or_zero();
        if d == Vec3::ZERO {
            continue;
        }
        if let Some(h) = game::cast_ray(pos, d * 0.5, game::RAY_FILTER_MAP) {
            // (0 with the camera on the surface itself: as close as can be.)
            closest = closest.min((h - pos).dot(forward));
        }
    }
    // Nothing close: the game's own 5 cm (foliage has no collision, and a
    // whoop flies through it). Down to 1 cm (libfpv's own FPV near plane):
    // the canopy keeps the lens 13 mm off a surface, and a 2 cm floor let a
    // camera pressed to a wall see through it.
    if closest == f32::MAX { 0.05 } else { (0.8 * closest).clamp(0.01, 0.2) }
}

fn write_camera(cw: &CamWrite) {
    let Some(cs) = game::camera() else { return };
    // No copies from the game's other cameras into the render camera.
    cs.camera_mask = 0;
    if let Some(cam) = game::render_cam() {
        game::set_cam(cam, cw.right, cw.up, cw.forward, cw.pos);
        cam.fov = cw.fov;
        cam.near_plane = cw.near;
    }
}

fn release_camera(s: &Saved) {
    if let (Some(cs), Some(mask)) = (game::camera(), s.camera_mask) {
        cs.camera_mask = mask;
    }
    if let Some(w) = game::world_chr_man() {
        if let Some(mut cc) = w.chr_cam {
            unsafe { cc.as_mut().request_camera_reset = true };
        }
    }
}

/// The game's HUD option off during a flight (restored after), and the
/// pieces it doesn't cover cleared every frame.
fn hide_hud(hide: bool, saved: &mut Saved) {
    let Some(gdm) = game::game_data_man() else { return };
    let Some(settings) = game::deref_owned(&gdm.game_settings) else { return };
    let cur = unsafe { *(&settings.hud_type as *const HudType as *const u8) };
    if hide {
        saved.hud_type = Some(cur);
        settings.hud_type = HudType::Off;
        log!("HUD option {cur} -> Off for the flight");
    } else if let Some(prev) = saved.hud_type {
        let v = match prev {
            0 => HudType::Off,
            2 => HudType::Auto,
            _ => HudType::On,
        };
        settings.hud_type = v;
        if let Some(fe) = game::fe_man() {
            fe.hud_state = CSFeManHudState::Default;
        }
        log!("HUD option restored to {prev}");
    }
}

fn hide_hud_frame() {
    if let Some(fe) = game::fe_man() {
        fe.hud_state = CSFeManHudState::HideAll;
        fe.area_welcome_message_request = false;
        fe.frontend_values.enable_equip_hud = false;
    }
}

fn set_action_label(api: &Api, flying: bool) {
    let label = CString::new(action_label(flying, PILOT_VIEW.load(Ordering::Relaxed), REPLAY.load(Ordering::Relaxed))).unwrap();
    unsafe { (api.fpv_overlay_set_action)(ACTION_TOGGLE_FLIGHT, label.as_ptr()) };
}

/// The overlay's action button: what F9 does now.
fn action_label(flying: bool, pilot_view: bool, replay: bool) -> &'static str {
    match (flying, pilot_view) {
        (true, _) if replay => "Stop the replay (F9 or Y)",
        (true, true) => "Back to the drone (F9 or F; Y: end the flight here)",
        (true, false) => "End the flight here (F9; Y: back to the start; F: goggles off)",
        _ => "Launch the drone (F9)",
    }
}

/// Over a gap in the map's collision: which other ray filters find
/// something under the drone (logged, to learn what the gaps are).
fn diagnose_filters(at: Vec3) {
    let mut out = Vec::new();
    for filter in [0x0000_0000u32, 0x0200_0058, 0x0000_0058, 0x0200_0000, 0x0000_0001, 0x0000_0008, 0x0000_0010, 0x0000_0040, 0xffff_ffff] {
        let hit = game::cast_ray(at, -UP * 1000.0, filter).map(|g| at.y - g.y);
        out.push(format!("{filter:#x}: {}", hit.map_or("-".to_string(), |d| format!("{d:.1}"))));
    }
    let up = game::cast_ray(at, UP * 300.0, game::RAY_FILTER_MAP).map(|g| g.y - at.y);
    let up0 = game::cast_ray(at, UP * 300.0, 0).map(|g| g.y - at.y);
    let block = game::main_player().map(|p| format!("{:?}", p.current_block_id)).unwrap_or_default();
    log!("collision gap at Havok {:.1?}: down {} | up map {:?} up 0x0 {:?} | block {block}", at, out.join(", "), up, up0);
}

/// Asks the game to save (GameMan.save_requested, which the game sets itself
/// when it wants a save).
fn request_save(why: &str) {
    match crate::game::instance::<eldenring::cs::GameMan>() {
        Some(gm) => {
            gm.save_requested = true;
            log!("save requested ({why}); save state {}", gm.save_state);
        }
        None => log!("save request ({why}) failed: no GameMan"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{FakeGame, blasts, damage, drone, floor, frame_at, globals, gps_homes, listeners, plane, press, set_world, sim_api, temp_dir, views};
    use eldenring::cs::BlockId;

    /// The mod in a fake game (`testing::FakeGame`): the character on flat
    /// ground at Havok y 0 with 500 HP, libfpv the stub with a fake drone.
    /// Each `frame` runs the game tasks in the game's order.
    pub(super) struct InGame {
        pub(super) m: Mod,
        pub(super) game: FakeGame,
        /// The fake world's planes (Havok), moved by a world shift.
        planes: Vec<crate::testing::Plane>,
        /// A world shift the game makes at the next frame (between the
        /// pre- and post-shift tasks).
        shift: Option<Vec3>,
        /// Every line logged so far.
        pub(super) log: Vec<String>,
        _g: crate::testing::Globals,
    }

    pub(super) fn in_game(test: &str) -> InGame {
        in_game_with(test, |_| {})
    }

    /// `in_game` with a libfpv changed by `f` (`testing::sim_api_with`).
    fn in_game_with(test: &str, f: impl FnOnce(&mut fpv::Api)) -> InGame {
        in_game_on(test, crate::testing::sim_api_with(f))
    }

    /// `in_game` on this libfpv.
    fn in_game_on(test: &str, api: &'static fpv::Api) -> InGame {
        let g = globals();
        world::reset();
        shared::init();
        for flag in [&REQ_TOGGLE_FLIGHT, &REQ_END_FLIGHT, &REQ_NEXT_VIEW, &REQ_PILOT_VIEW, &PILOT_VIEW, &OVERLAY_WANTS_INPUT, &HOLD_INPUT_BLOCK, &FLYING, &REPLAY, &FREE_CAMERA] {
            flag.store(false, Ordering::Relaxed);
        }
        set_world(&[floor(0.0)]);
        // Each test's clock starts past the last one's: `log_every!` keeps
        // its last time per call site, for all threads.
        static START: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
        crate::log::set_clock(START.fetch_add(1, Ordering::Relaxed) as f64 * 100_000.0);
        crate::log::take_lines();
        let mut game = FakeGame::in_game(Vec3::ZERO, 500);
        // On the overworld: the middle of Limgrave's m60_42_36, standing on
        // its collision.
        let tile = BlockId::from_parts(60, 42, 36, 0);
        let p = game::main_player().unwrap();
        p.current_block_id = tile;
        p.block_position.x = 128.0;
        p.block_position.z = 128.0;
        game.set_hit(((tile.0 as u32 as u64) << 32) | 1);
        let mut s = InGame { m: Mod::new(temp_dir(test), Some(api)), game, planes: vec![floor(0.0)], shift: None, log: Vec::new(), _g: g };
        s.frame();
        s
    }

    pub(super) fn player() -> &'static mut PlayerIns {
        game::main_player().expect("the fake game's player")
    }

    fn modules() -> &'static mut eldenring::cs::ChrInsModuleContainer {
        game::deref_owned(&player().chr_ins.modules).unwrap()
    }

    impl InGame {
        pub(super) fn frame(&mut self) {
            crate::log::set_clock(crate::log::elapsed() + 1.0 / 60.0);
            let m = &mut self.m;
            m.task_input();
            m.task_pre_shift();
            if let Some(d) = self.shift.take() {
                // The game moves everything by `d` (Havok).
                let ph = game::physics(&player().chr_ins).unwrap();
                ph.position = game::to_hv(hv(&ph.position) + d);
                for p in &mut self.planes {
                    p.point += d;
                }
                set_world(&self.planes);
            }
            m.task_post_shift();
            m.task_pre_behavior();
            m.task_main(1.0 / 60.0);
            m.task_after_camera();
            if let Some(api) = m.api {
                mesh::pump(api);
            }
            self.log.extend(crate::log::take_lines());
        }

        /// The world is now these planes (Havok).
        pub(super) fn world(&mut self, planes: &[crate::testing::Plane]) {
            self.planes = planes.to_vec();
            set_world(planes);
        }

        /// A line containing `pat` was logged.
        pub(super) fn saw(&self, pat: &str) -> bool {
            self.log.iter().any(|l| l.contains(pat))
        }

        pub(super) fn flying(&self) -> bool {
            self.m.flight.is_some()
        }

        /// Launched and flying (its first frames are skipped).
        pub(super) fn launched(test: &str) -> InGame {
            let mut s = in_game(test);
            s.f9();
            s.frames(5);
            assert!(s.flying(), "launched: {:?}", s.log);
            s
        }

        /// Flies at `v` (m/s, libfpv) for `secs`, then hovers.
        pub(super) fn fly(&mut self, v: Vec3, secs: f32) {
            drone(|f| f.velocity = v.to_array());
            self.frames((secs * 60.0) as usize);
            drone(|f| f.velocity = [0.0; 3]);
        }

        pub(super) fn drone_at(&self) -> Vec3 {
            Vec3::from_array(drone(|f| f.position))
        }

        pub(super) fn frames(&mut self, n: usize) {
            for _ in 0..n {
                self.frame();
            }
        }

        /// F9 (or the overlay's action), seen at the next frame.
        pub(super) fn f9(&mut self) {
            REQ_TOGGLE_FLIGHT.store(true, Ordering::Relaxed);
            self.frame();
        }

        pub(super) fn feet(&self) -> Vec3 {
            hv(&game::physics(&game::main_player().unwrap().chr_ins).unwrap().position)
        }
    }

    #[test]
    fn tasks_run_on_the_mod_and_a_panic_stays_in_its_task() {
        let _g = globals();
        init(temp_dir("with-mod"), None);
        let view = |v: u32| {
            move |m: &mut Mod| {
                m.view = v;
                assert!(v != 9, "a bug in a task");
            }
        };
        with_mod("test", view(2));
        assert_eq!(MOD.lock().unwrap().as_ref().unwrap().view, 2);
        crate::log::take_lines();
        // (Its line comes once in 5 s, for all threads: after any other test's.)
        crate::log::set_clock(1.0e12);
        with_mod("boom", view(9));
        assert!(crate::log::take_lines().iter().any(|l| l.contains("task boom: panic caught")));
        // The panic poisoned the lock: the next task still runs.
        with_mod("after", view(1));
        let mut g = MOD.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(g.as_ref().unwrap().view, 1);
        *g = None;
        drop(g);
        MOD.clear_poison();
        with_mod("none", view(0));
        assert!(MOD.lock().unwrap().is_none(), "no mod: nothing runs");
    }

    #[test]
    fn libfpv_log_lines_name_their_level() {
        crate::log::take_lines();
        for (level, name) in [(0, "debug"), (1, "info"), (2, "WARN"), (3, "ERROR"), (9, "ERROR")] {
            let msg = CString::new(format!("message {level}")).unwrap();
            unsafe { fpv_log_cb(std::ptr::null_mut(), level, msg.as_ptr()) };
            assert_eq!(crate::log::take_lines(), vec![format!("libfpv {name}: message {level}")]);
        }
    }

    #[test]
    fn f9_on_torrent_dismounts_first_then_launches() {
        let mut s = in_game("torrent");
        let ride = game::deref_owned(&modules().ride).unwrap();
        ride.is_mounted = true;
        s.f9();
        assert!(s.saw("F9 on Torrent: requesting a dismount") && !s.flying());
        s.frame();
        // The dismount is asked for as if its button were pressed.
        let ar = game::deref_owned(&modules().action_request).unwrap();
        assert!(ar.action_requests.rideoff() && ar.new_action_presses.rideoff());
        ride.is_mounted = false;
        s.frame();
        assert!(s.saw("dismounted: launching") && s.flying());
    }

    #[test]
    fn a_dismount_that_never_comes_refuses_the_launch() {
        let mut s = in_game("torrent-stuck");
        game::deref_owned(&modules().ride).unwrap().is_mounting = true;
        s.f9();
        s.frames(160);
        assert!(s.saw("launch refused: still on Torrent after the dismount request") && !s.flying());
        assert!(s.m.dismount_until.is_none());
    }

    #[test]
    fn a_dead_character_cannot_launch_and_a_death_ends_the_flight() {
        let mut s = in_game("dead");
        let data = game::deref_owned(&modules().data).unwrap();
        data.hp = 0;
        s.f9();
        assert!(s.saw("launch refused: the character is dead") && !s.flying());
        data.hp = 400;
        data.max_hp = 400;
        s.f9();
        s.frames(5);
        assert!(s.flying());
        let _ = damage();
        data.hp = 300;
        s.frame();
        assert!(s.saw("hit #1: the drone was hit (100 HP of 400): 1.00 damage to each prop"), "{:?}", &s.log[s.log.len() - 5..]);
        assert_eq!(damage(), vec![(-1, 1.0)]);
        assert_eq!(data.hp, 400, "the character keeps its HP");
        data.hp = 0;
        s.frame();
        assert!(s.saw("FLIGHT ENDED (the character died)") && !s.flying());
    }

    #[test]
    fn a_blast_near_the_drone_blows_it_and_breaks_its_props_within_the_radius() {
        use eldenring::cs::{CSBulletIns, CSBulletManager};
        let mut s = InGame::launched("blast");
        let man = s.game.singleton::<CSBulletManager>();
        let row = s.game.zeroed::<eldenring::param::BULLET_PARAM_ST>();
        row.set_hit_radius(1.0);
        row.set_hit_radius_max(4.0);
        row.set_life(0.5);
        let b = s.game.zeroed::<CSBulletIns>();
        b.fly_state.base.param.param_id = 10500;
        crate::testing::link(&mut b.fly_state.base.param.param_row, row);
        let under = s.m.flight.as_ref().unwrap().drone_havok - UP * 3.0;
        b.physics.position.0 = under.x;
        b.physics.position.1 = under.y;
        b.physics.position.2 = under.z;
        let _ = (damage(), blasts());
        crate::testing::link(&mut man.bullets.head, b);
        s.frame();
        assert!(s.saw("blast: bullet 10500 3.0 m from the drone, radius 4.0 m: the props hit"), "{:?}", &s.log[s.log.len() - 5..]);
        let gusts = blasts();
        assert_eq!(gusts.len(), 1);
        assert!(gusts[0].0.abs_diff_eq(world::to_fpv(under), 0.01) && gusts[0].1 == 4.0, "{gusts:?}");
        assert!(damage().contains(&(-1, 1.0)));
        // The same bullet is no new blast; one far away is none at all.
        s.frame();
        assert!(blasts().is_empty());
        b.field_ins_handle.block_id = eldenring::cs::BlockId::from_parts(60, 1, 1, 0);
        let far = under + Vec3::X * 60.0;
        b.physics.position.0 = far.x;
        s.frame();
        assert!(blasts().is_empty() && s.log.iter().filter(|l| l.starts_with("blast:")).count() == 1);
        // One 6 m off with a radius of 4 m: a gust, the props whole.
        b.field_ins_handle.block_id = eldenring::cs::BlockId::from_parts(60, 2, 2, 0);
        b.physics.position.0 = under.x;
        b.physics.position.1 = under.y - 3.0;
        s.frame();
        assert!(s.log.iter().any(|l| l == "blast: bullet 10500 6.0 m from the drone, radius 4.0 m"), "{:?}", &s.log[s.log.len() - 3..]);
        assert!(blasts().len() == 1 && damage().is_empty());
    }

    #[test]
    fn a_spirit_spring_under_the_drone_blows_it_up_its_column() {
        use crate::msb::tests::Fake;
        let mut s = InGame::launched("spring");
        // A spring 128 m into the tile: under the launch spot.
        let mut m60 = Fake::new();
        m60.0[..4].copy_from_slice(b"MSB ");
        m60.region(0x200, 0x800, crate::msb::REGION_MOUNT_JUMP, 2, [128.0, -1.0, 128.0], 7.0, 55.0);
        m60.list("POINT_PARAM_ST", &[0x200]);
        s.game.set_msbs(&[("m60_42_36_00", m60.base())]);
        let _ = crate::testing::winds();
        s.frames(70);
        let w = crate::testing::winds();
        assert!(!w.is_empty() && w.iter().all(|v| v.len() == 1), "{w:?}");
        let outlet = w.last().unwrap()[0];
        assert!((outlet - world::to_fpv(Vec3::new(0.0, -2.0, 0.0))).length() < 0.1, "{outlet:?}");
        assert!(s.saw("spirit spring at") && s.saw("the drone is in its column"), "{:?}", &s.log[s.log.len().saturating_sub(5)..]);
        // Flown out of it, the spring forgotten with its map: no sources.
        s.fly(Vec3::new(20.0, 0.0, 0.0), 1.0);
        assert!(s.saw("the drone left its column"));
        s.game.set_msbs(&[]);
        s.frames(70);
        assert_eq!(crate::testing::winds().last(), Some(&Vec::new()));
    }

    #[test]
    fn a_block_the_game_puts_back_is_forced_again_at_the_frames_start() {
        let mut s = InGame::launched("force-block");
        s.fly(Vec3::new(0.0, 2.0, 0.0), 1.0);
        let (id, at) = s.m.flight.as_ref().unwrap().forced.expect("a forced block");
        let other = BlockId::from_parts(60, 40, 36, 0);
        for i in 0..5 {
            player().current_block_id = other;
            s.m.task_input();
            assert_eq!(player().current_block_id.0, id.0);
            assert_eq!(player().chr_ins.block_origin_override.0, id.0);
            assert_eq!(player().block_position.x, at.x);
            assert_eq!(s.m.flight.as_ref().unwrap().block_resets, i + 1);
        }
        s.log.extend(crate::log::take_lines());
        assert_eq!(s.log.iter().filter(|l| l.contains("force block (frame start): the game had put back")).count(), 3);
        // Without the origin override: the block only.
        s.m.sw.origin_override = false;
        player().chr_ins.block_origin_override = other;
        player().current_block_id = other;
        s.m.task_input();
        assert_eq!((player().current_block_id.0, player().chr_ins.block_origin_override.0), (id.0, other.0));
    }

    #[test]
    fn a_flight_ended_in_a_springs_column_takes_its_wind_away() {
        use crate::msb::tests::Fake;
        let mut s = InGame::launched("spring-end");
        let mut m60 = Fake::new();
        m60.0[..4].copy_from_slice(b"MSB ");
        m60.region(0x200, 0x800, crate::msb::REGION_MOUNT_JUMP, 2, [128.0, -1.0, 128.0], 7.0, 55.0);
        m60.list("POINT_PARAM_ST", &[0x200]);
        s.game.set_msbs(&[("m60_42_36_00", m60.base())]);
        s.frames(70);
        assert_eq!(crate::testing::winds().last().map(|w| w.len()), Some(1));
        s.f9();
        s.frames(30);
        assert!(s.saw("FLIGHT ENDED (landed)"));
        assert_eq!(crate::testing::winds().last(), Some(&Vec::new()), "no wind left in libfpv");
    }

    #[test]
    fn a_drone_sitting_on_the_ground_has_the_character_standing_under_it() {
        let mut s = InGame::launched("parked");
        s.fly(Vec3::new(0.0, 3.0, 0.0), 1.0);
        s.fly(Vec3::new(25.0, 0.0, 0.0), 1.0);
        assert!(!s.m.flight.as_ref().unwrap().parked);
        // Down onto the floor (y 0), and still there.
        let at = s.drone_at();
        drone(|f| f.position = [at.x, world::to_fpv(Vec3::ZERO).y + 0.1, at.z]);
        s.frames(45);
        assert!(s.saw("parked: the drone sits on"), "{:?}", &s.log[s.log.len() - 5..]);
        let f = s.m.flight.as_ref().unwrap();
        assert!(f.parked && f.hittable, "hits still reach it there");
        assert!(s.feet().y.abs() < 0.1, "on its feet under the drone: {:?}", s.feet());
        // Off again: carried.
        s.fly(Vec3::new(0.0, 4.0, 0.0), 1.0);
        assert!(s.saw("parked: the drone is off the ground again") && !s.m.flight.as_ref().unwrap().parked);
    }

    #[test]
    fn hits_on_the_stand_in_break_props_by_the_hp_they_take() {
        assert_eq!(hit_damage(0, 1000), None);
        assert_eq!(hit_damage(9, 1000), None, "under 1 %: poison, rot");
        assert_eq!(hit_damage(10, 1000), Some(0.25), "a graze");
        assert_eq!(hit_damage(125, 1000), Some(0.5));
        assert_eq!(hit_damage(250, 1000), Some(1.0), "a quarter of the HP breaks every prop");
        assert_eq!(hit_damage(900, 1000), Some(1.0));
    }

    #[test]
    fn hp_lost_on_a_touchdown_or_by_poison_breaks_nothing_but_is_put_back() {
        let mut s = InGame::launched("hp-poison");
        let data = game::deref_owned(&modules().data).unwrap();
        data.max_hp = 1000;
        data.hp = 1000;
        s.m.flight.as_mut().unwrap().hp_base = Some(1000);
        let _ = damage();
        data.hp = 995;
        s.frame();
        assert_eq!(data.hp, 1000);
        assert!(damage().is_empty() && s.saw("not a hit on the drone"));
    }

    fn stand_in_launch(test: &str, features: u32) -> InGame {
        let mut s = in_game(test);
        crate::testing::set_pilot(features, STAND_IN_DISTANCE, STAND_IN_RETURN);
        s.f9();
        s.frames(5);
        assert!(s.flying());
        s
    }

    #[test]
    fn with_the_stand_in_the_character_stays_home_near_the_drone_and_stands_in_far() {
        let mut s = stand_in_launch("stand-in-distance", fpv::FPV_PILOT_STAND_IN | fpv::FPV_PILOT_POSE);
        let home = s.feet();
        assert!(s.saw("stand-in: the drone within 20 m; the character stays itself at the launch spot"));
        let f = s.m.flight.as_ref().unwrap();
        assert!(f.goggles_home() && f.pilot_on() && !f.pilot_view());
        assert!(player().chr_ins.chr_flags1c5.enable_render(), "drawn: itself");
        assert!(!player().chr_ins.debug_flags.disabled_hit(), "the game's damage: itself");
        // The pilot (RC and video links, GPS home) is at its eyes.
        let gps = gps_homes();
        assert!(gps.last().unwrap().unwrap().abs_diff_eq(world::to_fpv(home) + UP * PILOT_EYE, 0.01), "{gps:?}");
        // Out past 20 m: the stand-in.
        s.fly(Vec3::new(15.0, 0.0, 0.0), 2.0);
        assert!(s.saw("stand-in: started (the distance"));
        assert!(s.m.flight.as_ref().unwrap().standing_in());
        assert!((s.feet() - world::to_havok(s.drone_at())).length() < 3.0, "carried: {:?}", s.feet());
        assert!(!player().chr_ins.chr_flags1c5.enable_render());
        // The pilot stays at the launch spot.
        assert!(gps_homes().last().unwrap().unwrap().abs_diff_eq(world::to_fpv(home) + UP * PILOT_EYE, 0.01));
        // Back within 10 m: itself at the launch spot again.
        s.fly(Vec3::new(-15.0, 0.0, 0.0), 1.8);
        s.frames(5);
        assert!(s.saw("stand-in: ended (the drone within 20 m"), "{:?}", &s.log[s.log.len() - 8..]);
        assert!(s.saw("stand-in: the character is itself at the launch spot"));
        assert!((s.feet() - home).length() < 0.3, "{:?} vs {home:?}", s.feet());
        assert!(player().chr_ins.chr_flags1c5.enable_render());
        // Y: it is home already.
        REQ_END_FLIGHT.store(true, Ordering::Relaxed);
        s.frame();
        assert!(s.saw("FLIGHT ENDED (returned)") && !s.flying());
        assert_eq!(gps_homes().last(), Some(&None), "Betaflight's home again");
    }

    #[test]
    fn y_while_the_character_goes_back_to_the_launch_spot_is_a_return() {
        let mut s = stand_in_launch("stand-in-y-home", fpv::FPV_PILOT_STAND_IN | fpv::FPV_PILOT_POSE);
        s.fly(Vec3::new(15.0, 0.0, 0.0), 2.0);
        assert!(s.m.flight.as_ref().unwrap().standing_in());
        // Back near; the launch spot's ground gone: the character waits to go home.
        s.world(&[]);
        s.fly(Vec3::new(-15.0, 0.0, 0.0), 1.8);
        s.frames(3);
        let f = s.m.flight.as_ref().unwrap();
        assert!(s.saw("stand-in: ended") && f.goggles_home() && !f.pilot_on(), "{:?}", &s.log[s.log.len().saturating_sub(6)..]);
        REQ_END_FLIGHT.store(true, Ordering::Relaxed);
        s.frame();
        assert!(s.saw("stand-in: started (Y"), "{:?}", &s.log[s.log.len().saturating_sub(6)..]);
        assert!(s.m.flight.as_ref().unwrap().returning.is_some(), "Y's return");
        // Another Y while returning: nothing more.
        REQ_END_FLIGHT.store(true, Ordering::Relaxed);
        REQ_PILOT_VIEW.store(true, Ordering::Relaxed);
        REQ_NEXT_VIEW.store(true, Ordering::Relaxed);
        let view = s.m.view;
        s.frame();
        assert!(s.m.flight.as_ref().unwrap().returning.is_some() && s.m.view == view);
    }

    #[test]
    fn flown_by_radio_the_character_at_home_takes_the_piloting_pose_if_the_player_wants_it() {
        let mut s = stand_in_launch("radio-pose", fpv::FPV_PILOT_STAND_IN | fpv::FPV_PILOT_POSE);
        s.frames(5);
        assert!(!s.saw("the character's pose Off -> Playing"), "not without the radio");
        drone(|f| f.flags |= fpv::FPV_DRONE_RADIO_ACTIVE);
        s.frames(3);
        assert!(s.saw("pilot: the character's pose Off -> Playing"), "{:?}", &s.log[s.log.len().saturating_sub(5)..]);
        // The pose turned off in F8 > Fly > Pilot: let go.
        crate::testing::set_pilot(fpv::FPV_PILOT_STAND_IN, STAND_IN_DISTANCE, STAND_IN_RETURN);
        s.frames(3);
        assert!(s.saw("the character's pose Playing") && s.saw("-> Off"), "{:?}", &s.log[s.log.len().saturating_sub(5)..]);
        drone(|f| f.flags &= !fpv::FPV_DRONE_RADIO_ACTIVE);
    }

    #[test]
    fn with_the_stand_in_off_the_character_stays_home_all_flight() {
        let mut s = stand_in_launch("stand-in-off", fpv::FPV_PILOT_POSE);
        let home = s.feet();
        assert!(s.saw("stand-in: the stand-in is off (F8 > Fly > Pilot)"));
        s.fly(Vec3::new(40.0, 5.0, 0.0), 3.0);
        assert!(!s.saw("stand-in: started"));
        assert!(s.m.flight.as_ref().unwrap().goggles_home());
        assert!((s.feet() - home).length() < 0.3);
        // F9: the character lands at the drone, as from the stand-in.
        s.f9();
        s.frames(30);
        assert!(s.saw("stand-in: started (F9") && s.saw("END requested"));
    }

    #[test]
    fn f_with_the_character_at_home_is_the_pilot_view_at_once() {
        let mut s = stand_in_launch("stand-in-f", fpv::FPV_PILOT_STAND_IN | fpv::FPV_PILOT_POSE);
        REQ_PILOT_VIEW.store(true, Ordering::Relaxed);
        s.frame();
        assert!(s.saw("F: goggles off at the launch spot"));
        assert!(s.m.flight.as_ref().unwrap().pilot_view() && PILOT_VIEW.load(Ordering::Relaxed));
        // F again: the drone is near, the character stays itself there.
        REQ_PILOT_VIEW.store(true, Ordering::Relaxed);
        s.frame();
        assert!(s.saw("F: back to the drone") && s.saw("the character stays itself there"));
        assert!(s.m.flight.as_ref().unwrap().goggles_home());
    }

    #[test]
    fn a_character_gone_while_it_stood_in_is_put_right_when_it_is_back() {
        let mut s = InGame::launched("player-gone");
        s.fly(Vec3::new(0.0, 3.0, 0.0), 1.0);
        let slot = &mut game::world_chr_man().unwrap().main_player as *mut _ as *mut usize;
        let main = unsafe { *slot };
        let chr = &mut player().chr_ins;
        assert!(!chr.chr_flags1c5.enable_render() && chr.debug_flags.disabled_movement(), "carried, hidden");
        unsafe { *slot = 0 };
        s.frames(90);
        assert!(s.saw("FLIGHT ENDED (the player is gone)") && !s.flying());
        assert!(!s.saw("the player is back"));
        unsafe { *slot = main };
        s.frame();
        assert!(s.saw("the player is back: the character as before the flight"));
        let chr = &mut player().chr_ins;
        assert!(chr.chr_flags1c5.enable_render() && !chr.debug_flags.disabled_movement() && !chr.debug_flags.disabled_hit());
        assert!(!chr.chr_flags1c4.no_gravity() && !game::physics(chr).unwrap().gravity_disabled);
        s.log.clear();
        s.frame();
        assert!(!s.saw("the player is back"), "once");
    }

    #[test]
    fn a_flight_ends_when_the_player_leaves_the_game_not_for_a_moment_without_them() {
        let mut s = in_the_pilot_view("player-left");
        let w = game::world_chr_man().unwrap();
        let slot = &mut w.main_player as *mut _ as *mut usize;
        let main = unsafe { *slot };
        // Gone for a few frames: the flight goes on.
        unsafe { *slot = 0 };
        s.frames(10);
        unsafe { *slot = main };
        s.frames(5);
        assert!(s.flying(), "{:?}", &s.log[s.log.len().saturating_sub(5)..]);
        // To the title screen: the drone goes, and saves are the game's again.
        s.game.singleton::<eldenring::cs::GameMan>();
        unsafe { *slot = 0 };
        s.frames(180);
        assert!(!s.flying() && !FLYING.load(Ordering::Relaxed), "still flying at the title screen");
        assert!(s.saw("FLIGHT ENDED (the player is gone)"));
        let gm = crate::game::instance::<eldenring::cs::GameMan>().unwrap();
        assert!(!gm.save_requested, "no save without a character");
    }

    /// One of the game's pieces, taken away for a while.
    #[derive(Debug, Clone, Copy)]
    enum Piece {
        Player,
        Physics,
        Data,
        Ctrl,
        Fall,
        Ride,
        Modules,
        Settings,
        Camera,
    }

    /// The pointer to `p` (its address in the game's object).
    fn piece(p: Piece) -> *mut usize {
        fn at<T>(f: &mut T) -> *mut usize {
            f as *mut T as *mut usize
        }
        match p {
            Piece::Player => at(&mut game::world_chr_man().unwrap().main_player),
            Piece::Physics => at(&mut modules().physics),
            Piece::Data => at(&mut modules().data),
            Piece::Ctrl => at(&mut player().chr_ins.chr_ctrl),
            Piece::Fall => at(&mut modules().fall),
            Piece::Ride => at(&mut modules().ride),
            Piece::Modules => at(&mut player().chr_ins.modules),
            Piece::Settings => at(&mut game::game_data_man().unwrap().game_settings),
            Piece::Camera => at(&mut game::camera().unwrap().pers_cam_1),
        }
    }

    #[test]
    fn a_piece_of_the_game_gone_at_any_point_of_a_flight_breaks_nothing() {
        // What the player does while it is gone.
        let keys: [Option<&std::sync::atomic::AtomicBool>; 5] = [None, Some(&REQ_TOGGLE_FLIGHT), Some(&REQ_END_FLIGHT), Some(&REQ_PILOT_VIEW), Some(&REQ_NEXT_VIEW)];
        for p in PIECES {
            for (k, key) in keys.iter().enumerate() {
                for home in [false, true] {
                    let name = format!("gone-{p:?}-{k}-{home}");
                    let mut s = if home { stand_in_launch(&name, fpv::FPV_PILOT_STAND_IN | fpv::FPV_PILOT_POSE) } else { InGame::launched(&name) };
                    s.fly(Vec3::new(0.0, 2.0, 2.0), 0.5);
                    let at = piece(p);
                    let was = unsafe { *at };
                    unsafe { *at = 0 };
                    if let Some(r) = key {
                        r.store(true, Ordering::Relaxed);
                    }
                    s.frames(30);
                    unsafe { *at = was };
                    s.frames(5);
                    ends_well(&mut s, &name);
                }
            }
        }
    }

    #[test]
    fn libfpv_starts_once_with_the_mods_defaults_or_reports_why_not() {
        unsafe extern "C" fn one_preset() -> u32 {
            1
        }
        unsafe extern "C" fn preset_name(_i: u32) -> *const c_char {
            c"5inch".as_ptr()
        }
        unsafe extern "C" fn init_fails(_c: *const fpv::fpv_global_config) -> fpv::fpv_result {
            -2
        }
        let s = in_game("init-fpv");
        let mut api = unsafe { std::ptr::read(sim_api()) };
        api.fpv_preset_count = one_preset;
        api.fpv_preset_name = preset_name;
        let api: &'static Api = Box::leak(Box::new(api));
        let dir = temp_dir("init-fpv-twice");
        crate::log::take_lines();
        for _ in 0..2 {
            let mut m = Mod::new(dir.clone(), Some(api));
            m.init_fpv();
            assert!(m.fpv_ready);
        }
        let log = crate::log::take_lines();
        assert_eq!(log.iter().filter(|l| l.starts_with("first run:")).count(), 1, "the defaults once: {log:#?}");
        assert!(log.iter().any(|l| l == "presets: 5inch"));
        let mut failing = unsafe { std::ptr::read(sim_api()) };
        failing.fpv_global_init = init_fails;
        let mut m = Mod::new(dir, Some(Box::leak(Box::new(failing))));
        m.init_fpv();
        assert!(m.fpv_failed && !m.fpv_ready && shared::with(|s| !s.fpv_ready).unwrap());
        assert!(crate::log::take_lines().iter().any(|l| l.starts_with("fpv_global_init failed")));
        let mut none = Mod::new(temp_dir("init-fpv-none"), None);
        none.init_fpv();
        assert!(none.fpv_failed);
        drop(s);
    }

    #[test]
    fn a_failed_drone_creation_refuses_the_launch() {
        unsafe extern "C" fn fail(_d: *const fpv::fpv_drone_desc, _out: *mut *mut fpv::fpv_drone) -> fpv::fpv_result {
            -3
        }
        let mut s = in_game("create-fails");
        // Function pointers only: a copy.
        let mut api = unsafe { std::ptr::read(s.m.api.unwrap()) };
        api.fpv_drone_create = fail;
        s.m.api = Some(Box::leak(Box::new(api)));
        s.f9();
        assert!(s.saw("launch refused: fpv_drone_create") && !s.flying());
    }

    #[test]
    fn the_overlay_button_launches_and_c_cycles_the_views() {
        let mut s = in_game("overlay");
        crate::testing::overlay_action(ACTION_TOGGLE_FLIGHT);
        s.frames(3);
        assert!(s.flying());
        for want in ["view: chase", "view: line of sight", "view: FPV"] {
            REQ_NEXT_VIEW.store(true, Ordering::Relaxed);
            s.frame();
            assert!(s.saw(want), "{want}");
        }
        REQ_NEXT_VIEW.store(true, Ordering::Relaxed);
        s.frames(130);
        assert!(s.saw("view 1: camera written at"));
    }

    #[test]
    fn the_world_shift_moves_the_flight_with_it() {
        let mut s = InGame::launched("shift");
        s.fly(Vec3::new(0.0, 2.0, 4.0), 1.0);
        let before = s.drone_at();
        s.shift = Some(Vec3::new(-64.0, 0.0, 32.0));
        s.frame();
        assert!(s.saw("world shift by"));
        assert_eq!(world::offset(), Vec3::new(64.0, 0.0, -32.0));
        let f = s.m.flight.as_ref().unwrap();
        assert!((world::to_fpv(f.drone_havok) - before).length() < 0.1, "the drone stays put in libfpv's frame");
        // Landing under the drone: on the shifted floor.
        s.f9();
        s.frames(25);
        assert!(s.saw("FLIGHT ENDED (landed)"));
        assert!((s.feet() - Vec3::new(before.x - 64.0, 0.05, before.z + 32.0)).length() < 0.5, "{:?}", s.feet());
        world::reset();
    }

    #[test]
    fn a_world_shift_moves_a_landings_and_a_returns_targets_and_the_pilots_spot() {
        let d = Vec3::new(-64.0, 0.0, 32.0);
        // Landing (F9): its target moves with the world.
        let mut s = InGame::launched("shift-landing");
        s.fly(Vec3::new(0.0, 2.0, 4.0), 1.0);
        s.f9();
        let target = s.m.flight.as_ref().unwrap().landing.as_ref().expect("landing").target;
        s.shift = Some(d);
        s.frame();
        assert_eq!(s.m.flight.as_ref().unwrap().landing.as_ref().unwrap().target, target + d);
        s.frames(25);
        assert!(s.saw("FLIGHT ENDED (landed)"));
        world::reset();
        drop(s);
        // Return (Y): where it lands if the launch spot never loads.
        let mut s = InGame::launched("shift-return");
        s.fly(Vec3::new(10.0, 2.0, 10.0), 2.0);
        REQ_END_FLIGHT.store(true, Ordering::Relaxed);
        s.frame();
        let fallback = s.m.flight.as_ref().unwrap().returning.as_ref().unwrap().fallback.expect("a fallback").0;
        s.shift = Some(d);
        s.frame();
        assert_eq!(s.m.flight.as_ref().unwrap().returning.as_ref().unwrap().fallback.unwrap().0, fallback + d);
        world::reset();
        drop(s);
        // The pilot view: where the character was put.
        let mut s = in_the_pilot_view("shift-pilot");
        let put_at = s.m.flight.as_ref().unwrap().pilot.as_ref().unwrap().put_at;
        s.shift = Some(d);
        s.frame();
        assert_eq!(s.m.flight.as_ref().unwrap().pilot.as_ref().unwrap().put_at, put_at + d);
        world::reset();
    }

    #[test]
    fn y_flies_back_and_lands_at_the_launch_spot() {
        let mut s = InGame::launched("return");
        s.fly(Vec3::new(10.0, 2.0, 10.0), 2.0);
        REQ_END_FLIGHT.store(true, Ordering::Relaxed);
        s.frame();
        assert!(s.saw("Y: back to the launch spot"));
        s.fly(Vec3::new(5.0, 0.0, 0.0), 0.5);
        s.frames(30);
        assert!(s.saw("FLIGHT ENDED (returned)"), "{:?}", &s.log[s.log.len().saturating_sub(8)..]);
        assert!(s.feet().length() < 0.2, "back at the launch spot: {:?}", s.feet());
    }

    #[test]
    fn a_long_y_holds_the_far_plane_short_while_the_game_catches_up() {
        let mut s = InGame::launched("cam-guard");
        game::render_cam().unwrap().far_plane = 10000.0;
        s.fly(Vec3::new(100.0, 0.0, 0.0), 4.0);
        assert!(!s.saw("camera: a"), "flying is no jump");
        REQ_END_FLIGHT.store(true, Ordering::Relaxed);
        s.frame();
        assert!(s.saw("Y: back to the launch spot"));
        // The camera is at the launch spot with libfpv's next frame.
        s.frame();
        assert!(s.saw("camera: a 40"), "{:?}", &s.log[s.log.len().saturating_sub(6)..]);
        assert_eq!(game::render_cam().unwrap().far_plane, CAM_GUARD_FAR);
        for _ in 0..300 {
            if s.saw("FLIGHT ENDED") {
                break;
            }
            s.frame();
            assert_eq!(game::render_cam().unwrap().far_plane, CAM_GUARD_FAR, "held while the return waits");
        }
        assert!(s.saw("FLIGHT ENDED (returned)"), "{:?}", &s.log[s.log.len().saturating_sub(6)..]);
        assert_eq!(game::render_cam().unwrap().far_plane, CAM_GUARD_FAR, "held a moment past the landing");
        s.frames(60);
        assert!(s.saw("the far plane back at 10000 m"));
        assert_eq!(game::render_cam().unwrap().far_plane, 10000.0);
    }

    #[test]
    fn a_character_the_game_moves_in_a_flight_is_reported_and_carried_on() {
        let mut s = InGame::launched("char-moved");
        s.fly(Vec3::new(0.0, 2.0, 0.0), 1.0);
        let ph = game::physics(&player().chr_ins).unwrap();
        ph.position = game::to_hv(hv(&ph.position) + Vec3::new(30.0, 0.0, 0.0));
        s.frame();
        assert!(s.saw("the game moved the character from"), "{:?}", &s.log[s.log.len().saturating_sub(5)..]);
        s.frames(2);
        assert!((s.feet() - world::to_havok(s.drone_at())).length() < 5.0, "carried with the drone again: {:?}", s.feet());
    }

    #[test]
    fn a_world_shift_is_no_jump_of_the_camera() {
        let mut s = InGame::launched("cam-shift");
        game::render_cam().unwrap().far_plane = 10000.0;
        s.shift = Some(Vec3::new(-1024.0, 0.0, 2048.0));
        s.frames(3);
        assert!(s.saw("world shift by"));
        assert!(!s.saw("camera: a"));
        assert_eq!(game::render_cam().unwrap().far_plane, 10000.0);
        world::reset();
    }

    #[test]
    fn the_camera_guard_holds_after_a_jump_in_a_flight_only() {
        let _g = globals();
        let mut g = CamGuard::default();
        let at = |x: f32| Vec3::new(x, 0.0, 0.0);
        // Moves and jumps outside a flight: nothing.
        assert_eq!(g.step(at(0.0), 9000.0, false, false, 0.0), None);
        assert_eq!(g.step(at(3000.0), 9000.0, false, false, 0.1), None);
        assert_eq!(g.step(at(3200.0), 9000.0, true, false, 0.2), None, "200 m: no jump");
        // A jump in a flight: held at least CAM_GUARD_FRAMES frames and
        // CAM_GUARD_SECS, then given back once.
        assert_eq!(g.step(at(0.0), 9000.0, true, false, 1.0), Some(CAM_GUARD_FAR));
        for k in 1..CAM_GUARD_FRAMES {
            assert_eq!(g.step(at(0.0), CAM_GUARD_FAR, true, false, 1.0 + k as f64), Some(CAM_GUARD_FAR), "frame {k}");
        }
        assert_eq!(g.step(at(0.0), CAM_GUARD_FAR, true, false, 50.0), Some(9000.0));
        assert_eq!(g.step(at(0.0), 9000.0, true, false, 50.1), None);
        // A second jump during a hold keeps the far plane from before it.
        g.step(at(1000.0), 9000.0, true, false, 60.0);
        g.step(at(0.0), CAM_GUARD_FAR, true, false, 60.1);
        let mut t = 60.1;
        let mut last = None;
        while t < 80.0 {
            t += 0.5;
            last = g.step(at(0.0), CAM_GUARD_FAR, true, false, t);
            if last != Some(CAM_GUARD_FAR) {
                break;
            }
        }
        assert_eq!(last, Some(9000.0));
    }

    #[test]
    fn the_camera_guard_holds_while_a_return_waits() {
        let _g = globals();
        let mut g = CamGuard::default();
        g.step(Vec3::ZERO, 9000.0, true, true, 0.0);
        g.step(Vec3::new(0.0, 0.0, 3000.0), 9000.0, true, true, 0.0);
        let mut t = 0.0;
        for _ in 0..600 {
            t += 1.0 / 60.0;
            assert_eq!(g.step(Vec3::new(0.0, 0.0, 3000.0), CAM_GUARD_FAR, true, true, t), Some(CAM_GUARD_FAR));
        }
        // Landed: CAM_GUARD_SECS more.
        let landed = t;
        loop {
            t += 1.0 / 60.0;
            let r = g.step(Vec3::new(0.0, 0.0, 3000.0), CAM_GUARD_FAR, false, false, t);
            if r != Some(CAM_GUARD_FAR) {
                assert_eq!(r, Some(9000.0));
                break;
            }
        }
        assert!((t - landed - CAM_GUARD_SECS).abs() < 0.05, "{t} {landed}");
    }

    #[test]
    fn y_lands_where_the_drone_was_when_the_launch_spot_never_loads() {
        let mut s = InGame::launched("return-fallback");
        s.m.flight.as_mut().unwrap().home_block = Some(BlockId::from_parts(60, 42, 36, 0));
        s.fly(Vec3::new(30.0, 0.0, 0.0), 1.0);
        let away = s.drone_at();
        REQ_END_FLIGHT.store(true, Ordering::Relaxed);
        // The character's collision is never the launch spot's map.
        s.game.set_hit(0x0A00_0000_0000_0001);
        s.frames(60 * 31);
        assert!(s.saw("Y: waiting") && s.saw("didn't load"), "{:?}", &s.log[s.log.len().saturating_sub(5)..]);
        assert!(s.saw("FLIGHT ENDED (returned)"));
        assert!((s.feet() - Vec3::new(away.x, 0.05, away.z)).length() < 0.5, "{:?} vs {away:?}", s.feet());
    }

    /// Launched, flown away, then F: the character at the launch spot and
    /// the player's (past the frames it is held there).
    fn in_the_pilot_view(test: &str) -> InGame {
        let mut s = InGame::launched(test);
        s.fly(Vec3::new(10.0, 2.0, 10.0), 2.0);
        REQ_PILOT_VIEW.store(true, Ordering::Relaxed);
        for _ in 0..120 {
            s.frame();
            if s.saw("view: pilot (F)") {
                break;
            }
        }
        assert!(s.saw("F: goggles off") && s.saw("view: pilot (F)"), "{:?}", &s.log[s.log.len().saturating_sub(8)..]);
        s.frames(PILOT_HOLD_FRAMES as usize + 2);
        s
    }

    /// The character steps to `at` (Havok), as if it walked there.
    fn step_to(s: &mut InGame, at: Vec3) {
        game::physics(&player().chr_ins).unwrap().position = game::to_hv(at);
        s.frames(2);
    }

    #[test]
    fn f_takes_the_goggles_off_the_character_is_the_players_at_home_and_the_drone_flies_on() {
        let mut s = in_the_pilot_view("pilot-view");
        assert!(s.feet().length() < 0.2, "at the launch spot: {:?}", s.feet());
        assert!(PILOT_VIEW.load(Ordering::Relaxed) && FLYING.load(Ordering::Relaxed));
        assert!(views().contains(&fpv::FPV_VIEW_PILOT));
        assert!(player().chr_ins.chr_flags1c5.enable_render());
        assert!(!shared::at_the_drone(), "the game's keyboard, mouse and pads work");
        assert!(!dbg_flags().unwrap().player_no_dead, "the character can die on foot");
        // The radio still flies the drone; the character stays.
        let before = s.drone_at();
        s.fly(Vec3::new(0.0, 0.0, 5.0), 1.0);
        assert!((s.drone_at() - before).z > 3.0, "{before:?} -> {:?}", s.drone_at());
        assert!(s.feet().length() < 0.2, "not carried: {:?}", s.feet());
        // Heard from the game's camera, every frame; the renderer draws the
        // game's view (no lens, no OSD) with the drone model.
        let _ = listeners();
        s.frames(3);
        let cam = world::to_fpv(cam_axes(game::render_cam().unwrap()).3);
        let heard = listeners();
        assert!(heard.len() >= 3 && heard.iter().all(|l| l.is_some_and(|(p, _)| Vec3::from_array(p).abs_diff_eq(cam, 1e-3))), "{heard:?}");
        assert_eq!(shared::with(|s| (s.view, s.lens, s.scene3d.is_some())).unwrap(), (3, false, true));
        // C does nothing here.
        REQ_NEXT_VIEW.store(true, Ordering::Relaxed);
        s.frame();
        assert_eq!(s.m.view, 0);
        assert!(!s.saw("view: chase"));
    }

    #[test]
    fn f_on_torrent_in_the_pilot_view_dismounts_first_then_goes_back_to_the_drone() {
        let mut s = in_the_pilot_view("pilot-torrent");
        let ride = game::deref_owned(&modules().ride).unwrap();
        ride.is_mounted = true;
        REQ_PILOT_VIEW.store(true, Ordering::Relaxed);
        s.frame();
        assert!(s.saw("F on Torrent: requesting a dismount") && s.m.flight.as_ref().unwrap().pilot_view());
        // F again before it is off: the same request.
        let until = s.m.dismount_until;
        REQ_PILOT_VIEW.store(true, Ordering::Relaxed);
        s.frames(10);
        assert!(until.is_some() && s.m.dismount_until == until);
        assert_eq!(s.log.iter().filter(|l| l.contains("requesting a dismount")).count(), 1);
        ride.is_mounted = false;
        s.frame();
        assert!(s.saw("dismounted: back to the drone") && s.saw("F: back to the drone"));
        assert!(!s.m.flight.as_ref().unwrap().pilot_view());
    }

    #[test]
    fn a_flight_ended_while_getting_off_torrent_launches_no_other_one() {
        let mut s = in_the_pilot_view("pilot-torrent-end");
        let ride = game::deref_owned(&modules().ride).unwrap();
        ride.is_mounted = true;
        REQ_PILOT_VIEW.store(true, Ordering::Relaxed);
        s.frame();
        assert!(s.saw("F on Torrent: requesting a dismount"));
        // Y before the character is off: the flight is over.
        REQ_END_FLIGHT.store(true, Ordering::Relaxed);
        s.frame();
        assert!(s.saw("FLIGHT ENDED (ended in the pilot view (Y))") && !s.flying());
        ride.is_mounted = false;
        s.frames(5);
        assert!(!s.flying() && !s.saw("dismounted: launching"), "{:?}", &s.log[s.log.len().saturating_sub(5)..]);
    }

    #[test]
    fn a_launch_after_the_dismount_can_still_be_refused() {
        let mut s = in_game("torrent-dead");
        let ride = game::deref_owned(&modules().ride).unwrap();
        ride.is_mounted = true;
        s.f9();
        s.frames(5);
        // Off Torrent, but dead by then.
        ride.is_mounted = false;
        game::deref_owned(&modules().data).unwrap().hp = 0;
        s.frame();
        assert!(s.saw("dismounted: launching") && s.saw("launch refused: the character is dead") && !s.flying());
        // On Torrent with no dismount asked for (a scripted launch): refused.
        game::deref_owned(&modules().data).unwrap().hp = 500;
        ride.is_mounted = true;
        let api = s.m.api.unwrap();
        assert_eq!(s.m.launch(api, true).err().as_deref(), Some("still on Torrent"));
    }

    #[test]
    fn f_again_goes_back_to_the_drone_from_where_the_character_stands() {
        let mut s = in_the_pilot_view("pilot-back");
        step_to(&mut s, Vec3::new(6.0, 0.05, 0.0));
        let _ = views();
        REQ_PILOT_VIEW.store(true, Ordering::Relaxed);
        s.frame();
        assert!(s.saw("F: back to the drone"));
        assert!(!PILOT_VIEW.load(Ordering::Relaxed));
        let f = s.m.flight.as_ref().unwrap();
        assert!(f.pilot.is_none());
        assert!((f.home - world::to_fpv(Vec3::new(6.0, 0.05, 0.0))).length() < 0.2, "the new launch spot: {:?}", f.home);
        assert_eq!(views(), vec![fpv::FPV_VIEW_FPV]);
        s.frames(5);
        assert!(shared::at_the_drone());
        assert!((s.feet() - world::to_havok(s.drone_at())).length() < 3.0, "carried with the drone again: {:?}", s.feet());
        // Y now returns to the new launch spot.
        REQ_END_FLIGHT.store(true, Ordering::Relaxed);
        s.frames(60);
        assert!(s.saw("FLIGHT ENDED (returned)"));
        assert!((s.feet() - Vec3::new(6.0, 0.05, 0.0)).length() < 0.3, "{:?}", s.feet());
    }

    #[test]
    fn f9_in_the_pilot_view_goes_back_to_the_drone_too() {
        let mut s = in_the_pilot_view("pilot-f9");
        s.f9();
        assert!(s.saw("F: back to the drone") && s.flying() && !PILOT_VIEW.load(Ordering::Relaxed));
        assert!(!s.saw("END requested"));
    }

    #[test]
    fn y_in_the_pilot_view_ends_the_flight_where_the_character_is() {
        let mut s = in_the_pilot_view("pilot-y");
        step_to(&mut s, Vec3::new(4.0, 0.05, 4.0));
        REQ_END_FLIGHT.store(true, Ordering::Relaxed);
        s.frame();
        assert!(s.saw("FLIGHT ENDED (ended in the pilot view (Y))"), "{:?}", &s.log[s.log.len().saturating_sub(5)..]);
        assert!(!s.flying() && !PILOT_VIEW.load(Ordering::Relaxed) && !FLYING.load(Ordering::Relaxed));
        assert!((s.feet() - Vec3::new(4.0, 0.05, 4.0)).length() < 0.2, "{:?}", s.feet());
        assert!(!s.saw("Y: back to the launch spot"));
        assert_eq!(s.log.iter().filter(|l| l.starts_with("HUD option restored")).count(), s.log.iter().filter(|l| l.contains("-> Off for the flight")).count(), "the HUD restored once for each time it was hidden");
    }

    #[test]
    fn a_warp_in_the_pilot_view_ends_the_flight() {
        let mut s = in_the_pilot_view("pilot-warp");
        game::physics(&player().chr_ins).unwrap().position = game::to_hv(Vec3::new(300.0, 0.05, 0.0));
        s.frame();
        assert!(s.saw("FLIGHT ENDED (the character travelled in the pilot view)"));
        assert!(!s.flying());
    }

    #[test]
    fn the_drone_left_over_ground_that_unloads_goes_back_onto_the_last_ground() {
        let mut s = in_the_pilot_view("pilot-fall");
        s.world(&[]);
        s.fly(Vec3::new(0.0, -20.0, 0.0), 2.0);
        assert!(s.saw("pilot view: the drone fell through ground that isn't loaded"));
        assert!(s.drone_at().y > -LEFT_DRONE_FALL - 1.0, "{:?}", s.drone_at());
    }

    #[test]
    fn f_goes_back_to_the_drone_when_the_launch_spot_never_loads() {
        let mut s = InGame::launched("pilot-never");
        s.m.flight.as_mut().unwrap().home_block = Some(BlockId::from_parts(60, 42, 36, 0));
        s.fly(Vec3::new(30.0, 0.0, 0.0), 1.0);
        REQ_PILOT_VIEW.store(true, Ordering::Relaxed);
        s.game.set_hit(0x0A00_0000_0000_0001);
        s.frames(60 * 31);
        assert!(s.saw("F: waiting") && s.saw("F: the launch spot didn't load"), "{:?}", &s.log[s.log.len().saturating_sub(5)..]);
        assert!(s.flying() && s.m.flight.as_ref().unwrap().pilot.is_none() && !PILOT_VIEW.load(Ordering::Relaxed));
    }

    #[test]
    fn the_overlays_button_says_what_f9_does() {
        assert_eq!(action_label(false, false, false), "Launch the drone (F9)");
        assert!(action_label(true, false, false).starts_with("End the flight here") && action_label(true, false, false).contains("F: goggles off"));
        assert!(action_label(true, true, false).starts_with("Back to the drone"));
        assert_eq!([false, true].map(|pilot_view| action_label(true, pilot_view, true)), ["Stop the replay (F9 or Y)"; 2]);
    }

    #[test]
    fn the_camera_is_written_again_when_the_game_moves_it() {
        let mut s = InGame::launched("camera");
        let cam = game::render_cam().unwrap();
        game::set_cam(cam, Vec3::X, Vec3::Y, Vec3::Z, Vec3::new(100.0, 100.0, 100.0));
        s.m.task_after_camera();
        assert!(crate::log::take_lines().iter().any(|l| l.contains("CameraStep overwrote the camera")));
        let (_, _, _, p) = cam_axes(game::render_cam().unwrap());
        assert!(p.length() < 50.0, "written back: {p:?}");
        // Every frame, and said five times a session.
        for _ in 0..9 {
            game::set_cam(cam, Vec3::X, Vec3::Y, Vec3::Z, Vec3::new(100.0, 100.0, 100.0));
            s.m.task_after_camera();
            assert_eq!(cam_axes(game::render_cam().unwrap()).3, p);
        }
        assert_eq!(crate::log::take_lines().iter().filter(|l| l.contains("CameraStep overwrote the camera")).count(), 4);
    }

    #[test]
    fn an_interrupted_flight_is_put_right_at_the_next_start() {
        let _g = globals();
        let dir = temp_dir("marker");
        let saved = Saved {
            gravity_multiplier: 1.0,
            gravity_disabled: false,
            no_gravity: false,
            disabled_hit: false,
            disabled_movement: false,
            disabled_secondary: false,
            disable_map_collision: false,
            disable_capsule: false,
            hud_type: Some(2),
            camera_mask: None,
            player_no_dead: Some(false),
        };
        write_flight_marker(&dir, &saved);
        let _game = FakeGame::in_game(Vec3::ZERO, 500);
        dbg_flags().unwrap().player_no_dead = true;
        crate::log::take_lines();
        recover_interrupted_flight(&dir);
        let gdm = game::game_data_man().unwrap();
        let settings = game::deref_owned(&gdm.game_settings).unwrap();
        assert_eq!(unsafe { *(&settings.hud_type as *const HudType as *const u8) }, 2, "HUD: Auto");
        assert!(!dbg_flags().unwrap().player_no_dead);
        assert!(crate::log::take_lines().iter().any(|l| l.contains("an interrupted flight was found")));
        assert!(!flight_marker(&dir).exists());
        recover_interrupted_flight(&dir);
        assert!(crate::log::take_lines().is_empty(), "no marker: nothing to do");
    }

    #[test]
    fn the_tunnel_guard_puts_the_drone_back_out_of_a_wall() {
        let mut s = InGame::launched("tunnel");
        s.fly(Vec3::new(0.0, 3.0, 0.0), 1.0);
        s.world(&[floor(0.0), plane(Vec3::new(0.0, 0.0, 10.0), -Vec3::Z)]);
        // Through the wall at z 10 in one frame.
        let p = s.drone_at();
        drone(|f| f.position = [p.x, p.y, 12.0]);
        s.frame();
        assert!(s.saw("tunnel guard #1"), "{:?}", &s.log[s.log.len().saturating_sub(5)..]);
        assert!(s.drone_at().z < 10.0, "put back: {:?}", s.drone_at());
    }

    #[test]
    fn a_lift_under_way_is_no_surface_the_drone_went_through() {
        use crate::testing::{MeshShape, map_body, set_havok};
        let mut s = InGame::launched("lift");
        let (a, b) = (Vec3::new(-9.0, 0.0, -9.0), Vec3::new(9.0, 0.0, 9.0));
        let m = MeshShape::new(&[[a, Vec3::new(-9.0, 0.0, 9.0), b], [a, b, Vec3::new(9.0, 0.0, -9.0)]]);
        let start = s.drone_at();
        // The plate at `y`, the drone's centre `over` it, for a frame.
        let ride = |s: &mut InGame, y: f32, over: f32, speed: f32| {
            set_havok(&[None, Some(map_body(&m, Vec3::Y * y))]);
            s.world(&[floor(y).on_body(1)]);
            drone(|f| (f.position, f.velocity) = ([start.x, y + over, start.z], [0.0, speed, 0.0]));
            s.frame();
        };
        for _ in 0..60 {
            ride(&mut s, 0.0, 0.05, 0.0);
        }
        assert!(s.m.flight.as_ref().unwrap().parked);
        // Down and up again at 12 m/s; every few frames the plate is drawn
        // over the drone's centre.
        let mut y = 0.0;
        for i in 0..240 {
            let step = if i < 120 { -0.2 } else { 0.2 };
            y += step;
            ride(&mut s, y, if i % 5 == 4 { -0.03 } else { 0.05 }, step * 60.0);
        }
        let f = s.m.flight.as_ref().unwrap();
        assert!(f.tunnels == 0 && f.parked && !s.saw("off the ground again"), "{:#?}", s.log);
        // It stands: through it is through a surface again.
        for _ in 0..60 {
            ride(&mut s, y, 0.05, 0.0);
        }
        drone(|f| f.position[1] = y - 0.5);
        s.frame();
        assert!(s.saw("tunnel guard #1") && s.drone_at().y > y, "{:#?}", s.log);
    }

    #[test]
    fn a_drone_a_lift_swallowed_is_put_back_on_it() {
        use crate::testing::{MeshShape, map_body, set_havok};
        let mut s = InGame::launched("swallowed");
        let (a, b) = (Vec3::new(-9.0, 0.0, -9.0), Vec3::new(9.0, 0.0, 9.0));
        let m = MeshShape::new(&[[a, Vec3::new(-9.0, 0.0, 9.0), b], [a, b, Vec3::new(9.0, 0.0, -9.0)]]);
        let start = s.drone_at();
        // The plate goes up; the drone's centre is `over` it, for a frame.
        let mut y = 0.0;
        let mut ride = |s: &mut InGame, over: f32| {
            y += 0.2;
            set_havok(&[None, Some(map_body(&m, Vec3::Y * y))]);
            s.world(&[floor(y).on_body(1)]);
            crate::testing::set_body(1, game::BodyPose { pos: Vec3::Y * y, rot: Quat::IDENTITY, moving: true });
            drone(|f| (f.position, f.velocity) = ([start.x, y + over, start.z], [0.0, 12.0, 0.0]));
            s.frame();
            s.drone_at().y - y
        };
        // Under it from the start: a drone may fly there.
        for _ in 0..60 {
            ride(&mut s, -1.0);
        }
        for _ in 0..60 {
            ride(&mut s, 0.05);
        }
        // The game falters: the plate is over the drone for a frame or two,
        // then for good.
        for i in 0..60 {
            ride(&mut s, if i % 5 < 3 { -0.8 } else { 0.05 });
        }
        assert!(!s.saw("what it sat on"), "{:#?}", s.log);
        for i in 0..SUNK_FRAMES {
            let off = ride(&mut s, -1.0);
            assert_eq!(off > 0.0, i == SUNK_FRAMES - 1, "{i}: {off}");
        }
        assert!(s.saw("the drone is 0.80 m inside or under what it sat on (body 1, 11.8 m/s); put back on it"), "{:#?}", s.log);
        // It flew off it: under it is where it wants to be.
        for _ in 0..60 {
            ride(&mut s, 0.05);
        }
        for _ in 0..(CARRIED_FOR * 60.0) as u32 + 5 {
            ride(&mut s, 5.0);
        }
        let told = s.log.len();
        for _ in 0..60 {
            ride(&mut s, -1.0);
        }
        assert!(!s.log[told..].iter().any(|l| l.contains("what it sat on")), "{:#?}", &s.log[told..]);
        // Something else is over it: a ceiling.
        for _ in 0..60 {
            ride(&mut s, 0.05);
        }
        let c = Carrier { body: 1, sat: 0.0, pos: Vec3::Y * 500.0, velocity: Vec3::ZERO, sunk: 0 };
        s.world(&[floor(50.0).on_body(2)]);
        assert!(swallowed(&c, Vec3::new(0.0, 49.0, 0.0)).is_none());
        // The plate's other body, at the same place: put back on that. One
        // elsewhere is a ceiling too.
        let at = |y: f32| crate::testing::set_body(2, game::BodyPose { pos: world::to_havok(c.pos) + Vec3::Y * y, rot: Quat::IDENTITY, moving: true });
        at(0.1);
        assert_eq!(swallowed(&c, Vec3::new(0.0, 49.0, 0.0)).map(|p| p.y), Some(50.0));
        at(3.0);
        assert!(swallowed(&c, Vec3::new(0.0, 49.0, 0.0)).is_none());
    }

    #[test]
    fn what_carried_the_drone_is_followed_until_it_is_gone() {
        let mut s = InGame::launched("carrier");
        s.fly(Vec3::Y * 5.0, 1.0);
        let on = |s: &mut InGame, body: u32| {
            let c = Carrier { body, sat: log::elapsed(), pos: Vec3::ZERO, velocity: Vec3::X * 7.0, sunk: 0 };
            s.m.flight.as_mut().unwrap().carrier = Some(c);
        };
        let body = |y: f32| crate::testing::set_body(3, game::BodyPose { pos: world::to_havok(Vec3::Y * y), rot: Quat::IDENTITY, moving: true });
        let carrier = |s: &InGame| s.m.flight.as_ref().unwrap().carrier;
        body(0.1);
        on(&mut s, 3);
        s.frame();
        assert!(carrier(&s).unwrap().velocity.abs_diff_eq(Vec3::Y * 6.0, 0.01), "{:?}", carrier(&s));
        // A frame of no time (the game stands still): as fast as before.
        body(0.2);
        s.m.task_main(0.0);
        let c = carrier(&s).unwrap();
        assert!(c.velocity.abs_diff_eq(Vec3::Y * 6.0, 0.01) && (c.pos.y - 0.2).abs() < 1e-3, "{c:?}");
        // Its map is unloaded.
        on(&mut s, 77);
        s.frame();
        assert!(carrier(&s).is_none());
    }

    #[test]
    fn f8s_respawn_is_no_tunnel_and_its_wait_for_the_ground_is_logged() {
        let mut s = InGame::launched("respawn");
        let start = s.m.flight.as_ref().unwrap().spawn;
        s.fly(Vec3::new(0.0, 3.0, 0.0), 1.0);
        s.fly(Vec3::new(0.0, 0.0, 8.0), 1.0);
        // A wall between the drone and where it started; the collision
        // there isn't loaded.
        s.world(&[plane(Vec3::new(0.0, 0.0, start.z + 4.0), Vec3::Z), plane(Vec3::new(0.0, 0.0, start.z + 4.0), -Vec3::Z)]);
        drone(|f| {
            (f.position, f.velocity) = (start.to_array(), [0.0; 3]);
            f.flags |= fpv::FPV_DRONE_WAITING_FOR_GROUND;
        });
        s.frames(5);
        assert!(s.saw("respawn: the drone is back where it started") && s.saw("libfpv holds the drone until the ground"), "{:#?}", s.log);
        assert!(!s.saw("tunnel guard #") && s.drone_at().abs_diff_eq(start, 0.1), "{:?}", s.drone_at());
        // The same way in a flight, with speed, is a tunnel.
        assert!(!respawned(start + Vec3::Z * 8.0, start, Vec3::Z * -20.0, start));
        assert!(!respawned(start + Vec3::Z * 0.5, start, Vec3::ZERO, start), "at rest there");
    }

    #[test]
    fn with_no_ground_f9_is_refused_and_a_forced_end_lands_at_the_last_ground() {
        let mut s = InGame::launched("no-ground");
        s.fly(Vec3::new(0.0, 2.0, 5.0), 1.0);
        let last = s.drone_at();
        s.world(&[]);
        s.frames(70);
        assert!(s.saw("no ground under the drone"));
        s.f9();
        assert!(s.saw("END refused: no ground under the drone") && s.flying());
        s.m.request_end(true);
        s.frames(25);
        assert!(s.saw("END (forced): no ground under the drone; the character goes to the last ground"));
        assert!(s.saw("FLIGHT ENDED (landed)"));
        assert!((s.feet() - Vec3::new(last.x, 0.05, last.z)).length() < 1.5, "{:?} vs {last:?}", s.feet());
        // Ground again for the next one.
        s.world(&[floor(0.0)]);
        s.f9();
        s.frames(5);
        s.world(&[]);
        s.frames(3);
        s.world(&[floor(0.0)]);
        s.frames(3);
        assert!(s.saw("ground under the drone again after"));
    }

    #[test]
    fn r_between_two_walls_leaves_the_drone_between_them() {
        let mut s = InGame::launched("repair-gap");
        s.fly(Vec3::new(0.0, 2.0, 3.0), 1.0);
        // Wedged: a wall 5 cm ahead, one 35 cm behind.
        let h = world::to_havok(s.drone_at());
        s.world(&[floor(0.0), plane(h + Vec3::Z * 0.05, -Vec3::Z), plane(h - Vec3::Z * 0.35, Vec3::Z)]);
        s.frames(2);
        for _ in 0..3 {
            press(CONTROL_REPAIR);
            s.frame();
            let z = world::to_havok(s.drone_at()).z - h.z;
            assert!((z + 0.15).abs() < 0.03, "half way between them: {z}");
        }
        assert!(s.saw("repair: drone repaired and set upright at"));
    }

    #[test]
    fn r_repairs_the_drone_and_sets_it_upright_where_it_is() {
        let mut s = InGame::launched("repair");
        s.fly(Vec3::new(0.0, 2.0, 3.0), 1.0);
        drone(|f| f.rotation = Quat::from_rotation_z(3.0).to_array());
        press(CONTROL_REPAIR);
        s.frame();
        assert!(s.saw("repair: drone repaired and set upright at"));
        // Over nothing: back at the last ground.
        s.world(&[]);
        s.frames(3);
        press(CONTROL_REPAIR);
        s.frame();
        assert!(s.saw("repair: no ground under the drone; back to the last ground"));
    }

    /// The real libfpv's DLL, once `tools\fetch_libfpv.ps1` fetched it.
    fn real_libfpv() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("bin/libfpv-{}/libfpv.dll", fpv::VERSION_STRING))
    }

    /// A square of the game's collision, 6 m wide, around its body.
    fn square() -> crate::testing::MeshShape {
        let c = |x: f32, z: f32| Vec3::new(x * 3.0, 0.0, z * 3.0);
        crate::testing::MeshShape::new(&[[c(-1.0, -1.0), c(-1.0, 1.0), c(1.0, 1.0)], [c(-1.0, -1.0), c(1.0, 1.0), c(1.0, -1.0)]])
    }

    #[test]
    fn libfpv_has_the_games_meshes_around_the_drone_for_the_flight() {
        use crate::testing::{map_body, objects, set_havok};
        let m = square();
        let mut s = in_game("mesh");
        set_havok(&[Some(map_body(&m, Vec3::ZERO))]);
        s.frames(30);
        assert!(objects().is_empty(), "no flight");
        s.f9();
        s.frames(30);
        assert_eq!(objects().len(), 1);
        s.frames(150);
        assert!(s.saw(" mesh 1 pieces (2 triangles) step "), "the status line tells");
        s.f9();
        s.frames(25);
        assert!(s.saw("FLIGHT ENDED") && objects().is_empty());
        drop(s);
        // Rays for everything, by the ini.
        crate::config::tests::with("mesh = 0", || {
            let mut s = InGame::launched("mesh-off");
            s.frames(30);
            assert!(objects().is_empty());
        });
    }

    #[test]
    fn the_real_libfpv_flies_in_the_fake_game() {
        crate::testing::with_fetched(&real_libfpv(), || {
            crate::testing::alone("flight::tests::alone_with_the_real_libfpv", &[("LIBFPV_TEST_DATA", &temp_dir("real-libfpv-data"))])
        });
    }

    /// The whole mod on libfpv's own simulation, stepped with the game's
    /// frames (its manual clock): no radio, no Configurator, a data folder
    /// of its own.
    #[test]
    #[ignore = "in a process of its own: the_real_libfpv_flies_in_the_fake_game"]
    fn alone_with_the_real_libfpv() {
        use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
        use windows::core::{s, w};
        type Init = unsafe extern "C" fn(*const fpv::fpv_global_config) -> fpv::fpv_result;
        type Tick = unsafe extern "C" fn(*mut fpv::fpv_drone, f32, *mut fpv_frame) -> fpv::fpv_result;
        type Step = unsafe extern "C" fn(f32) -> fpv::fpv_result;
        static REAL: std::sync::OnceLock<(Init, Tick, Step)> = std::sync::OnceLock::new();
        unsafe extern "C" fn init(c: *const fpv::fpv_global_config) -> fpv::fpv_result {
            let mut c = unsafe { std::ptr::read(c) };
            c.timing = 1; // FPV_TIMING_MANUAL
            c.flags |= fpv::FPV_INIT_NO_DEVICE_INPUT | fpv::FPV_INIT_NO_CONFIGURATOR;
            unsafe { REAL.get().unwrap().0(&c) }
        }
        unsafe extern "C" fn tick(d: *mut fpv::fpv_drone, dt: f32, out: *mut fpv_frame) -> fpv::fpv_result {
            let (_, tick, step) = REAL.get().unwrap();
            unsafe {
                step(dt);
                tick(d, dt, out)
            }
        }
        unsafe extern "C" fn data_dir(buf: *mut c_char, len: u32) -> fpv::fpv_result {
            let d = std::env::var("LIBFPV_TEST_DATA").unwrap() + "\0";
            assert!(d.len() <= len as usize);
            unsafe { std::ptr::copy_nonoverlapping(d.as_ptr() as *const c_char, buf, d.len()) };
            fpv::FPV_OK
        }
        let mut api = fpv::load_from(&real_libfpv()).unwrap();
        let export = |n| unsafe { GetProcAddress(GetModuleHandleW(w!("libfpv.dll")).unwrap(), n) }.unwrap();
        let step: Step = unsafe { std::mem::transmute(export(s!("fpv_step"))) };
        let terminate: unsafe extern "C" fn() = unsafe { std::mem::transmute(export(s!("fpv_global_terminate"))) };
        let _ = REAL.set((api.fpv_global_init, api.fpv_drone_tick, step));
        (api.fpv_global_init, api.fpv_drone_tick, api.fpv_shared_data_dir) = (init, tick, data_dir);
        let api: &'static fpv::Api = Box::leak(Box::new(api));
        crate::config::tests::with("audio = 0", || {
            let mut s = in_game_on("real-libfpv", api);
            assert!(s.m.fpv_ready && s.log.iter().any(|l| l.starts_with(&format!("libfpv {} initialised", fpv::VERSION_STRING))), "{:#?}", s.log);
            assert!(s.log.iter().any(|l| l.starts_with("presets: ") && l.len() > 12), "it has presets");
            assert!(!s.log.iter().any(|l| l.starts_with("libfpv ERROR")), "{:#?}", s.log);
            let sticks = |thr: f32, arm: f32| {
                let c = [0.0, 0.0, thr, 0.0, arm, 1.0, -1.0, -1.0, -1.0, -1.0f32];
                unsafe { (api.fpv_input_set_channels)(c.as_ptr(), c.len() as u32) };
            };
            // Frames with the sticks held (libfpv lets them go after 0.5 s).
            let fly = |s: &mut InGame, secs: f32, thr: f32, arm: f32| {
                for _ in 0..(secs * 60.0) as usize {
                    sticks(thr, arm);
                    s.frame();
                }
            };
            let at = |s: &InGame| world::to_havok(Vec3::from_array(s.m.frame.position));
            s.f9();
            assert!(s.flying(), "{:#?}", s.log);
            // Set down on the fake floor, 2 m ahead of the character, by rays
            // of the mod's own: at rest on its frame.
            fly(&mut s, 2.0, -1.0, -1.0);
            let p = at(&s);
            assert!(p.y > 0.0 && p.y < 0.15 && (p - Vec3::new(0.0, p.y, 2.0)).length() < 0.1, "at rest on the floor: {p:?}");
            assert!((Quat::from_array(s.m.frame.rotation) * UP).y > 0.99);
            assert_eq!(s.m.frame.struct_size as usize, std::mem::size_of::<fpv_frame>(), "the frame's layout");
            // Armed, and up: Betaflight flies it.
            let armed = (0..20).any(|_| {
                fly(&mut s, 0.2, -1.0, -1.0);
                fly(&mut s, 0.5, -1.0, 1.0);
                s.m.frame.flags & fpv::FPV_DRONE_ARMED != 0
            });
            assert!(armed, "not armed: {}", s.m.frame.arming_text());
            let climb = |s: &mut InGame, to: f32| {
                let up = (0..100).any(|_| {
                    fly(s, 0.1, 0.0, 1.0);
                    at(s).y > to
                });
                assert!(up, "only {} m up", at(s).y);
            };
            climb(&mut s, 6.0);
            assert!(s.m.flight.as_ref().unwrap().tunnels == 0 && s.m.flight.as_ref().unwrap().agl.is_some_and(|a| (a - at(&s).y).abs() < 0.1));
            assert!(s.m.frame.motors.iter().all(|m| m.rpm > 1000.0 && m.thrust_newton > 0.0), "{:?}", s.m.frame.motors);
            // libfpv's own defaults for the pilot: the character at the
            // launch spot until 20 m out, then carried under the drone.
            assert!(s.feet().length() < 0.1 && s.saw("the character stays itself at the launch spot"), "{:?}", s.feet());
            climb(&mut s, 25.0);
            assert!(s.saw("stand-in: started (the distance"));
            assert!((s.feet().y - (at(&s).y - 1.0)).abs() < 0.8, "{:?} under {:?}", s.feet(), at(&s));
            // R in the air: upright on the spot, a libfpv call with our
            // coordinates both ways.
            let before = at(&s);
            fly(&mut s, 0.05, -0.3, 1.0);
            s.m.repair(api);
            fly(&mut s, 0.05, -0.3, 1.0);
            assert!((at(&s) - before).length() < 3.0, "{:?} -> {:?}", before, at(&s));
            // A world shift: libfpv notices nothing.
            let (p, d) = (Vec3::from_array(s.m.frame.position), Vec3::new(-64.0, 0.0, 32.0));
            s.shift = Some(d);
            fly(&mut s, 0.05, -0.3, 1.0);
            assert!((Vec3::from_array(s.m.frame.position) - p).length() < 3.0 && s.m.flight.as_ref().unwrap().tunnels == 0);
            // Disarmed it falls, and the floor holds it.
            fly(&mut s, 5.0, -1.0, -1.0);
            assert!(at(&s).y > 0.0 && at(&s).y < 0.3, "back on the floor: {:?}", at(&s));
            assert!(s.saw("impact "), "it hit the floor");
            // A lift comes up under it, a mesh no ray hits: libfpv has its
            // triangles, and the drone rides on them.
            {
                use crate::testing::{map_body, set_havok};
                let (m, from) = (square(), at(&s).with_y(0.0));
                let lift = |y: f32| set_havok(&[None, None, Some(map_body(&m, from + Vec3::Y * y))]);
                lift(0.0);
                fly(&mut s, 0.5, -1.0, -1.0);
                for i in 0..=120 {
                    lift(i as f32 * 0.01);
                    fly(&mut s, 0.017, -1.0, -1.0);
                }
                fly(&mut s, 2.0, -1.0, -1.0);
                assert!((1.2..1.5).contains(&at(&s).y), "on the lift: {:?}", at(&s));
                assert!(s.saw("moving surface: body 2's triangles"));
                set_havok(&[]);
                fly(&mut s, 2.0, -1.0, -1.0);
                assert!(at(&s).y < 0.3, "the lift is gone: {:?}", at(&s));
            }
            // Y: back to the launch spot, and the drone is gone.
            REQ_END_FLIGHT.store(true, Ordering::Relaxed);
            fly(&mut s, 2.0, -1.0, -1.0);
            assert!(s.saw("FLIGHT ENDED (returned)") && !s.flying(), "{:#?}", &s.log[s.log.len().saturating_sub(6)..]);
            assert!((s.feet() - d).length() < 0.2, "{:?}", s.feet());
            // And again: a second drone after the first.
            s.f9();
            fly(&mut s, 1.0, -1.0, -1.0);
            assert!(s.flying() && at(&s).y < 0.3);
            // The first flight as a replay. The floor goes while it plays (the
            // game has the world around the replayed drone): libfpv holds the
            // real one where it was, past the mod's own wait, until the floor
            // is back.
            let p = at(&s);
            let play: unsafe extern "C" fn(*const c_char) -> fpv::fpv_result = unsafe { std::mem::transmute(export(s!("fpv_replay_play"))) };
            assert_eq!(unsafe { play(std::ptr::null()) }, fpv::FPV_OK);
            let away = (0..600).any(|_| {
                fly(&mut s, 0.1, -1.0, -1.0);
                (at(&s) - p).length() > 15.0
            });
            assert!(away && s.m.flight.as_ref().unwrap().replaying(), "{:?}; {:#?}", at(&s), &s.log[s.log.len().saturating_sub(6)..]);
            s.world(&[]);
            fly(&mut s, 0.5, -1.0, -1.0);
            unsafe { (api.fpv_replay_stop)() };
            let held = |s: &InGame| (at(s) - p).length() < 0.05 && s.m.frame.flags & fpv::FPV_DRONE_WAITING_FOR_GROUND != 0;
            let gave_up = (0..600).any(|_| {
                fly(&mut s, 0.1, -1.0, -1.0);
                assert!(held(&s), "{:?}, not {p:?}; {:#x}", at(&s), s.m.frame.flags);
                s.saw("replay: the flight goes on after")
            });
            fly(&mut s, 3.0, -1.0, -1.0);
            assert!(gave_up && held(&s), "{:?}, not {p:?}; {:#x}", at(&s), s.m.frame.flags);
            s.world(&[floor(0.0)]);
            fly(&mut s, 1.0, -1.0, -1.0);
            assert!((at(&s) - p).length() < 0.1 && s.m.frame.flags & fpv::FPV_DRONE_WAITING_FOR_GROUND == 0, "{:?}, not {p:?}", at(&s));
            s.f9();
            s.frames(25);
            assert!(s.saw("FLIGHT ENDED (landed)"));
            let bad: Vec<&String> = s.log.iter().filter(|l| l.starts_with("libfpv ERROR") || l.contains("tunnel guard") || l.starts_with("PANIC")).collect();
            assert!(bad.is_empty(), "{bad:#?}");
        });
        unsafe { terminate() };
    }

    /// The way up of the fake drone.
    fn drone_up() -> Vec3 {
        Quat::from_array(drone(|f| f.rotation)) * UP
    }

    #[test]
    fn r_sets_the_drone_upright_whichever_way_it_points() {
        let mut s = InGame::launched("repair-attitudes");
        s.fly(Vec3::new(0.0, 5.0, 0.0), 1.0);
        let half = std::f32::consts::FRAC_PI_2;
        for (rot, heading) in [
            // Upside down, heading back; nose straight up; straight down.
            (Quat::from_rotation_y(2.0 * half) * Quat::from_rotation_z(2.0 * half), Some(-HOST_FORWARD)),
            (Quat::from_rotation_y(2.0 * half), Some(-HOST_FORWARD)),
            (Quat::from_rotation_x(-half), None),
            (Quat::from_rotation_x(half), None),
            (Quat::from_rotation_y(half) * Quat::from_rotation_x(0.7), Some(Vec3::X)),
        ] {
            drone(|f| f.rotation = rot.to_array());
            s.frame();
            press(CONTROL_REPAIR);
            s.frame();
            assert!(drone_up().dot(UP) > 0.9999, "{rot:?}: up {:?}", drone_up());
            if let Some(h) = heading {
                let fwd = Quat::from_array(drone(|f| f.rotation)) * HOST_FORWARD;
                assert!(fwd.dot(h) > 0.999, "{rot:?}: heading {fwd:?}");
            }
            s.frames(3);
        }
    }

    #[test]
    fn r_flipped_on_foot_repairs_no_drone_at_the_next_launch() {
        let mut s = in_game("repair-on-foot");
        // On a radio switch: flipped twice while walking.
        press(CONTROL_REPAIR);
        press(CONTROL_REPAIR);
        s.f9();
        s.frames(10);
        assert!(s.flying() && !s.saw("repair:"), "{:?}", s.log);
    }

    #[test]
    fn r_inside_a_rock_goes_back_to_the_last_open_spot() {
        type Tick = unsafe extern "C" fn(*mut fpv::fpv_drone, f32, *mut fpv_frame) -> fpv::fpv_result;
        thread_local!(static TICK: std::cell::Cell<Option<Tick>> = const { std::cell::Cell::new(None) });
        // As libfpv: its first ray of a tick is from the drone's centre.
        unsafe extern "C" fn tick(d: *mut fpv::fpv_drone, dt: f32, out: *mut fpv_frame) -> fpv::fpv_result {
            let r = unsafe { TICK.get().unwrap()(d, dt, out) };
            let mut h = fpv::fpv_raycast_hit_ex { struct_size: std::mem::size_of::<fpv::fpv_raycast_hit_ex>() as u32, ..Default::default() };
            unsafe { rays::raycast_cb(std::ptr::null_mut(), (*out).position.as_ptr(), [1.0, 0.0, 0.0].as_ptr(), 1.0, &mut h) };
            r
        }
        let mut s = in_game_with("repair-rock", |api| {
            TICK.set(Some(api.fpv_drone_tick));
            api.fpv_drone_tick = tick;
        });
        s.f9();
        s.frames(5);
        s.fly(Vec3::new(0.0, 5.0, 0.0), 1.0);
        let open = s.drone_at();
        s.world(&[floor(0.0), plane(world::to_havok(open) + Vec3::Z, -Vec3::Z)]);
        // Behind a surface, slipped through while the tunnel guard was off.
        drone(|f| f.position = (open + Vec3::Z * 1.5).to_array());
        s.m.flight.as_mut().unwrap().prev_fpv = None;
        press(CONTROL_REPAIR);
        s.frame();
        assert!(s.saw("repair: the drone is inside the map's collision; back to"), "{:?}", &s.log[s.log.len().saturating_sub(5)..]);
        assert!(s.drone_at().z < open.z + 1.0, "out of the rock: {:?}", s.drone_at());
    }

    #[test]
    fn the_games_pads_are_blocked_in_flight_and_under_the_overlay_only() {
        let mut s = in_game("pads");
        crate::testing::set_pads(Some(true), Some(true));
        let on = |a: bool, b: bool| assert_eq!(crate::testing::pads().map(|p| p.map(|p| *p)), [Some(a), Some(b)]);
        s.frames(2);
        on(true, true);
        s.f9();
        s.frames(2);
        on(false, false);
        assert_eq!(s.log.iter().filter(|l| l.starts_with("game input blocked (flight true, overlay false)")).count(), 1);
        // The pilot view: the character is the player's again.
        REQ_PILOT_VIEW.store(true, Ordering::Relaxed);
        s.frames(60);
        assert!(s.m.flight.as_ref().unwrap().pilot_view());
        on(true, true);
        assert!(s.saw("game input released"));
        // F8 over it, then a key held as it closes.
        OVERLAY_WANTS_INPUT.store(true, Ordering::Relaxed);
        s.frame();
        on(false, false);
        OVERLAY_WANTS_INPUT.store(false, Ordering::Relaxed);
        HOLD_INPUT_BLOCK.store(true, Ordering::Relaxed);
        s.frame();
        on(false, false);
        HOLD_INPUT_BLOCK.store(false, Ordering::Relaxed);
        s.frame();
        on(true, true);
        // The game makes its pads again in a flight (a device plugged in).
        REQ_PILOT_VIEW.store(true, Ordering::Relaxed);
        s.frames(2);
        crate::testing::set_pads(Some(true), Some(true));
        s.frame();
        on(false, false);
        s.f9();
        s.frames(30);
        assert!(!s.flying());
        on(true, true);
    }

    #[test]
    fn a_menu_pad_alone_is_given_back_when_the_overlay_closes() {
        // The title screen: the menus' pad, no in-game one yet.
        let mut s = in_game("pads-title");
        crate::testing::set_pads(None, Some(true));
        OVERLAY_WANTS_INPUT.store(true, Ordering::Relaxed);
        s.frames(3);
        assert_eq!(crate::testing::pads().map(|p| p.map(|p| *p)), [None, Some(false)]);
        OVERLAY_WANTS_INPUT.store(false, Ordering::Relaxed);
        s.frames(3);
        assert_eq!(crate::testing::pads().map(|p| p.map(|p| *p)), [None, Some(true)], "the menus work again");
        // No pads at all: nothing to say.
        crate::testing::set_pads(None, None);
        s.log.clear();
        OVERLAY_WANTS_INPUT.store(true, Ordering::Relaxed);
        s.frames(3);
        OVERLAY_WANTS_INPUT.store(false, Ordering::Relaxed);
        s.frames(3);
        assert!(!s.saw("game input"), "{:?}", s.log);
    }

    #[test]
    fn a_reset_libfpv_never_makes_is_waited_for_ten_frames_only() {
        unsafe extern "C" fn ignores(_d: *mut fpv::fpv_drone, _p: *const f32, _r: *const f32) -> fpv::fpv_result {
            fpv::FPV_OK
        }
        let mut s = in_game_with("reset-ignored", |api| api.fpv_drone_reset = ignores);
        s.f9();
        s.frames(5);
        s.fly(Vec3::new(0.0, 3.0, 0.0), 1.0);
        s.world(&[floor(0.0), plane(Vec3::new(0.0, 0.0, 10.0), -Vec3::Z)]);
        let p = s.drone_at();
        drone(|f| f.position = [p.x, p.y, 12.0]);
        s.frame();
        assert!(s.saw("tunnel guard #1") && s.m.flight.as_ref().unwrap().teleport.is_some());
        s.frames(9);
        assert!(s.m.flight.as_ref().unwrap().teleport.is_some(), "waited for");
        s.frames(3);
        let f = s.m.flight.as_ref().unwrap();
        assert!(f.teleport.is_none() && f.prev_fpv.is_some_and(|p| p.z > 11.0), "taken where it is: {:?}", f.prev_fpv);
        s.frames(30);
        assert_eq!(s.m.flight.as_ref().unwrap().tunnels, 1, "no fight with libfpv");
    }

    #[test]
    fn a_drone_that_keeps_tunnelling_is_logged_ten_times_then_every_hundredth() {
        let mut s = InGame::launched("tunnel-logs");
        s.fly(Vec3::new(0.0, 3.0, 0.0), 1.0);
        s.world(&[floor(0.0), plane(Vec3::new(0.0, 0.0, 10.0), -Vec3::Z)]);
        let p = s.drone_at();
        for _ in 0..100 {
            drone(|f| (f.position, f.velocity) = ([p.x, p.y, 12.0], [0.0, 1.0, 30.0]));
            s.frame();
            assert!(s.drone_at().z < 10.0, "{:?}", s.drone_at());
            s.frames(2);
        }
        assert_eq!(s.m.flight.as_ref().unwrap().tunnels, 100);
        assert_eq!(s.log.iter().filter(|l| l.starts_with("tunnel guard #")).count(), 11);
    }

    #[test]
    fn a_tick_libfpv_fails_holds_the_flight_where_it_is_until_it_works_again() {
        thread_local!(static FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
        thread_local!(static TICK: std::cell::Cell<Option<unsafe extern "C" fn(*mut fpv::fpv_drone, f32, *mut fpv_frame) -> fpv::fpv_result>> = const { std::cell::Cell::new(None) });
        unsafe extern "C" fn tick(d: *mut fpv::fpv_drone, dt: f32, out: *mut fpv_frame) -> fpv::fpv_result {
            if FAILS.get() { -7 } else { unsafe { TICK.get().unwrap()(d, dt, out) } }
        }
        let mut s = in_game_with("tick-fails", |api| {
            TICK.set(Some(api.fpv_drone_tick));
            api.fpv_drone_tick = tick;
        });
        s.f9();
        s.frames(5);
        s.fly(Vec3::new(5.0, 3.0, 0.0), 1.0);
        let (at, ticks) = (s.feet(), s.m.flight.as_ref().unwrap().ticks);
        FAILS.set(true);
        s.frames(130);
        assert_eq!((s.feet(), s.m.flight.as_ref().unwrap().ticks), (at, ticks));
        assert_eq!(s.log.iter().filter(|l| l.starts_with("fpv_drone_tick:")).count(), 2, "every 2 s");
        FAILS.set(false);
        s.frames(3);
        assert!(s.flying() && s.m.flight.as_ref().unwrap().ticks == ticks + 3);
        // It can still be landed while the ticks fail.
        FAILS.set(true);
        s.f9();
        s.frames(25);
        assert!(s.saw("FLIGHT ENDED (landed)"));
    }

    /// The game's character and camera are somewhere, and the picture's drone.
    fn all_somewhere(s: &InGame) -> bool {
        let cam = cam_axes(game::render_cam().unwrap());
        let drawn = shared::with(|s| Vec3::from_array(s.frame.position)).unwrap();
        [s.feet(), cam.0, cam.1, cam.2, cam.3, drawn].iter().all(|v| v.is_finite() && v.length() < 1.0e5)
    }

    #[test]
    fn a_drone_that_is_nowhere_never_reaches_the_game_and_is_put_back() {
        let mut s = InGame::launched("nowhere");
        s.fly(Vec3::new(5.0, 3.0, 0.0), 1.0);
        let (feet, at) = (s.feet(), s.drone_at());
        let spoil: [fn(&mut fpv_frame, f32); 6] = [
            |f, v| f.position[1] = v,
            |f, v| f.rotation[3] = v,
            |f, v| f.velocity[0] = v,
            |f, v| f.camera.position[2] = v,
            |f, v| f.chase_camera.forward[0] = v,
            |f, v| f.los_camera.fov_y_degrees = v,
        ];
        for (i, spoil) in spoil.iter().enumerate() {
            for v in [f32::NAN, f32::NEG_INFINITY, 1.0e9] {
                let good = drone(|f| *f);
                let resets = s.log.len();
                drone(|f| spoil(f, v));
                s.frame();
                assert!(all_somewhere(&s) && (s.feet() - feet).length() < 0.5, "field {i}, {v}: {:?}", s.feet());
                // Put back where it was, not left to libfpv.
                assert!((s.drone_at() - at).length() < 0.5, "field {i}, {v}: {:?}", s.drone_at());
                // (libfpv's own again.)
                drone(|f| *f = good);
                s.frames(3);
                assert!(s.flying() && s.m.flight.as_ref().unwrap().no_frame_since.is_none(), "field {i}, {v}: {:#?}", &s.log[resets..]);
            }
        }
        assert!(s.saw("libfpv's drone is nowhere: at "));
        // It flies on.
        s.fly(Vec3::new(0.0, 0.0, 5.0), 1.0);
        assert!((s.drone_at() - at).z > 4.0, "{:?}", s.drone_at());
    }

    #[test]
    fn without_a_drone_for_ten_seconds_the_flight_ends_with_the_character_landed() {
        thread_local!(static GONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
        thread_local!(static TICK: std::cell::Cell<Option<unsafe extern "C" fn(*mut fpv::fpv_drone, f32, *mut fpv_frame) -> fpv::fpv_result>> = const { std::cell::Cell::new(None) });
        unsafe extern "C" fn tick(d: *mut fpv::fpv_drone, dt: f32, out: *mut fpv_frame) -> fpv::fpv_result {
            if GONE.get() { -11 } else { unsafe { TICK.get().unwrap()(d, dt, out) } }
        }
        // Flying, and on the way home (Y), which is a part of the frames.
        for y in [false, true] {
            GONE.set(false);
            let mut s = in_game_with("no-frames", |api| {
                TICK.set(Some(api.fpv_drone_tick));
                api.fpv_drone_tick = tick;
            });
            s.f9();
            s.frames(5);
            s.fly(Vec3::new(5.0, 3.0, 0.0), 1.0);
            GONE.set(true);
            if y {
                REQ_END_FLIGHT.store(true, Ordering::Relaxed);
            }
            // Shorter than that it goes on (a pause of libfpv's).
            s.frames(590);
            assert!(s.flying() && shared::at_the_drone(), "y {y}: {:#?}", s.log);
            s.frames(40);
            assert!(s.saw("libfpv has given no drone for 10 s: the flight ends") && s.saw("FLIGHT ENDED (landed)"), "y {y}: {:#?}", s.log);
            assert!(!s.flying() && !shared::flying() && !shared::at_the_drone(), "the controls are the player's");
            assert!(s.feet().y.abs() < 0.2, "on the ground: {:?}", s.feet());
            let c = &player().chr_ins;
            assert!(c.chr_flags1c5.enable_render() && !game::physics(c).unwrap().gravity_disabled, "itself again");
        }
    }

    /// The character is the player's, as before the first flight.
    fn itself(s: &InGame) -> bool {
        let c = &player().chr_ins;
        let (ph, ctrl) = (game::physics(c).unwrap(), game::deref_owned(&c.chr_ctrl).unwrap());
        let hud = game::deref_owned(&game::game_data_man().unwrap().game_settings).unwrap();
        c.chr_flags1c5.enable_render()
            && !c.debug_flags.disabled_hit()
            && !c.debug_flags.disabled_movement()
            && !c.debug_flags.disabled_secondary_actions()
            && !c.chr_flags1c4.no_gravity()
            && !ph.gravity_disabled
            && ph.gravity_multiplier > 0.0
            && !ctrl.flags.disable_map_collision()
            && !ctrl.flags.disable_character_capsule_collision()
            && matches!(hud.hud_type, HudType::On)
            && !s.flying()
            && !shared::flying()
            && !PILOT_VIEW.load(Ordering::Relaxed)
    }

    #[test]
    fn whatever_happens_in_whatever_order_the_player_gets_the_character_back() {
        thread_local!(static FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
        thread_local!(static TICK: std::cell::Cell<Option<unsafe extern "C" fn(*mut fpv::fpv_drone, f32, *mut fpv_frame) -> fpv::fpv_result>> = const { std::cell::Cell::new(None) });
        unsafe extern "C" fn tick(d: *mut fpv::fpv_drone, dt: f32, out: *mut fpv_frame) -> fpv::fpv_result {
            if FAILS.get() { -11 } else { unsafe { TICK.get().unwrap()(d, dt, out) } }
        }
        let (mut flights, mut views, mut homes) = (0, 0, 0);
        for seed in 0..60 {
            let mut dice = crate::testing::Dice::new(seed);
            FAILS.set(false);
            let mut s = in_game_with("anything", |api| {
                TICK.set(Some(api.fpv_drone_tick));
                api.fpv_drone_tick = tick;
            });
            game::deref_owned(&game::game_data_man().unwrap().game_settings).unwrap().hud_type = HudType::On;
            let ride = game::deref_owned(&modules().ride).unwrap();
            let mut did = Vec::new();
            for _ in 0..120 {
                let what = dice.below(14);
                did.push(what);
                match what {
                    // The keys and the overlay's button.
                    0..=2 => REQ_TOGGLE_FLIGHT.store(true, Ordering::Relaxed),
                    3 => REQ_END_FLIGHT.store(true, Ordering::Relaxed),
                    4 => REQ_NEXT_VIEW.store(true, Ordering::Relaxed),
                    5 | 6 => REQ_PILOT_VIEW.store(true, Ordering::Relaxed),
                    7 => crate::testing::press(CONTROL_REPAIR),
                    // The drone: another speed, a jump, or nowhere at all.
                    8 | 9 => {
                        let v = [dice.span(-30.0, 30.0), dice.span(-8.0, 12.0), dice.span(-30.0, 30.0)];
                        drone(|f| f.velocity = v);
                    }
                    10 => {
                        let v = if dice.one_in(2) { f32::NAN } else { dice.span(-400.0, 400.0) };
                        drone(|f| f.position[dice.below(3)] = v);
                    }
                    // libfpv stops, or goes on.
                    11 => FAILS.set(!FAILS.get()),
                    // The game: everything moved, or on and off Torrent.
                    12 => s.shift = Some(Vec3::new(dice.span(-200.0, 200.0), 0.0, dice.span(-200.0, 200.0))),
                    _ => ride.is_mounted = !ride.is_mounted && !s.flying(),
                }
                for _ in 0..=dice.below(40) {
                    s.frame();
                    assert!(s.feet().is_finite() && all_somewhere(&s), "seed {seed}, {did:?}: {:?}; {:#?}", s.feet(), s.log.last());
                    assert_eq!(s.flying(), shared::flying(), "seed {seed}, {did:?}");
                    assert!(s.flying() || itself(&s), "seed {seed}, {did:?}: {:#?}", s.log.last());
                }
                views += PILOT_VIEW.load(Ordering::Relaxed) as u32;
            }
            // From wherever this left it, F9 ends it: one press from the
            // drone, one more from the pilot view.
            FAILS.set(false);
            ride.is_mounted = false;
            drone(|f| (f.position, f.velocity) = ([0.0, 5.0, 0.0], [0.0; 3]));
            let mut presses = 0;
            s.frames(60);
            while s.flying() {
                presses += 1;
                assert!(presses < 5, "seed {seed}, {did:?}: {:#?}", &s.log[s.log.len().saturating_sub(12)..]);
                s.f9();
                s.frames(60);
            }
            assert!(itself(&s), "seed {seed}, {did:?}");
            flights += s.log.iter().filter(|l| l.starts_with("FLIGHT ENDED")).count();
            homes += s.log.iter().filter(|l| l.starts_with("FLIGHT ENDED (returned)")).count();
        }
        assert!(flights > 300 && views > 100 && homes > 20, "{flights} flights, {views} times in the pilot view, {homes} times home");
    }

    /// The mod of `s` as the game's tasks have it, while `f` runs.
    fn as_the_games(s: &mut InGame, f: impl FnOnce()) {
        let none = Mod::new(temp_dir("no-mod"), None);
        *MOD.lock().unwrap() = Some(std::mem::replace(&mut s.m, none));
        f();
        s.m = MOD.lock().unwrap_or_else(|p| p.into_inner()).take().unwrap();
        MOD.clear_poison();
        s.log.extend(crate::log::take_lines());
    }

    fn fails(times: u32, apart: f64) {
        for _ in 0..times {
            crate::log::set_clock(crate::log::elapsed() + apart);
            with_mod("main", |_| panic!("a bug in a task"));
        }
    }

    #[test]
    fn a_mod_that_keeps_failing_ends_the_flight_with_the_character_landed() {
        let mut s = InGame::launched("keeps-failing");
        s.fly(Vec3::new(5.0, 3.0, 0.0), 1.0);
        // Now and then, or not often enough: the flight goes on.
        as_the_games(&mut s, || {
            fails(PANICS_MAX * 2, PANICS_APART + 1.0);
            fails(PANICS_MAX - 2, 1.0 / 60.0);
        });
        assert!(s.flying() && s.m.flight.as_ref().unwrap().landing.is_none());
        crate::log::set_clock(crate::log::elapsed() + PANICS_APART + 1.0);
        as_the_games(&mut s, || fails(PANICS_MAX, 1.0 / 60.0));
        assert!(s.saw("the mod keeps failing (see PANIC above): the flight ends") && s.m.flight.as_ref().unwrap().landing.is_some(), "{:#?}", s.log);
        s.frames(25);
        assert!(s.saw("FLIGHT ENDED (landed)") && !shared::flying() && s.feet().y.abs() < 0.2, "{:#?}", s.log);
    }

    #[test]
    fn a_landing_that_fails_too_gives_the_player_the_controls_all_the_same() {
        let mut s = InGame::launched("landing-fails");
        s.fly(Vec3::new(5.0, 3.0, 0.0), 1.0);
        crate::log::set_clock(crate::log::elapsed() + PANICS_APART + 1.0);
        as_the_games(&mut s, || fails(PANICS_MAX * 2, 1.0 / 60.0));
        assert!(s.saw("FLIGHT ENDED (the mod failed)") && !s.flying() && !shared::flying() && !shared::at_the_drone(), "{:#?}", s.log);
        assert!(player().chr_ins.chr_flags1c5.enable_render(), "seen again");
        // An end that itself failed half way: the flight gone, its flag not.
        FLYING.store(true, Ordering::Relaxed);
        as_the_games(&mut s, || fails(PANICS_MAX, 1.0 / 60.0));
        assert!(!shared::flying());
        // The next flight is one like any other.
        s.f9();
        s.frames(5);
        assert!(s.flying(), "{:#?}", s.log);
    }

    #[test]
    fn libfpv_calls_that_fail_at_the_start_are_logged_and_the_mod_flies_anyway() {
        unsafe extern "C" fn no_support(_f: u32, _d: f32, _r: f32) -> fpv::fpv_result {
            -1
        }
        unsafe extern "C" fn no_controls(_c: *const fpv::fpv_control_desc, _n: u32) -> fpv::fpv_result {
            -2
        }
        unsafe extern "C" fn no_config(_c: *mut fpv::fpv_pilot_config) -> fpv::fpv_result {
            -3
        }
        let mut s = in_game_with("start-failures", |api| {
            api.fpv_pilot_set_support = no_support;
            api.fpv_controls_set = no_controls;
            api.fpv_pilot_get_config = no_config;
        });
        assert!(s.saw("fpv_pilot_set_support:") && s.saw("fpv_controls_set:") && s.m.fpv_ready);
        // The pilot's settings unknown: the stand-in off, the pose on.
        s.f9();
        s.frames(5);
        let f = s.m.flight.as_ref().unwrap();
        assert!(f.goggles_home() && f.pilot_on() && s.saw("stand-in: the stand-in is off"));
        assert!(pilot_pose_on(s.m.api.unwrap()));
    }

    #[test]
    fn y_with_no_ground_anywhere_lands_at_the_last_ground_after_the_wait() {
        let mut s = InGame::launched("return-nowhere");
        s.fly(Vec3::new(10.0, 2.0, 0.0), 1.0);
        let last = s.drone_at();
        s.world(&[]);
        s.frames(2);
        REQ_END_FLIGHT.store(true, Ordering::Relaxed);
        s.frame();
        assert!(s.saw("no ground under the drone to fall back on"));
        s.frames((HOME_TIMEOUT * 60.0) as usize - 10);
        assert!(s.flying() && s.saw("Y: waiting"));
        s.frames(60);
        assert!(s.saw("there was no ground under the drone; landing here"), "{:?}", &s.log[s.log.len().saturating_sub(5)..]);
        assert!(!s.flying() && (s.feet() - Vec3::new(last.x, 0.05, last.z)).length() < 0.5, "{:?}", s.feet());
    }

    #[test]
    fn f_while_the_character_goes_home_from_standing_in_is_the_pilot_view_there() {
        let mut s = stand_in_launch("stand-in-f-home", fpv::FPV_PILOT_STAND_IN | fpv::FPV_PILOT_POSE);
        s.fly(Vec3::new(15.0, 0.0, 0.0), 2.0);
        s.world(&[]);
        s.fly(Vec3::new(-15.0, 0.0, 0.0), 1.8);
        s.frames(3);
        assert!(s.saw("stand-in: ended"));
        REQ_PILOT_VIEW.store(true, Ordering::Relaxed);
        s.frame();
        assert!(s.saw("F: goggles off: the character is on its way to the launch spot"));
        // F9, C and Y mean nothing until it is there.
        for r in [&REQ_TOGGLE_FLIGHT, &REQ_NEXT_VIEW, &REQ_END_FLIGHT, &REQ_PILOT_VIEW] {
            r.store(true, Ordering::Relaxed);
            s.frame();
        }
        let f = s.m.flight.as_ref().unwrap();
        assert!(!f.pilot_on() && f.landing.is_none() && f.returning.is_none() && s.m.view == 0);
        // The launch spot loads.
        s.world(&[floor(0.0)]);
        s.frames(40);
        assert!(s.saw("view: pilot (F)") && s.m.flight.as_ref().unwrap().pilot_view());
        assert!(s.feet().length() < 0.3, "{:?}", s.feet());
    }

    #[test]
    fn the_hud_option_comes_back_as_it_was() {
        for (was, name) in [(0u8, "off"), (1, "on"), (2, "auto")] {
            let mut s = in_game(&format!("hud-{name}"));
            let settings = game::deref_owned(&game::game_data_man().unwrap().game_settings).unwrap();
            let hud = &mut settings.hud_type as *mut HudType as *mut u8;
            unsafe { *hud = was };
            s.f9();
            s.frames(5);
            assert_eq!(unsafe { *hud }, 0, "{name}: off in the flight");
            assert!(matches!(game::fe_man().unwrap().hud_state, CSFeManHudState::HideAll));
            s.f9();
            s.frames(25);
            assert!(s.saw("FLIGHT ENDED (landed)"));
            assert_eq!(unsafe { *hud }, was, "{name}");
            assert!(matches!(game::fe_man().unwrap().hud_state, CSFeManHudState::Default));
        }
    }

    #[test]
    fn a_landing_asks_for_a_save_and_a_camera_reset_when_the_game_can() {
        let mut s = InGame::launched("save-reset");
        let cam = s.game.zeroed::<eldenring::cs::ChrCam>();
        unsafe { *(&mut game::world_chr_man().unwrap().chr_cam as *mut _ as *mut usize) = cam as *mut _ as usize };
        s.f9();
        s.frames(25);
        assert!(s.saw("save requested (landed)") && cam.request_camera_reset);
        assert!(crate::game::instance::<eldenring::cs::GameMan>().unwrap().save_requested);
        // No GameMan: said, and the landing goes on.
        s.f9();
        s.frames(5);
        s.game.without::<eldenring::cs::GameMan>();
        s.f9();
        s.frames(25);
        assert!(s.saw("save request (landed) failed: no GameMan") && !s.flying());
    }

    #[test]
    fn a_character_that_dies_at_home_asks_for_no_save() {
        let mut s = stand_in_launch("death-home", fpv::FPV_PILOT_STAND_IN);
        game::deref_owned(&modules().data).unwrap().hp = 0;
        s.frames(2);
        assert!(s.saw("FLIGHT ENDED (the character died)"));
        assert!(!s.saw("save requested"), "the game saves a death itself");
    }

    #[test]
    fn hp_gained_standing_in_is_kept_through_the_next_hit() {
        let mut s = InGame::launched("healed");
        s.fly(Vec3::new(0.0, 3.0, 0.0), 1.0);
        let data = game::deref_owned(&modules().data).unwrap();
        data.max_hp = 1000;
        data.hp = 800;
        s.frames(2);
        assert_eq!(data.hp, 800, "a heal stays");
        let _ = damage();
        data.hp = 700;
        s.frame();
        assert_eq!(data.hp, 800, "put back to the healed HP");
        assert!(damage().contains(&(-1, 0.4)), "100 of 1000 HP: 0.4 to each prop");
    }

    #[test]
    fn a_block_the_game_puts_back_between_the_tasks_is_forced_again() {
        let mut s = InGame::launched("force-block-main");
        s.fly(Vec3::new(0.0, 2.0, 0.0), 1.0);
        let id = s.m.flight.as_ref().unwrap().forced.unwrap().0;
        for i in 0..5 {
            s.m.task_input();
            player().current_block_id = BlockId::from_parts(60, 40, 36, 0);
            s.m.task_main(1.0 / 60.0);
            assert_eq!((player().current_block_id.0, s.m.flight.as_ref().unwrap().block_resets), (id.0, i + 1));
        }
        s.log.extend(crate::log::take_lines());
        assert_eq!(s.log.iter().filter(|l| l.starts_with("force block: the game had put back")).count(), 3);
    }

    #[test]
    fn a_landing_far_from_the_launch_keeps_the_tile_it_lands_in() {
        let mut s = InGame::launched("land-far");
        let origin = player().chr_ins.block_origin_override;
        s.fly(Vec3::new(200.0, 10.0, 0.0), 2.0);
        s.f9();
        s.frames(25);
        assert!(s.saw("character's block_origin_override left at m60_44_37_00 where it lands"), "{:?}", &s.log[s.log.len().saturating_sub(8)..]);
        assert_ne!(player().chr_ins.block_origin_override.0, origin.0);
    }

    #[test]
    fn carried_on_the_ground_the_character_walks_under_the_drone_in_sight() {
        let mut s = in_game("carry-ground");
        s.m.sw.carry_ground = true;
        s.f9();
        s.fly(Vec3::new(0.0, 10.0, 5.0), 2.0);
        assert!((s.feet().y - 0.05).abs() < 0.02, "on the ground under a drone at 20 m: {:?}", s.feet());
        assert!((s.feet().z - s.drone_at().z).abs() < 0.2 && player().chr_ins.chr_flags1c5.enable_render());
        // Over 300 m up: the ground is still found, by the longer ray.
        s.fly(Vec3::new(0.0, 400.0, 0.0), 1.0);
        assert!(s.m.flight.as_ref().unwrap().agl.is_none() && (s.feet().y - 0.05).abs() < 0.02, "{:?}", s.feet());
        // No ground at all: with the drone.
        s.world(&[]);
        s.frames(2);
        assert!(s.feet().y > 300.0 && !player().chr_ins.chr_flags1c5.enable_render(), "{:?}", s.feet());
    }

    #[test]
    fn the_floor_under_the_drone_tells_lava_from_its_material() {
        use eldenring::cs::HitMtrlParam;
        let mut s = in_game("lava-flight");
        let lava = s.game.set_param::<HitMtrlParam>(&[7]).pop().unwrap();
        lava.set_foot_effect_height_type(2);
        lava.set_floor_height_type(1);
        lava.set_sp_effect_id_on_hit0(4100);
        s.f9();
        s.frames(10);
        let _ = damage();
        s.frames(5);
        assert!(damage().is_empty(), "ordinary ground");
        // The character's feet touch lava at a touchdown.
        game::physics(&player().chr_ins).unwrap().material_info.hit_material = 7;
        s.frames(5);
        assert!(s.saw("material -1 -> 7") || s.saw("-> 7 under the character"));
        let d = damage();
        assert!(d.len() >= 4 && d.iter().all(|(m, a)| *m >= 0 && *a > 0.0), "{d:?}");
        assert!(s.saw("liquids: props near lava"));
    }

    #[test]
    fn twenty_impacts_and_five_traces_are_logged_a_flight() {
        let mut s = InGame::launched("many-impacts");
        for i in 0..30 {
            drone(|f| {
                f.impact_count = 1;
                f.impacts[0].speed = 5.0;
                f.impacts[0].motor_index = i % 4;
            });
            s.frame();
            drone(|f| f.impact_count = 0);
            s.frames(90);
        }
        assert_eq!(s.log.iter().filter(|l| l.starts_with("impact ")).count(), 20);
        assert_eq!(s.log.iter().filter(|l| l.starts_with("trace #")).count(), 5);
        // A count past the array (another libfpv) reads no further than it.
        drone(|f| f.impact_count = 1000);
        s.frame();
        drone(|f| f.impact_count = 0);
        assert!(s.flying());
    }

    #[test]
    fn impacts_start_a_trace_and_a_falling_character_is_caught() {
        let mut s = InGame::launched("impacts");
        drone(|f| {
            f.impact_count = 1;
            f.impacts[0].speed = 6.0;
        });
        s.frame();
        drone(|f| f.impact_count = 0);
        s.frames(10);
        assert!(s.saw("impact 6.0 m/s") && s.saw("trace #1 after a 6.0 m/s hit") && s.saw("trace +"));
        game::physics(&player().chr_ins).unwrap().is_falling = true;
        game::fall(&player().chr_ins).unwrap().fall_timer = 1.5;
        s.frame();
        assert!(s.saw("the character was falling (timer 1.50 s); reset"));
        assert!(game::fall(&player().chr_ins).unwrap().fall_timer == 0.0);
    }

    #[test]
    fn an_armed_drone_that_does_not_move_is_reported() {
        let mut s = InGame::launched("still");
        s.fly(Vec3::new(0.0, 2.0, 0.0), 1.0);
        drone(|f| {
            f.flags |= fpv::FPV_DRONE_ARMED;
            f.channels[2] = 0.5;
        });
        s.frames(150);
        assert!(s.m.flight.as_ref().unwrap().still_for > 1.0 && s.saw("STILL:"));
        // On the ground: with the throttle up, not at rest with it down.
        drone(|f| (f.position[1], f.channels[2]) = (0.1, -1.0));
        s.m.flight.as_mut().unwrap().prev_fpv = None;
        s.frames(5);
        assert_eq!(s.m.flight.as_ref().unwrap().still_for, 0.0, "at rest");
        drone(|f| f.channels[2] = 0.2);
        s.frames(70);
        assert!(s.m.flight.as_ref().unwrap().still_for > 1.0, "stuck");
        // Disarmed: nothing odd.
        drone(|f| f.flags &= !fpv::FPV_DRONE_ARMED);
        s.frames(2);
        assert_eq!(s.m.flight.as_ref().unwrap().still_for, 0.0);
    }

    #[test]
    fn the_ini_settings_reach_libfpv_and_the_flight() {
        use crate::config::tests::with;
        thread_local!(static FLAGS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) });
        unsafe extern "C" fn init(c: *const fpv::fpv_global_config) -> fpv::fpv_result {
            FLAGS.set(unsafe { (*c).flags });
            fpv::FPV_OK
        }
        let flags = |ini: &str, name: &str| {
            with(ini, || {
                let _s = in_game_with(name, |api| api.fpv_global_init = init);
                FLAGS.get()
            })
        };
        assert_eq!(flags("audio = 0", "ini-default"), fpv::FPV_INIT_VIDEO_FEED);
        assert_eq!(flags("audio = 0\nlens = 0\nvideo_feed = 0", "ini-no-lens"), fpv::FPV_INIT_NO_LENS_DISTORTION);
        assert_eq!(flags("audio = 0\nrender = 0", "ini-no-render"), 0, "no renderer: no feed to draw");
        with("audio = 0\nlens = 0\ncarry_height = 3\nforce_block = 0", || {
            let mut s = InGame::launched("ini-flight");
            s.fly(Vec3::new(0.0, 10.0, 0.0), 1.0);
            assert!((s.drone_at().y - s.feet().y - 3.0).abs() < 0.2, "3 m under the drone: {:?}", s.feet());
            assert_eq!(shared::with(|d| d.lens), Some(false));
            assert!(s.m.flight.as_ref().unwrap().forced.is_none() && !s.saw("force block:"));
        });
    }

    #[test]
    fn a_first_run_that_cannot_be_noted_is_said_and_libfpv_starts() {
        thread_local!(static DIR: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) });
        unsafe extern "C" fn data_dir(buf: *mut c_char, len: u32) -> fpv::fpv_result {
            DIR.with_borrow(|d| {
                assert!(d.len() <= len as usize);
                unsafe { std::ptr::copy_nonoverlapping(d.as_ptr() as *const c_char, buf, d.len()) };
            });
            fpv::FPV_OK
        }
        // The data folder's name is taken by a file.
        let file = temp_dir("first-run-file").join("libfpv");
        std::fs::write(&file, "a file").unwrap();
        DIR.set(format!("{}\0", file.display()).into_bytes());
        let s = in_game_with("first-run", |api| api.fpv_shared_data_dir = data_dir);
        assert!(s.saw("first run: prop damage off") && s.saw("the defaults come again next start"), "{:?}", s.log);
        assert!(s.m.fpv_ready);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "a file");
    }

    #[test]
    fn a_scripted_launch_gives_the_sticks_back_at_its_end() {
        thread_local!(static CLEARED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) });
        unsafe extern "C" fn clear() {
            CLEARED.set(CLEARED.get() + 1);
        }
        let mut s = in_game_with("scripted", |api| api.fpv_input_clear_channels = clear);
        let api = s.m.api.unwrap();
        s.m.launch(api, true).unwrap();
        s.frames(5);
        assert!(s.saw("LAUNCH (autotest):") && s.m.flight.as_ref().unwrap().launched_by_script);
        s.f9();
        s.frames(25);
        assert!(!s.flying() && CLEARED.get() == 1);
        // The player's own flight: the sticks are theirs.
        s.f9();
        s.frames(5);
        s.f9();
        s.frames(25);
        assert_eq!(CLEARED.get(), 1);
    }

    #[test]
    fn y_and_f_work_from_a_launch_on_no_known_map() {
        for (key, said) in [(&REQ_END_FLIGHT, "Y: back to the launch spot"), (&REQ_PILOT_VIEW, "F: goggles off")] {
            let mut s = in_game("unknown-map");
            player().current_block_id = BlockId(-1);
            s.f9();
            s.fly(Vec3::new(5.0, 1.0, 0.0), 1.0);
            key.store(true, Ordering::Relaxed);
            s.frame();
            assert!(s.log.iter().any(|l| l.starts_with(said) && l.contains("block unknown")), "{:?}", &s.log[s.log.len().saturating_sub(3)..]);
            s.frames(60);
            assert!(s.feet().length() < 0.3, "{said}: {:?}", s.feet());
        }
    }

    #[test]
    fn y_from_a_launch_on_no_known_map_lands_where_the_drone_was_when_the_ground_is_gone() {
        let mut s = in_game("unknown-map-fallback");
        player().current_block_id = BlockId(-1);
        s.f9();
        s.fly(Vec3::new(30.0, 1.0, 0.0), 1.0);
        let away = s.drone_at();
        REQ_END_FLIGHT.store(true, Ordering::Relaxed);
        s.frame();
        let own = player().chr_ins.block_origin_override.0;
        s.world(&[]);
        s.frames(60 * 31);
        assert!(s.saw("landing where the drone was instead") && s.saw("FLIGHT ENDED (returned)"), "{:#?}", &s.log[s.log.len().saturating_sub(5)..]);
        assert!((s.feet() - Vec3::new(away.x, 0.05, away.z)).length() < 0.5, "{:?} vs {away:?}", s.feet());
        assert_eq!((player().current_block_id.0, player().chr_ins.block_origin_override.0), (-1, own), "the game's own");
    }

    #[test]
    fn a_character_launched_with_no_gravity_of_its_own_lands_with_it() {
        let mut s = in_game("no-gravity");
        game::physics(&player().chr_ins).unwrap().gravity_multiplier = 0.0;
        s.f9();
        s.frames(5);
        s.f9();
        s.frames(25);
        assert_eq!(game::physics(&player().chr_ins).unwrap().gravity_multiplier, 1.0, "never left floating");
    }

    #[test]
    fn a_gap_in_the_collision_is_looked_at_up_and_down() {
        let mut s = InGame::launched("gap");
        s.fly(Vec3::new(0.0, 2.0, 0.0), 1.0);
        // Only something above: under the map.
        s.world(&[floor(30.0)]);
        s.frames(3);
        assert!(s.log.iter().any(|l| l.starts_with("collision gap at") && l.contains("up map Some(2")), "{:?}", &s.log[s.log.len().saturating_sub(4)..]);
        // Only something far below: found by the longer rays.
        s.world(&[floor(-500.0)]);
        s.frames(62);
        assert!(s.log.iter().any(|l| l.starts_with("collision gap at") && l.contains("0x2000058: 50")), "{:?}", &s.log[s.log.len().saturating_sub(4)..]);
    }

    #[test]
    fn a_manager_of_the_game_gone_for_good_breaks_no_flight() {
        type Gone = fn(&mut FakeGame);
        let gone: [(&str, Gone); 5] = [
            ("flags", |g| g.without::<eldenring::cs::WorldChrManDbgFlags>()),
            ("hud", |g| g.without::<eldenring::cs::CSFeManImp>()),
            ("options", |g| g.without::<eldenring::cs::GameDataMan>()),
            ("saves", |g| g.without::<eldenring::cs::GameMan>()),
            ("camera", |g| g.without::<eldenring::cs::CSCamera>()),
        ];
        for (name, take) in gone {
            for home in [false, true] {
                let mut s = in_game(&format!("gone-{name}-{home}"));
                if home {
                    crate::testing::set_pilot(fpv::FPV_PILOT_STAND_IN | fpv::FPV_PILOT_POSE, STAND_IN_DISTANCE, STAND_IN_RETURN);
                }
                if name != "camera" {
                    take(&mut s.game);
                }
                s.f9();
                s.fly(Vec3::new(12.0, 1.0, 0.0), 2.5);
                assert!(s.flying(), "{name}");
                take(&mut s.game);
                s.fly(Vec3::new(-12.0, 0.0, 0.0), 2.0);
                for key in [&REQ_PILOT_VIEW, &REQ_PILOT_VIEW, &REQ_NEXT_VIEW, &REQ_END_FLIGHT] {
                    key.store(true, Ordering::Relaxed);
                    s.frames(60);
                }
                // Without a camera the main task waits for it.
                if name != "camera" {
                    assert!(!s.flying(), "{name}: {:#?}", &s.log[s.log.len().saturating_sub(5)..]);
                    assert!(player().chr_ins.chr_flags1c5.enable_render(), "{name}");
                }
            }
        }
    }

    /// Stormveil (m10) seen from the air: the launch 40 m south of its
    /// first built-in door (10474.4, 216.6, 9734.5), on m60_40_37, the
    /// fake floor at the door's height; three lit graces (stand-ins) around
    /// the castle make its footprint; an overworld grace to the west.
    fn at_stormveil(test: &str) -> InGame {
        let mut s = in_game(test);
        let tile = BlockId::from_parts(60, 40, 37, 0);
        let p = player();
        p.current_block_id = tile;
        p.block_position.x = 10474.4 - 40.0 * 256.0;
        p.block_position.y = 216.6;
        p.block_position.z = 9694.5 - 37.0 * 256.0;
        s.game.set_hit(((tile.0 as u32 as u64) << 32) | 1);
        let m10 = BlockId::from_parts(10, 0, 0, 0);
        let g = |x: f32, y: f32, z: f32, flag: u32| maps::LegacyGrace { map: m10, pos: Vec3::new(x, y, z), flag };
        let graces = vec![g(10440.0, 226.6, 9800.0, 71001), g(10560.0, 226.6, 9800.0, 71002), g(10500.0, 226.6, 9920.0, 71003)];
        let outside = maps::LegacyGrace { map: BlockId::from_parts(60, 39, 38, 0), pos: Vec3::new(10100.0, 216.6, 9850.0), flag: 76101 };
        s.game.set_lit(&[71001, 71002, 71003, 76101]);
        s.game.set_loaded(&[tile, BlockId::from_parts(60, 40, 38, 0)]);
        s.f9();
        s.frames(5);
        let f = s.m.flight.as_mut().unwrap();
        f.legacy = legacy::Footprints::from_parts(graces, &[], vec![outside]);
        s
    }

    #[test]
    fn over_stormveil_the_character_goes_to_its_door_then_in_then_out() {
        let mut s = at_stormveil("stormveil");
        let m10 = BlockId::from_parts(10, 0, 0, 0);
        let tile = BlockId::from_parts(60, 40, 37, 0);
        // North over the castle, 10 m up: not loaded, so to a door.
        s.fly(Vec3::new(0.0, 5.0, 40.0), 2.5);
        assert!(s.saw("legacy: the drone is over m10_00_00_00 (not loaded; 4 doors known)"), "{:#?}", s.log);
        assert!(s.saw("legacy Door: the character goes to the door of m10_00_00_00"));
        s.frames(10);
        assert!(s.saw("legacy: the floor there is found"));
        // The door loads the castle.
        s.game.set_loaded(&[tile, BlockId::from_parts(60, 40, 38, 0), m10]);
        s.frames(3);
        assert!(s.saw("legacy Door: done at the grace"), "{:#?}", &s.log[s.log.len() - 10..]);
        // Over it, loaded: to its nearest lit grace; in once its collision
        // is the character's.
        s.frames(20);
        assert!(s.saw("legacy: the drone is over m10_00_00_00 (the character's collision"));
        assert!(s.saw("legacy Enter: the character goes to the lit grace of m10_00_00_00"), "{:#?}", &s.log[s.log.len() - 10..]);
        s.game.set_hit(((m10.0 as u32 as u64) << 32) | 6);
        s.frames(3);
        assert!(s.saw("legacy Enter: done at the grace"));
        // Away west past its outline, over nothing: the overworld isn't
        // loaded around the character, so the anchor at its ways out.
        s.game.set_loaded(&[m10]);
        s.world(&[]);
        s.fly(Vec3::new(-60.0, 0.0, 0.0), 3.0);
        s.frames(40);
        assert!(s.saw("legacy: the overworld is not loaded"), "{:#?}", &s.log[s.log.len() - 10..]);
        assert!(s.saw("legacy Anchor: the character goes to the way out of m10_00_00_00"), "{:#?}", &s.log[s.log.len() - 10..]);
        // The overworld around its doors loads: out by a door, or the lit
        // grace west of it.
        s.world(&[floor(0.0)]);
        s.game.set_loaded(&[m10, BlockId::from_parts(60, 41, 38, 0), BlockId::from_parts(60, 39, 38, 0)]);
        s.frames(10);
        s.world(&[]);
        s.frames(60);
        assert!(s.saw("legacy: the overworld is loaded"), "{:#?}", &s.log[s.log.len() - 10..]);
        assert!(s.saw("legacy Exit: the character goes to"), "{:#?}", &s.log[s.log.len() - 12..]);
        s.world(&[floor(0.0)]);
        s.game.set_hit(((tile.0 as u32 as u64) << 32) | 1);
        s.frames(5);
        assert!(s.saw("legacy Exit: done at the grace"), "{:#?}", &s.log[s.log.len() - 12..]);
    }

    /// The drone at `to` (libfpv coordinates) in one frame, as if it was
    /// reset there (no jump for the tunnel guard).
    fn drone_to(s: &mut InGame, to: Vec3) {
        drone(|f| f.position = to.to_array());
        s.m.flight.as_mut().unwrap().teleported(to);
        s.frames(3);
    }

    #[test]
    fn a_dungeons_own_floor_under_the_drone_comes_before_its_graces() {
        let mut s = at_stormveil("stormveil-touchdown");
        s.game.set_loaded(&[BlockId::from_parts(60, 40, 37, 0), BlockId::from_parts(60, 40, 38, 0), BlockId::from_parts(10, 0, 0, 0)]);
        // Put 60 m over it: the stand-in starts, a touchdown and an entry are
        // due in the same frame.
        drone_to(&mut s, Vec3::new(-30.0, 60.0, 105.0));
        s.frames(30);
        let at = |what: &str| s.log.iter().position(|l| l.contains(what)).unwrap_or_else(|| panic!("no {what}: {:#?}", s.log));
        assert!(at("at 60.0 m under the drone, hit") < at("legacy Enter: the character goes to"));
        // The overworld's floor there. The drone has gone on: the next grace
        // comes before the touchdown due, and that before a third.
        drone_to(&mut s, Vec3::new(0.0, 60.0, 105.0));
        s.frames(60 * 13);
        let order: Vec<&str> = ["legacy Enter: the character", "legacy Enter: nothing", "touch #"]
            .into_iter()
            .flat_map(|w| s.log.iter().enumerate().filter(move |(_, l)| l.contains(w)).map(move |(i, _)| (i, w)))
            .collect::<std::collections::BTreeMap<_, _>>()
            .into_values()
            .collect();
        let (go, nothing, touch) = ("legacy Enter: the character", "legacy Enter: nothing", "touch #");
        assert!(order.windows(6).any(|w| w == [go, nothing, go, nothing, touch, go]), "{order:?}");
    }

    #[test]
    fn in_a_dungeon_the_character_touches_down_on_its_own_floors_only() {
        use crate::testing::{HavokBody, MAP_LAYER, set_havok};
        let mut s = at_stormveil("stormveil-own-floors");
        let (m10, tile) = (BlockId::from_parts(10, 0, 0, 0), BlockId::from_parts(60, 40, 37, 0));
        let hit = |map: BlockId, n: u64| (map.0 as u32 as u64) << 32 | n;
        s.game.set_loaded(&[tile, BlockId::from_parts(60, 40, 38, 0), m10]);
        s.game.set_hit(hit(m10, 6));
        let shape = [0u8; 0x50];
        let ground = |floor: u64| set_havok(&[Some(HavokBody { shape: shape.as_ptr() as usize, layer: MAP_LAYER, pos: Vec3::ZERO, rot: Quat::IDENTITY, moving: false, floor })]);
        let touches = |s: &mut InGame, to: Vec3| {
            let before = s.m.flight.as_ref().unwrap().touches;
            drone_to(s, to);
            s.frames(60);
            s.m.flight.as_ref().unwrap().touches - before
        };
        // Over the castle the character is in, on what is under the drone:
        // the overworld's stand-in for it, a floor that isn't known, another
        // map's; then a floor and an asset of the castle's own.
        for other in [hit(tile, 1236), 0, hit(BlockId::from_parts(11, 0, 0, 0), 3)] {
            ground(other);
            assert_eq!(touches(&mut s, Vec3::new(-30.0, 60.0, 105.0)), 0, "{other:#x}");
        }
        assert!(s.saw("legacy: the drone is over m10_00_00_00 (the character's collision"));
        ground(hit(m10, 7));
        assert_eq!(touches(&mut s, Vec3::new(-10.0, 60.0, 105.0)), 1);
        assert_eq!(touches(&mut s, Vec3::new(-8.0, 60.0, 105.0)), 0, "2 m on");
        ground(hit(m10, 0x8ff0_0012));
        assert_eq!(touches(&mut s, Vec3::new(20.0, 60.0, 105.0)), 1);
        // Out of it, on whatever is there.
        ground(hit(tile, 1));
        assert!(touches(&mut s, Vec3::new(-400.0, 60.0, 105.0)) > 0);
        set_havok(&[]);
    }

    #[test]
    fn a_dungeons_rooms_around_the_drone_are_drawn_while_it_is_flown_from_the_goggles() {
        use crate::rooms::tests::{bit, bits, has, in_room, set};
        use crate::testing::{HavokBody, MAP_LAYER, Plane, plane, set_havok};
        let mut s = at_stormveil("stormveil-rooms");
        let (m10, tile) = (BlockId::from_parts(10, 0, 0, 0), BlockId::from_parts(60, 40, 37, 0));
        let hit = |map: BlockId, n: u64| (map.0 as u32 as u64) << 32 | n;
        let shape = [0u8; 0x50];
        let bodies = |second: u64| {
            set_havok(&[hit(m10, 6), second].map(|floor| Some(HavokBody { shape: shape.as_ptr() as usize, layer: MAP_LAYER, pos: Vec3::ZERO, rot: Quat::IDENTITY, moving: false, floor })));
            set(0, bit(0));
            set(1, bit(1));
            in_room(0);
        };
        let fly_over = |s: &mut InGame, from: BlockId| {
            s.game.set_hit(hit(from, 6));
            for (i, x) in [(0, -30.0), (1, -20.0)] {
                s.world(&[Plane { body: i, ..plane(Vec3::ZERO, Vec3::Y) }]);
                drone_to(s, Vec3::new(x, 60.0, 105.0));
                s.frames(6);
            }
        };
        s.game.set_loaded(&[tile, BlockId::from_parts(60, 40, 38, 0), m10]);
        // From the overworld: nothing is drawn by these floors.
        bodies(hit(m10, 7));
        fly_over(&mut s, tile);
        assert_eq!([has(0), has(1)], [bit(0), bit(1)]);
        // In the dungeon: both rooms, whichever the character is in.
        fly_over(&mut s, m10);
        assert_eq!([has(0), has(1)], [bits(&[0, 1]); 2]);
        // The goggles off, at a launch spot in there: what the character sees.
        s.m.flight.as_mut().unwrap().home_block = Some(m10);
        REQ_PILOT_VIEW.store(true, Ordering::Relaxed);
        for _ in 0..600 {
            s.frame();
            if s.m.flight.as_ref().is_some_and(|f| f.pilot_on()) {
                break;
            }
        }
        s.frames(2);
        assert!(s.m.flight.as_ref().unwrap().pilot_on(), "{:?}", &s.log[s.log.len().saturating_sub(6)..]);
        assert_eq!([has(0), has(1)], [bit(0), bit(1)]);
        set_havok(&[]);
    }

    #[test]
    fn inside_a_dungeon_only_lit_graces_under_open_sky_are_gone_to() {
        let mut s = at_stormveil("stormveil-graces");
        let m10 = BlockId::from_parts(10, 0, 0, 0);
        s.game.set_loaded(&[BlockId::from_parts(60, 40, 37, 0), BlockId::from_parts(60, 40, 38, 0), m10]);
        // 71001, the nearest to the way in from the south west, is not lit;
        // all of them 60 m under a roof (a cave's, under a mountain).
        s.game.set_lit(&[71002, 71003]);
        s.world(&[floor(0.0), floor(70.0)]);
        drone_to(&mut s, Vec3::new(-30.0, 80.0, 105.0));
        s.frames(60);
        assert!(s.saw("legacy: the drone is over m10_00_00_00 (the character's collision"), "{:#?}", &s.log[s.log.len().saturating_sub(8)..]);
        assert!(!s.saw("the character goes to"), "none under 60 m of rock: {:#?}", &s.log[s.log.len().saturating_sub(4)..]);
        // The roof gone: to the nearest lit one.
        s.world(&[floor(0.0)]);
        s.frames(30);
        let went: Vec<&String> = s.log.iter().filter(|l| l.contains("the character goes to")).collect();
        assert!(went[0].contains("the lit grace of m10_00_00_00 at Vec3(10560.0"), "{went:?}");
        assert!(s.m.flight.as_ref().unwrap().entry.is_some_and(|e| e.key == 71002));
        // The game never takes its floor as the dungeon's: given up, and the
        // other lit one next, though it is under a low roof.
        s.world(&[floor(0.0), floor(20.0)]);
        s.frames(60 * 6);
        assert!(s.saw("legacy Enter: nothing at Vec3(10560.0"), "{:#?}", &s.log[s.log.len().saturating_sub(6)..]);
        assert!(s.m.legacy_rest.iter().any(|(k, key, _)| *k == EntryKind::Enter && *key == 71002));
        let went: Vec<&String> = s.log.iter().filter(|l| l.contains("the character goes to")).collect();
        assert!(went[1].contains("the lit grace of m10_00_00_00 at Vec3(10500.0") && went[1].contains("Some("), "{went:?}");
    }

    #[test]
    fn parked_by_a_dungeon_the_character_stands_outside_or_stays_in_but_not_both() {
        use crate::testing::{HavokBody, MAP_LAYER, set_havok};
        let mut s = at_stormveil("stormveil-parked");
        let (m10, tile) = (BlockId::from_parts(10, 0, 0, 0), BlockId::from_parts(60, 40, 38, 0));
        s.game.set_loaded(&[BlockId::from_parts(60, 40, 37, 0), tile, m10]);
        let hit = |map: BlockId| (map.0 as u32 as u64) << 32 | 7;
        let shape = [0u8; 0x50];
        let on = |map: BlockId| {
            set_havok(&[Some(HavokBody { shape: shape.as_ptr() as usize, layer: MAP_LAYER, pos: Vec3::ZERO, rot: Quat::IDENTITY, moving: false, floor: hit(map) })])
        };
        let enters = |s: &InGame| s.log.iter().filter(|l| l.contains("legacy Enter: the character goes to")).count();
        // Down on Limgrave's own ground within the castle's outline.
        on(tile);
        s.world(&[floor(0.0)]);
        drone_to(&mut s, Vec3::new(-30.0, 0.1 + world::to_fpv(Vec3::ZERO).y, 105.0));
        s.frames(60 * 8);
        assert!(s.saw("legacy: the drone is over m10_00_00_00"), "{:#?}", s.log);
        assert!(s.saw("parked: the drone sits on Hit 7 in m60_40_38_00; the character stands under it"), "{:#?}", s.log);
        assert_eq!(enters(&s), 0, "it stays there: {:#?}", s.log);
        // On a distant view's floor over the castle: into the castle, once,
        // and the character isn't put on that floor again.
        on(BlockId::from_parts(60, 10, 9, 2));
        s.frames(30);
        assert_eq!(enters(&s), 1, "{:#?}", s.log);
        s.game.set_hit(hit(m10));
        s.frames(60);
        assert!(s.saw("parked: the drone sits on Hit 7 in m60_10_09_02; the character stays in the dungeon"), "{:#?}", s.log);
        let f = s.m.flight.as_ref().unwrap();
        assert!(f.parked && f.entry.is_none() && !f.collide, "with the drone, on no floor");
        assert_eq!(enters(&s), 1);
        set_havok(&[]);
    }

    #[test]
    fn at_a_grace_the_character_stands_on_the_dungeons_floor_beside_the_graces_object() {
        use crate::testing::{HavokBody, MAP_LAYER, plane, set_havok};
        let mut s = at_stormveil("stormveil-object");
        let (m10, tile) = (BlockId::from_parts(10, 0, 0, 0), BlockId::from_parts(60, 40, 37, 0));
        s.game.set_loaded(&[tile, BlockId::from_parts(60, 40, 38, 0), m10]);
        let hit = |map: BlockId, n: u64| (map.0 as u32 as u64) << 32 | n;
        let shape = [0u8; 0x50];
        let floors = |of: [u64; 2]| {
            set_havok(&of.map(|floor| Some(HavokBody { shape: shape.as_ptr() as usize, layer: MAP_LAYER, pos: Vec3::ZERO, rot: Quat::IDENTITY, moving: false, floor })))
        };
        let level = |a: Vec3, b: Vec3| (a - b).with_y(0.0).length();
        // An object of nobody's, 5 cm over the grace and gone into the floor
        // less than a metre east of it.
        let object = |grace: Vec3| plane(grace + UP * 0.05, Vec3::new(0.3, 1.0, 0.0)).on_body(1);

        let grace = Vec3::new(5.0, 0.05, 7.0);
        s.world(&[floor(0.0), object(grace)]);
        let on = || floor_at_grace(grace, |b| b.0 == m10.0).unwrap();
        floors([hit(m10, 6), 0]);
        assert!(on().y.abs() < 1e-4 && (level(on(), grace) - 1.0).abs() < 1e-3, "beside it, on the castle's: {}", on());
        // Over a floor that isn't the castle's, or itself the castle's: on it.
        for of in [[hit(tile, 1236), 0], [0, hit(m10, 6)]] {
            floors(of);
            assert!(on().distance(grace + UP * 0.05) < 1e-4, "{}", on());
        }
        assert_eq!(floor_at_grace(grace + UP * 50.0, |_| true), None, "nothing there yet");

        // In a flight: over the castle, first without the object.
        let stands = |s: &mut InGame, world: &[crate::testing::Plane]| {
            s.world(world);
            let f = s.m.flight.as_mut().unwrap();
            (f.entry, f.entry_next) = (None, 0.0);
            s.m.legacy_rest.clear();
            drone_to(s, Vec3::new(-30.0, 80.0, 105.0));
            s.frames(40);
            let f = s.m.flight.as_ref().unwrap();
            assert!(f.entry.is_some_and(|e| e.kind == EntryKind::Enter && e.key == 71001), "{:#?}", s.log);
            f.char_written.unwrap()
        };
        floors([hit(m10, 6), 0]);
        let there = stands(&mut s, &[floor(9.95)]);
        let beside = stands(&mut s, &[floor(9.95), object(there)]);
        assert!((level(there, beside) - 1.0).abs() < 1e-2 && (there.y - beside.y).abs() < 1e-3, "{there} {beside}");
        set_havok(&[]);
    }

    #[test]
    fn out_of_belurat_the_character_goes_to_its_measured_way_out_first() {
        let mut s = in_game("belurat-out");
        let (m20, tile) = (BlockId::from_parts(20, 0, 0, 0), BlockId::from_parts(61, 44, 43, 0));
        // Launched in the Realm of Shadow by Belurat's west side.
        let p = player();
        p.current_block_id = tile;
        (p.block_position.x, p.block_position.y, p.block_position.z) = (100.0, 470.0, 100.0);
        s.game.set_loaded(&[m20]);
        s.game.set_hit(((m20.0 as u32 as u64) << 32) | 3);
        s.f9();
        s.frames(5);
        let at = |x: f32, z: f32| Vec3::new(44.0 * 256.0 + 100.0 + x, 470.0, 43.0 * 256.0 + 100.0 + z);
        let g = |p: Vec3, flag: u32| maps::LegacyGrace { map: m20, pos: p, flag };
        let conv = maps::Legacy { block: m20, origin: at(0.0, 0.0), world: 61 };
        let f = s.m.flight.as_mut().unwrap();
        assert_eq!(f.world(), 61);
        f.legacy = legacy::Footprints::from_parts(vec![g(at(0.0, 0.0), 1), g(at(60.0, 0.0), 2), g(at(0.0, 60.0), 3)], &[conv], Vec::new());
        // West of it, past its margin, over nothing.
        s.world(&[]);
        drone_to(&mut s, Vec3::new(-200.0, 5.0, 0.0));
        s.frames(60);
        assert!(
            s.saw("legacy Anchor: the character goes to the way out of m20_00_00_00 at Vec3(11268.8, 476.6, 11107.6)"),
            "{:#?}",
            &s.log[s.log.len().saturating_sub(8)..]
        );
        assert_eq!(s.m.flight.as_ref().unwrap().entry.unwrap().key, legacy::EXIT_KEY);
        // It is a grace: beside the grace's own object, on the floor.
        use crate::testing::{HavokBody, MAP_LAYER, plane, set_havok};
        let shape = [0u8; 0x50];
        let of = [((m20.0 as u32 as u64) << 32) | 3, 0];
        set_havok(&of.map(|floor| Some(HavokBody { shape: shape.as_ptr() as usize, layer: MAP_LAYER, pos: Vec3::ZERO, rot: Quat::IDENTITY, moving: false, floor })));
        let mut stands = |world: &[crate::testing::Plane]| {
            s.world(world);
            s.frames(2);
            s.m.flight.as_ref().unwrap().char_written.unwrap()
        };
        let there = stands(&[floor(6.55)]);
        let beside = stands(&[floor(6.55), plane(there + UP * 0.05, Vec3::new(0.3, 1.0, 0.0)).on_body(1)]);
        assert!(((there - beside).with_y(0.0).length() - 1.0).abs() < 1e-2 && (there.y - beside.y).abs() < 1e-3, "{there} {beside}");
        set_havok(&[]);
        // Its overworld tile loads with the door on it: done there.
        s.game.set_loaded(&[m20, tile]);
        s.frames(5);
        assert!(s.saw("legacy Anchor: done at the grace"), "{:#?}", &s.log[s.log.len().saturating_sub(8)..]);
    }

    #[test]
    fn a_flight_from_the_storehouse_stays_on_its_floors_over_the_keep() {
        let mut s = in_game("storehouse");
        let (keep, storehouse) = (BlockId::from_parts(21, 0, 0, 0), BlockId::from_parts(21, 1, 0, 0));
        let hit = |m: BlockId| ((m.0 as u32 as u64) << 32) | 3;
        let p = player();
        p.current_block_id = BlockId::from_parts(61, 49, 47, 0);
        (p.block_position.x, p.block_position.y, p.block_position.z) = (0.0, 700.0, 0.0);
        s.game.set_loaded(&[keep, storehouse]);
        s.game.set_hit(hit(storehouse));
        s.f9();
        s.frames(5);
        // The keep's graces all around, 110 m further down.
        let at = |x: f32, z: f32| Vec3::new(49.0 * 256.0 + x, 590.0, 47.0 * 256.0 + z);
        let g = |p: Vec3, flag: u32| maps::LegacyGrace { map: keep, pos: p, flag };
        s.game.set_lit(&[1, 2, 3]);
        let conv = maps::Legacy { block: keep, origin: at(0.0, 0.0), world: 61 };
        s.m.flight.as_mut().unwrap().legacy =
            legacy::Footprints::from_parts(vec![g(at(-100.0, -100.0), 1), g(at(100.0, -100.0), 2), g(at(0.0, 100.0), 3)], &[conv], Vec::new());
        drone_to(&mut s, Vec3::new(28.0, 5.0, 0.0));
        s.frames(120);
        assert!(s.saw("legacy: the drone is over m21_00_00_00 (the character's collision: Hit 3 in m21_01_00_00)"), "{:#?}", s.log);
        assert!(!s.saw("the character goes to") && s.m.flight.as_ref().unwrap().touches > 0, "{:#?}", s.log);
        // Out of it, onto the overworld's ground: into the keep as ever.
        s.world(&[]);
        s.game.set_hit(hit(BlockId::from_parts(61, 49, 47, 0)));
        s.frames(30);
        assert!(s.saw("legacy Enter: the character goes to the lit grace of m21_00_00_00"), "{:#?}", s.log);
    }

    const KEEP: BlockId = BlockId(0x15000000);
    const STOREHOUSE: BlockId = BlockId(0x15010000);

    /// The character's collision: one of `m`'s.
    fn on(s: &mut InGame, m: BlockId) {
        s.game.set_hit(((m.0 as u32 as u64) << 32) | 3);
    }

    /// Launched on the storehouse's first floor, inside Shadow Keep, with
    /// both loaded and their graces lit: three of the keep's 110 m further
    /// down around it, one here and one 60 m up of the storehouse's.
    fn in_the_storehouse(test: &str) -> InGame {
        let mut s = in_game(test);
        let p = player();
        p.current_block_id = STOREHOUSE;
        let out = legacy::inner(STOREHOUSE).unwrap().out;
        // The storehouse's origin is tile 49,47's.
        let origin = Vec3::new(49.0 * 256.0, 0.0, 47.0 * 256.0);
        use eldenring::cs::{BonfireWarpParam, WorldMapLegacyConvParam};
        for (r, block) in s.game.set_param::<WorldMapLegacyConvParam>(&[1, 2]).into_iter().zip([0, 1]) {
            r.set_src_area_no(21);
            r.set_src_grid_x_no(block);
            r.set_dst_area_no(61);
            r.set_dst_grid_x_no(49);
            r.set_dst_grid_z_no(47);
        }
        let at = [(0, -100.0, -110.0, -100.0), (0, 100.0, -110.0, -100.0), (0, 0.0, -110.0, 100.0), (1, 4.0, 0.0, 0.0), (1, 0.0, 60.0, 20.0)];
        for (i, (r, (block, x, y, z))) in s.game.set_param::<BonfireWarpParam>(&[1, 2, 3, 4, 5]).into_iter().zip(at).enumerate() {
            let pos = out - origin + Vec3::new(x, y, z);
            r.set_area_no(21);
            r.set_grid_x_no(block);
            (r.set_pos_x(pos.x), r.set_pos_y(pos.y), r.set_pos_z(pos.z));
            r.set_eventflag_id(i as u32 + 1);
            r.set_bonfire_entity_id(21000 + i as u32);
        }
        s.game.set_lit(&[1, 2, 3, 4, 5]);
        s.game.set_loaded(&[KEEP, STOREHOUSE]);
        on(&mut s, STOREHOUSE);
        let local = out - origin;
        (p.block_position.x, p.block_position.y, p.block_position.z) = (local.x, local.y, local.z);
        s.f9();
        s.frames(5);
        let f = s.m.flight.as_ref().unwrap();
        assert!(f.home_block == Some(STOREHOUSE) && f.world() == 61, "{:?}", f.home_block);
        s
    }

    #[test]
    fn out_of_the_storehouse_and_back_in_the_character_stands_where_the_game_loads_each() {
        let mut s = in_the_storehouse("storehouse-out");
        // Out of its rooms, where the game has no more than the storehouse:
        // no ground under the drone until its first floor loads the keep.
        s.game.set_loaded(&[STOREHOUSE]);
        s.world(&[]);
        drone_to(&mut s, Vec3::new(-60.0, -80.0, -60.0));
        s.frames(60);
        assert!(s.saw("legacy Inner: the character goes to the floor that loads m21_00_00_00"), "{:#?}", s.log);
        s.world(&[floor(0.0)]);
        s.frames(3);
        assert!(s.saw("legacy: the floor there is found"), "{:#?}", s.log);
        s.game.set_loaded(&[STOREHOUSE, KEEP]);
        s.frames(3);
        assert!(s.saw("legacy Inner: done at the grace"), "{:#?}", s.log);
        // The keep's floors take a moment more.
        s.world(&[]);
        s.frames(45);
        s.world(&[floor(-110.0)]);
        s.frames(60);
        assert!(!s.saw("legacy Enter:"), "the keep's floor is under the drone: a touchdown");
        // In the keep; the storehouse is gone.
        on(&mut s, KEEP);
        s.game.set_loaded(&[KEEP]);
        s.frames(60);
        let touches = s.m.flight.as_ref().unwrap().touches;
        // Up into the storehouse's rooms again.
        drone_to(&mut s, Vec3::new(2.0, 62.0, 15.0));
        s.frames(10);
        assert!(s.saw("legacy Inner: the character goes to the floor that loads m21_01_00_00"), "{:#?}", s.log);
        s.game.set_loaded(&[KEEP, STOREHOUSE]);
        s.world(&[floor(50.0)]);
        s.frames(60);
        assert_eq!(s.m.flight.as_ref().unwrap().touches, touches, "its floors are streaming in");
        s.frames((INNER_SETTLE * 60.0) as usize);
        assert!(s.m.flight.as_ref().unwrap().touches > touches, "{:#?}", s.log);
        on(&mut s, STOREHOUSE);
        let steps = s.log.iter().filter(|l| l.contains("the character goes to")).count();
        s.frames(120);
        assert_eq!(s.log.iter().filter(|l| l.contains("the character goes to")).count(), steps, "in: no more steps");
    }

    #[test]
    fn y_from_the_keep_goes_back_into_the_storehouse() {
        let mut s = in_the_storehouse("storehouse-home");
        on(&mut s, KEEP);
        s.game.set_loaded(&[KEEP]);
        s.world(&[floor(-110.0)]);
        drone_to(&mut s, Vec3::new(-60.0, -100.0, -60.0));
        s.frames(30);
        // (Been there a moment ago: going home it is no reason to wait.)
        s.m.legacy_rest.push((EntryKind::Inner, legacy::INNER_KEY, log::elapsed() + INNER_REST));
        REQ_END_FLIGHT.store(true, Ordering::Relaxed);
        s.frames(20);
        assert!(s.saw("Y: back to the launch spot") && s.saw("not the launch spot's map yet"), "{:#?}", s.log);
        assert!(s.saw("legacy Inner: the character goes to the floor that loads m21_01_00_00"), "{:#?}", s.log);
        // It is there: a touchdown at the launch spot, over the keep's
        // outline, makes it the character's.
        let touches = s.m.flight.as_ref().unwrap().touches;
        s.game.set_loaded(&[KEEP, STOREHOUSE]);
        s.world(&[floor(0.0)]);
        s.frames(20);
        assert!(s.m.flight.as_ref().unwrap().touches > touches, "{:#?}", s.log);
        on(&mut s, STOREHOUSE);
        s.frames(60);
        assert!(s.saw("Y: the launch spot is loaded") && s.saw("FLIGHT ENDED (returned)"), "{:#?}", s.log);
    }

    #[test]
    fn y_from_inside_a_dungeon_goes_out_by_its_door_however_far_the_launch_spot_is() {
        let mut s = in_game("home-from-stormveil");
        // Launched in Limgrave, 830 m south of the castle's door.
        let (m10, home) = (BlockId::from_parts(10, 0, 0, 0), BlockId::from_parts(60, 40, 34, 0));
        let hit = |map: BlockId| (map.0 as u32 as u64) << 32 | 1;
        let p = player();
        p.current_block_id = home;
        (p.block_position.x, p.block_position.y, p.block_position.z) = (234.4, 216.6, 196.0);
        s.game.set_hit(hit(home));
        s.game.set_loaded(&[home]);
        s.f9();
        s.frames(5);
        let graces = [(10440.0, 71001), (10560.0, 71002)].map(|(x, flag)| maps::LegacyGrace { map: m10, pos: Vec3::new(x, 226.6, 9800.0), flag });
        s.m.flight.as_mut().unwrap().legacy = legacy::Footprints::from_parts(graces.to_vec(), &[], Vec::new());
        // In the castle, the land around it unloaded.
        s.game.set_hit(hit(m10));
        s.game.set_loaded(&[m10]);
        s.world(&[floor(0.0)]);
        drone_to(&mut s, Vec3::new(0.0, 30.0, 900.0));
        s.frames(30);
        // A way out that came to nothing an hour ago.
        s.m.legacy_rest.push((EntryKind::Anchor, -1, f64::MAX));
        s.world(&[]);
        REQ_END_FLIGHT.store(true, Ordering::Relaxed);
        s.frames(60);
        assert!(s.saw("Y: back to the launch spot (900 m away") && s.saw("not the launch spot's map yet"), "{:#?}", s.log);
        assert!(s.saw("legacy Anchor: the character goes to"), "{:#?}", s.log);
        assert!(s.m.legacy_rest.is_empty());
        // Its door is there: out, and 30 s for the launch spot from then on.
        let door = BlockId::from_parts(60, 41, 38, 0);
        s.game.set_loaded(&[m10, door]);
        s.frames(60);
        assert!(s.saw("legacy Anchor: done") && s.saw("legacy Exit: the character goes to the door of m10_00_00_00"), "{:#?}", s.log);
        s.m.flight.as_mut().unwrap().returning.as_mut().unwrap().since -= 25.0;
        s.game.set_hit(hit(door));
        s.frames(10);
        assert!(s.saw("legacy Exit: done"), "{:#?}", s.log);
        assert!(log::elapsed() - s.m.flight.as_ref().unwrap().returning.unwrap().since < 5.0);
        s.game.set_loaded(&[home]);
        s.world(&[floor(0.0)]);
        s.frames(60);
        assert!(s.saw("Y: the launch spot is loaded") && s.saw("FLIGHT ENDED (returned)"), "{:#?}", s.log);
    }

    #[test]
    fn y_from_the_land_goes_through_the_keep_by_the_door_inside_it() {
        let mut s = in_the_storehouse("storehouse-land");
        let tile = BlockId::from_parts(61, 48, 46, 0);
        on(&mut s, tile);
        s.game.set_loaded(&[tile, KEEP]);
        s.world(&[floor(-110.0)]);
        drone_to(&mut s, Vec3::new(-60.0, 0.0, -900.0));
        s.frames(30);
        REQ_END_FLIGHT.store(true, Ordering::Relaxed);
        s.frames(20);
        // Not to the keep's graces, though they are lit and near.
        assert!(s.saw("legacy Enter: the character goes to the door inside m21_00_00_00 at Vec3(12508.8, 614.0, 12098.2)"), "{:#?}", s.log);
        on(&mut s, KEEP);
        s.frames(20);
        assert!(s.saw("legacy Enter: done"), "{:#?}", s.log);
        assert!(s.saw("legacy Inner: the character goes to the floor that loads m21_01_00_00"), "{:#?}", s.log);
    }

    #[test]
    fn with_no_way_back_y_is_the_games_own_warp_to_a_grace_by_the_launch_spot() {
        let mut s = in_the_storehouse("storehouse-warp");
        s.m.sw.legacy_entry = false;
        on(&mut s, KEEP);
        s.game.set_loaded(&[KEEP]);
        s.world(&[]);
        drone_to(&mut s, Vec3::new(-60.0, -100.0, -60.0));
        REQ_END_FLIGHT.store(true, Ordering::Relaxed);
        s.frames(HOME_TIMEOUT as usize * 60 - 30);
        let gm = game::instance::<eldenring::cs::GameMan>().unwrap();
        assert!(!gm.warp_requested && s.flying());
        s.frames(60);
        assert!(gm.warp_requested && gm.move_map_target == STOREHOUSE && gm.initial_area_entity_id == 21003, "{:#?}", s.log);
        assert!(s.saw("the game takes the character to the grace 21003 in m21_01_00_00, 4 m from it"), "{:#?}", s.log);
        // The game did nothing with it: where the drone was, as ever.
        gm.warp_requested = false;
        s.world(&[floor(-110.0)]);
        s.frames(HOME_TIMEOUT as usize * 60 + 60);
        assert!(!gm.warp_requested && s.saw("landing"), "{:#?}", s.log);
    }

    #[test]
    fn y_out_of_the_ashen_capital_is_the_games_own_warp_at_once() {
        let mut s = in_game("ashen-home");
        // Launched on the overworld (at `in_game`'s m60_42_36), a lit grace
        // 30 m from there.
        let r = s.game.set_param::<eldenring::cs::BonfireWarpParam>(&[1]).pop().unwrap();
        (r.set_area_no(60), r.set_grid_x_no(42), r.set_grid_z_no(36));
        (r.set_pos_x(158.0), r.set_pos_z(128.0));
        (r.set_eventflag_id(76101), r.set_bonfire_entity_id(1042361951));
        s.game.set_lit(&[76101]);
        s.f9();
        s.frames(5);
        // In the capital, which the game keeps the character in.
        let ashen = BlockId::from_parts(11, 5, 0, 0);
        on(&mut s, ashen);
        s.game.set_loaded(&[ashen]);
        drone_to(&mut s, Vec3::new(300.0, 20.0, 0.0));
        REQ_END_FLIGHT.store(true, Ordering::Relaxed);
        s.frames(60);
        let gm = game::instance::<eldenring::cs::GameMan>().unwrap();
        assert!(gm.warp_requested && gm.move_map_target == BlockId::from_parts(60, 42, 36, 0) && gm.initial_area_entity_id == 1042361951, "{:#?}", s.log);
        assert!(s.saw("the game takes the character to the grace 1042361951 in m60_42_36_00, 30 m from it"), "{:#?}", s.log);
        // The loading screen takes its time; asked once.
        gm.warp_requested = false;
        s.frames(300);
        assert!(!gm.warp_requested && s.flying());
    }

    #[test]
    fn a_dungeon_asked_for_by_a_test_script_is_the_players_block_over_it() {
        let mut s = in_game("legacy-switch");
        stormveil_conversion(&mut s.game);
        let m10 = BlockId::from_parts(10, 0, 0, 0);
        // Stormveil's origin is 40,38's (-16, 70, 28): launched 100 m east.
        let p = player();
        p.current_block_id = BlockId::from_parts(60, 40, 38, 0);
        (p.block_position.x, p.block_position.y, p.block_position.z) = (84.0, 70.0, 28.0);
        s.m.sw.legacy = 10;
        s.f9();
        s.frames(5);
        assert!(s.saw("force block: m10_00_00_00 at local"), "{:#?}", &s.log[s.log.len().saturating_sub(8)..]);
        let p = player();
        assert!(p.current_block_id.0 == m10.0 && (p.block_position.x - 100.0).abs() < 1.0 && p.block_position.y.abs() < 1.0);
        // More than 800 m from it: the overworld's tile.
        s.world(&[floor(0.0)]);
        drone_to(&mut s, Vec3::new(900.0, 5.0, 0.0));
        s.frames(5);
        assert_eq!(player().current_block_id.area(), 60);
        // The dungeon under the character, whichever it is.
        s.m.sw.legacy = 0;
        s.m.sw.legacy_block = true;
        s.game.set_hit(((m10.0 as u32 as u64) << 32) | 3);
        drone_to(&mut s, Vec3::new(0.0, 5.0, 0.0));
        s.frames(5);
        assert_eq!(player().current_block_id.0, m10.0);
    }

    /// Every step of a flight, called straight (`task_main` asks for some of
    /// them only when they can be done).
    fn every_step(m: &mut Mod, api: &Api, at: Vec3) {
        let pc = pilot_config(api);
        m.repair(api);
        m.stand_in_start(25.0, "test");
        m.stand_in_end(5.0, &pc);
        m.enter_home(at, 1.0);
        m.goggles_off(api);
        m.back_to_the_drone(api);
        m.enter_home(at, 1.0);
        m.enter_pilot_view(api, at);
        m.camera_after_step();
        m.pilot_view_camera();
        m.stand_in_start(25.0, "test");
        m.request_pilot_view();
        m.enter_pilot_view(api, at);
        m.stand_in_start(0.0, "Y");
        m.request_return();
    }

    #[test]
    fn without_a_flight_none_of_its_steps_does_anything() {
        let mut s = in_game("no-flight");
        let api = s.m.api.unwrap();
        let (_, _) = (views(), listeners());
        every_step(&mut s.m, api, Vec3::ZERO);
        s.m.request_end(true);
        s.m.land_at(Vec3::ZERO, false);
        s.m.finish(api, "test");
        assert_eq!(crate::log::take_lines(), [""; 0]);
        assert!(!s.flying() && !PILOT_VIEW.load(Ordering::Relaxed) && !FLYING.load(Ordering::Relaxed));
        assert!(views().is_empty() && listeners().is_empty());
        drop(s);
        // Carried with the drone there is no one to put down at home.
        let mut s = InGame::launched("no-pilot");
        crate::log::take_lines();
        s.m.enter_home(Vec3::ZERO, 0.0);
        s.m.goggles_off(api);
        s.m.enter_pilot_view(api, Vec3::ZERO);
        assert_eq!(crate::log::take_lines(), [""; 0]);
        assert!(s.m.flight.as_ref().unwrap().standing_in() && !PILOT_VIEW.load(Ordering::Relaxed));
    }

    #[test]
    fn without_libfpv_the_game_goes_on_and_f9_does_nothing() {
        let mut s = in_game("no-libfpv");
        s.m = Mod::new(temp_dir("no-libfpv"), None);
        s.f9();
        REQ_PILOT_VIEW.store(true, Ordering::Relaxed);
        s.frames(10);
        assert!(!s.flying() && !s.m.fpv_ready && player().chr_ins.chr_flags1c5.enable_render());
        drop(s);
        // Gone in a flight (never): no step calls it, and the flight waits.
        for home in [false, true] {
            let mut s = if home { in_the_pilot_view("libfpv-gone-home") } else { InGame::launched("libfpv-gone") };
            let api = s.m.api.take();
            let _ = (views(), listeners());
            let ticks = s.m.flight.as_ref().unwrap().ticks;
            let slot = piece(Piece::Player);
            let main = unsafe { slot.replace(0) };
            s.frames(120);
            unsafe { slot.write(main) };
            s.frames(5);
            s.m.set_view(1);
            s.m.request_return();
            assert_eq!(s.m.flight.as_ref().unwrap().ticks, ticks);
            assert!(s.m.view == 0 && s.m.flight.as_ref().unwrap().returning.is_none());
            s.m.land_at(Vec3::ZERO, false);
            assert!(views().is_empty() && listeners().is_empty());
            s.m.api = api;
            s.frames(30);
            assert!(!s.flying() && player().chr_ins.chr_flags1c5.enable_render());
        }
    }

    type Tick = unsafe extern "C" fn(*mut fpv::fpv_drone, f32, *mut fpv_frame) -> fpv::fpv_result;
    thread_local! {
        /// The piece the game loses while libfpv's next tick runs, where it
        /// was, and the fake libfpv's own tick.
        static TAKE: std::cell::Cell<Option<Piece>> = const { std::cell::Cell::new(None) };
        static TAKEN: std::cell::Cell<Option<(*mut usize, usize)>> = const { std::cell::Cell::new(None) };
        static TICK: std::cell::Cell<Option<Tick>> = const { std::cell::Cell::new(None) };
    }

    unsafe extern "C" fn taking_tick(d: *mut fpv::fpv_drone, dt: f32, out: *mut fpv_frame) -> fpv::fpv_result {
        if let Some(p) = TAKE.take() {
            let at = piece(p);
            TAKEN.set(Some((at, unsafe { at.replace(0) })));
        }
        unsafe { TICK.get().unwrap()(d, dt, out) }
    }

    /// The flight still ends as ever, and the character is as before it.
    fn ends_well(s: &mut InGame, name: &str) {
        for _ in 0..40 {
            if s.m.flight.as_ref().is_some_and(|f| f.landing.is_none()) {
                REQ_TOGGLE_FLIGHT.store(true, Ordering::Relaxed);
            }
            s.frames(10);
            if !s.flying() {
                break;
            }
        }
        let why = format!("{name}: {:#?}", &s.log[s.log.len().saturating_sub(6)..]);
        assert!(!s.flying() && !FLYING.load(Ordering::Relaxed) && !PILOT_VIEW.load(Ordering::Relaxed), "{why}");
        let chr = &mut player().chr_ins;
        assert!(chr.chr_flags1c5.enable_render() && !chr.debug_flags.disabled_movement(), "{why}");
        assert!(!chr.debug_flags.disabled_hit() && !chr.chr_flags1c4.no_gravity(), "{why}");
        let ph = game::physics(chr).unwrap();
        assert!(!ph.gravity_disabled && ph.gravity_multiplier == 1.0, "{why}");
        let ctrl = game::deref_owned(&chr.chr_ctrl).unwrap();
        assert!(!ctrl.flags.disable_map_collision() && !ctrl.flags.disable_character_capsule_collision(), "{why}");
        assert!(!dbg_flags().unwrap().player_no_dead, "{why}");
    }

    const PIECES: [Piece; 9] = [
        Piece::Player,
        Piece::Physics,
        Piece::Data,
        Piece::Ctrl,
        Piece::Fall,
        Piece::Ride,
        Piece::Modules,
        Piece::Settings,
        Piece::Camera,
    ];

    #[test]
    fn a_piece_of_the_game_gone_in_the_middle_of_a_frame_breaks_nothing() {
        for p in PIECES {
            for home in [false, true] {
                let name = format!("gone-mid-frame-{p:?}-{home}");
                let mut s = in_game_with(&name, |api| {
                    TICK.set(Some(api.fpv_drone_tick));
                    api.fpv_drone_tick = taking_tick;
                });
                if home {
                    crate::testing::set_pilot(fpv::FPV_PILOT_STAND_IN | fpv::FPV_PILOT_POSE, STAND_IN_DISTANCE, STAND_IN_RETURN);
                }
                s.f9();
                s.frames(5);
                // There at each frame's start, gone from libfpv's tick on.
                let frames = |s: &mut InGame, v: Vec3, n: usize| {
                    drone(|f| f.velocity = v.to_array());
                    for _ in 0..n {
                        TAKE.set(Some(p));
                        s.frame();
                        if let Some((at, was)) = TAKEN.take() {
                            unsafe { at.write(was) };
                        }
                    }
                    drone(|f| f.velocity = [0.0; 3]);
                };
                // Out and back (the stand-in starts and ends), F, F again, Y.
                frames(&mut s, Vec3::new(15.0, 1.0, 0.0), 120);
                frames(&mut s, Vec3::new(-15.0, 0.0, 0.0), 120);
                for key in [&REQ_PILOT_VIEW, &REQ_PILOT_VIEW, &REQ_NEXT_VIEW, &REQ_END_FLIGHT] {
                    key.store(true, Ordering::Relaxed);
                    frames(&mut s, Vec3::ZERO, 60);
                }
                TAKE.set(None);
                ends_well(&mut s, &name);
            }
        }
    }

    #[test]
    fn a_step_of_the_flight_with_a_piece_of_the_game_gone_does_what_it_can() {
        for p in PIECES {
            for home in [false, true] {
                let name = format!("gone-step-{p:?}-{home}");
                let mut s = if home { stand_in_launch(&name, fpv::FPV_PILOT_STAND_IN | fpv::FPV_PILOT_POSE) } else { InGame::launched(&name) };
                s.fly(Vec3::new(0.0, 2.0, 2.0), 0.5);
                let api = s.m.api.unwrap();
                let at = piece(p);
                let was = unsafe { at.replace(0) };
                every_step(&mut s.m, api, Vec3::ZERO);
                unsafe { at.write(was) };
                ends_well(&mut s, &name);
            }
        }
    }

    #[test]
    fn each_step_works_without_the_games_debug_flags() {
        for home in [false, true] {
            let name = format!("no-flags-{home}");
            let mut s = if home { stand_in_launch(&name, fpv::FPV_PILOT_STAND_IN | fpv::FPV_PILOT_POSE) } else { InGame::launched(&name) };
            let api = s.m.api.unwrap();
            s.game.without::<eldenring::cs::WorldChrManDbgFlags>();
            every_step(&mut s.m, api, Vec3::ZERO);
            s.frames(120);
            assert!(s.saw("FLIGHT ENDED (returned)") && !s.flying(), "{:#?}", &s.log[s.log.len().saturating_sub(5)..]);
            let chr = &player().chr_ins;
            assert!(chr.chr_flags1c5.enable_render() && !chr.debug_flags.disabled_hit() && !chr.debug_flags.disabled_movement());
        }
    }

    #[test]
    fn a_launch_needs_a_living_character_and_a_camera() {
        for (p, why) in [
            (Piece::Player, "no player"),
            (Piece::Modules, "the character is dead"),
            (Piece::Data, "the character is dead"),
            (Piece::Physics, "no physics module"),
            (Piece::Camera, "no camera"),
        ] {
            let mut s = in_game(&format!("launch-without-{p:?}"));
            let api = s.m.api.unwrap();
            let at = piece(p);
            let was = unsafe { at.replace(0) };
            assert_eq!(s.m.launch(api, false).unwrap_err(), why);
            unsafe { at.write(was) };
            assert!(!s.flying() && !FLYING.load(Ordering::Relaxed));
        }
    }

    #[test]
    fn a_frame_without_the_character_or_its_physics_waits() {
        for p in [Piece::Player, Piece::Physics] {
            let mut s = InGame::launched(&format!("frame-without-{p:?}"));
            let api = s.m.api.unwrap();
            let ticks = s.m.flight.as_ref().unwrap().ticks;
            s.m.task_pre_shift();
            let offset = world::offset();
            let at = piece(p);
            let was = unsafe { at.replace(0) };
            s.m.fly(api, 1.0 / 60.0);
            s.m.task_post_shift();
            unsafe { at.write(was) };
            assert!(s.flying() && s.m.flight.as_ref().unwrap().ticks == ticks && world::offset() == offset);
        }
    }

    #[test]
    fn a_dismount_waits_for_the_characters_action_request() {
        let mut s = in_game("dismount-pieces");
        game::deref_owned(&modules().ride).unwrap().is_mounted = true;
        s.f9();
        let request = &mut modules().action_request as *mut _ as *mut usize;
        let asked = || game::deref_owned(&modules().action_request).unwrap().action_requests.rideoff();
        for at in [piece(Piece::Player), piece(Piece::Modules), request] {
            let was = unsafe { at.replace(0) };
            s.m.task_pre_behavior();
            unsafe { at.write(was) };
            assert!(!asked());
        }
        s.m.task_pre_behavior();
        assert!(asked());
    }

    #[test]
    fn what_the_game_doesnt_have_of_the_character_is_unknown() {
        let mut s = in_game("no-values");
        let chr = &mut player().chr_ins;
        assert!(player_hp(chr) == Some(500) && player_max_hp(chr).is_some());
        let turned = &mut game::physics(chr).unwrap().orientation;
        (turned.0, turned.1, turned.2, turned.3) = (0.0, 0.0, 0.0, 1.0);
        assert!(chr_yaw(chr).is_some_and(|y| (y.abs() - std::f32::consts::PI).abs() < 1e-5), "Havok's -Z");
        let without = |p: Piece, f: &mut dyn FnMut()| {
            let at = piece(p);
            let was = unsafe { at.replace(0) };
            f();
            unsafe { at.write(was) };
        };
        for p in [Piece::Data, Piece::Modules] {
            without(p, &mut || {
                set_player_hp(&mut player().chr_ins, 1);
                assert_eq!((player_hp(&player().chr_ins), player_max_hp(&player().chr_ins)), (None, None));
            });
        }
        assert_eq!(player_hp(&player().chr_ins), Some(500));
        without(Piece::Physics, &mut || assert_eq!(chr_yaw(&player().chr_ins), None));
        without(Piece::Player, &mut || p_block(BlockId::from_parts(60, 1, 1, 0), Vec3::ONE));
        assert_eq!(player().current_block_id.0, BlockId::from_parts(60, 42, 36, 0).0);
        // Its map unknown, its place in the overworld too.
        player().current_block_id = BlockId(-1);
        assert_eq!(player_global(player()), None);
        // The camera and the HUD: nothing to give back, nothing to give it to.
        let mut kept = saved(None, None);
        let mask = game::camera().unwrap().camera_mask;
        release_camera(&kept);
        hide_hud(false, &mut kept);
        assert_eq!(game::camera().unwrap().camera_mask, mask);
        let cw = cam_at(Vec3::new(1.0, 2.0, 3.0));
        without(Piece::Camera, &mut || write_camera(&cw));
        write_camera(&cw);
        assert_eq!(cam_axes(game::render_cam().unwrap()).3, cw.pos);
        s.game.without::<eldenring::cs::WorldChrMan>();
        release_camera(&kept);
        s.game.without::<eldenring::cs::CSCamera>();
        write_camera(&cw);
        crate::log::take_lines();
        // A flight marker with nothing in it.
        let dir = temp_dir("empty-marker");
        std::fs::write(flight_marker(&dir), "").unwrap();
        recover_interrupted_flight(&dir);
        assert!(!flight_marker(&dir).exists());
        assert_eq!(crate::log::take_lines(), ["an interrupted flight was found (): HUD option and flags restored"]);
    }

    #[test]
    fn a_world_shift_on_foot_moves_the_frame_too() {
        let mut s = in_game("shift-on-foot");
        let feet = world::to_fpv(s.feet());
        s.shift = Some(Vec3::new(-64.0, 0.0, 32.0));
        s.frame();
        assert!(s.saw("world shift by") && world::to_fpv(s.feet()).abs_diff_eq(feet, 1e-3));
        // The launch is where the character stands.
        s.f9();
        s.frames(5);
        assert!(s.flying() && (s.drone_at() - feet).length() < 3.0, "{:?} by {feet:?}", s.drone_at());
        world::reset();
    }

    #[test]
    fn materials_are_logged_three_hundred_times() {
        let mut s = in_game("materials");
        let ph = game::physics(&player().chr_ins).unwrap();
        for m in 0..310 {
            ph.material_info.hit_material = 1 + m % 7;
            s.frame();
        }
        assert_eq!(s.log.iter().filter(|l| l.starts_with("material ")).count(), 300);
        assert_eq!(s.m.last_material, 1 + 309 % 7);
    }

    #[test]
    fn an_action_of_libfpvs_menu_that_isnt_the_mods_does_nothing() {
        let mut s = in_game("other-action");
        crate::testing::overlay_action(ACTION_TOGGLE_FLIGHT + 1);
        s.frames(3);
        assert!(!s.flying() && !s.saw("launch"));
    }

    #[test]
    fn f9_during_the_landing_changes_nothing() {
        let mut s = InGame::launched("f9-landing");
        s.fly(Vec3::new(0.0, 2.0, 4.0), 1.0);
        s.f9();
        let target = s.m.flight.as_ref().unwrap().landing.as_ref().unwrap().target;
        s.f9();
        assert_eq!(s.m.flight.as_ref().unwrap().landing.as_ref().unwrap().target, target);
        s.frames(25);
        assert!(!s.flying() && s.log.iter().filter(|l| l.starts_with("FLIGHT ENDED")).count() == 1);
        assert_eq!(s.log.iter().filter(|l| l.starts_with("END requested")).count(), 1);
    }

    #[test]
    fn a_floors_material_counts_once_the_character_touched_the_ground() {
        let mut s = in_game("early-material");
        game::physics(&player().chr_ins).unwrap().material_info.hit_material = 7;
        s.m.sw.touch_reach = 0.0;
        s.f9();
        s.fly(Vec3::new(0.0, 3.0, 0.0), 1.0);
        let f = s.m.flight.as_ref().unwrap();
        assert!(f.touch_last.is_none() && f.ground.is_none(), "where it stood before the launch");
    }

    #[test]
    fn a_touchdown_whose_ground_unloads_leaves_the_character_with_the_drone() {
        let mut s = InGame::launched("touch-no-ground");
        s.fly(Vec3::new(0.0, 5.0, 0.0), 1.0);
        s.m.flight.as_mut().unwrap().touch_left = 3;
        s.frame();
        assert!(s.feet().y < 0.1, "down on the ground: {:?}", s.feet());
        s.world(&[]);
        s.frame();
        let f = s.m.flight.as_ref().unwrap();
        assert!(f.touch_left == 1 && !f.collide && !f.touch_gravity);
        assert!((s.feet() - f.drone_havok).length() < 2.0, "{:?}", s.feet());
    }

    #[test]
    fn a_touchdown_is_on_what_the_character_can_stand_on() {
        let mut s = InGame::launched("touch-coarse");
        s.fly(Vec3::new(0.0, 8.0, 0.0), 1.0);
        let mut feet = |walk: &[crate::testing::Plane]| {
            crate::testing::set_walk(walk);
            s.m.flight.as_mut().unwrap().touch_left = 1;
            s.frame();
            s.feet().y
        };
        let ground = feet(&[]);
        assert!(ground.abs() < 0.1, "{ground}");
        for (coarse, on) in [(2.7, 2.7), (-2.0, -2.0), (-5.0, 0.0)] {
            let y = feet(&[floor(coarse)]);
            assert!((y - on - ground).abs() < 0.05, "a coarse roof at {coarse} m: {y}");
        }
        crate::testing::set_walk(&[]);
    }

    #[test]
    fn falls_are_reset_each_time_and_logged_five_times() {
        let mut s = InGame::launched("falls");
        for _ in 0..8 {
            game::physics(&player().chr_ins).unwrap().is_falling = true;
            s.frame();
            assert!(!game::physics(&player().chr_ins).unwrap().is_falling);
        }
        assert_eq!(s.m.flight.as_ref().unwrap().falls_reset, 8);
        assert_eq!(s.log.iter().filter(|l| l.starts_with("the character was falling")).count(), 5);
    }

    #[test]
    fn a_character_that_leaves_the_pilot_view_on_no_known_map_keeps_the_launchs() {
        let mut s = in_the_pilot_view("pilot-no-map");
        let home = s.m.flight.as_ref().unwrap().home_block;
        assert!(home.is_some());
        player().current_block_id = BlockId(-1);
        REQ_PILOT_VIEW.store(true, Ordering::Relaxed);
        s.frame();
        assert!(s.saw("F: back to the drone"));
        assert_eq!(s.m.flight.as_ref().unwrap().home_block.map(|b| b.0), home.map(|b| b.0));
        drop(s);
        // The same as the stand-in starts.
        let mut s = stand_in_launch("stand-in-no-map", fpv::FPV_PILOT_STAND_IN);
        player().current_block_id = BlockId(-1);
        s.fly(Vec3::new(15.0, 0.0, 0.0), 2.0);
        assert!(s.saw("stand-in: started (the distance"));
        assert_eq!(s.m.flight.as_ref().unwrap().home_block.map(|b| b.0), home.map(|b| b.0));
    }

    #[test]
    fn off_the_overworlds_grid_the_last_block_stays_forced() {
        let mut s = in_game("off-the-grid");
        // The block alone, not the character's origin.
        s.m.sw.origin_override = false;
        let own = player().chr_ins.block_origin_override.0;
        s.f9();
        s.fly(Vec3::new(0.0, 2.0, 0.0), 1.0);
        let before = s.m.flight.as_ref().unwrap().forced.unwrap();
        // 12 km west: past the map's first tile.
        drone_to(&mut s, Vec3::new(-12_000.0, 5.0, 0.0));
        let f = s.m.flight.as_ref().unwrap();
        assert_eq!((f.forced.unwrap().0.0, f.forced.unwrap().1), (before.0.0, before.1));
        assert_eq!((player().current_block_id.0, player().chr_ins.block_origin_override.0), (before.0.0, own));
    }

    #[test]
    fn a_grace_with_no_floor_is_given_up_and_rested() {
        let mut s = at_stormveil("stormveil-no-floor");
        s.world(&[]);
        s.fly(Vec3::new(0.0, 5.0, 40.0), 2.5);
        assert!(s.saw("legacy Door: the character goes to the door of m10_00_00_00"), "{:#?}", s.log);
        s.frames(60 * 8);
        assert!(s.saw("legacy Door: nothing at"), "{:#?}", &s.log[s.log.len() - 10..]);
        assert!(!s.m.legacy_rest.is_empty());
    }

    #[test]
    fn a_flight_launches_carries_the_character_and_lands_under_the_drone() {
        let mut s = in_game("flight-basic");
        assert!(s.m.fpv_ready, "libfpv set up at the first frame in game");
        s.f9();
        assert!(s.m.flight.is_some() && FLYING.load(Ordering::Relaxed));
        s.frame();
        let chr = &game::main_player().unwrap().chr_ins;
        assert!(!chr.chr_flags1c5.enable_render(), "the character is hidden");
        // Up and away north for 2 s.
        drone(|f| f.velocity = [0.0, 3.0, 5.0]);
        s.frames(120);
        let d = Vec3::from_array(drone(|f| f.position));
        assert!(d.y > 4.0 && d.z > 8.0, "{d:?}");
        drone(|f| f.velocity = [0.0; 3]);
        s.f9();
        s.frames(25);
        assert!(s.m.flight.is_none() && !FLYING.load(Ordering::Relaxed));
        let feet = s.feet();
        assert!((feet - Vec3::new(d.x, 0.05, d.z)).length() < 0.5, "on the ground under the drone: {feet:?}");
        assert!(game::main_player().unwrap().chr_ins.chr_flags1c5.enable_render(), "shown again");
    }

    #[test]
    fn entry_steps_wait_longer_for_doors_and_anchors() {
        assert_eq!(EntryKind::Enter.waits(), (1.0, 3.0));
        assert_eq!(EntryKind::Exit.waits(), (1.0, 3.0));
        // The floors that do: the dungeon's going in, the land's going out,
        // either at a way out.
        let (castle, other, land, shadow) = (BlockId::from_parts(10, 0, 0, 0), BlockId::from_parts(11, 0, 0, 0), BlockId::from_parts(60, 40, 38, 0), BlockId::from_parts(61, 40, 38, 0));
        let on = |k: EntryKind| [castle, other, land, shadow].map(|b| k.stands_on(b, castle, 60));
        assert_eq!(on(EntryKind::Exit), [false, false, true, false]);
        assert_eq!(on(EntryKind::Anchor), [true, false, true, false]);
        for k in [EntryKind::Enter, EntryKind::Door, EntryKind::Inner] {
            assert_eq!(on(k), [true, false, false, false]);
        }
        assert_eq!(EntryKind::Anchor.waits(), (2.5, 4.0));
        assert_eq!(EntryKind::Door.waits(), (6.0, 6.0));
        for k in [EntryKind::Enter, EntryKind::Door, EntryKind::Anchor, EntryKind::Exit] {
            let (on_floor, all) = k.waits();
            assert!(on_floor <= all, "{k:?}");
        }
    }

    #[test]
    fn places_that_failed_rest_ten_minutes_doors_twenty_seconds() {
        assert_eq!(EntryKind::Door.rest(), 20.0);
        assert_eq!(EntryKind::Enter.rest(), 600.0);
        assert_eq!(EntryKind::Anchor.rest(), 600.0);
    }

    #[test]
    fn a_drone_through_the_ground_is_caught() {
        let _g = globals();
        set_world(&[floor(0.0)]);
        let (t, n) = crossed_surface(Vec3::new(0.0, 1.0, 0.0), Vec3::new(0.0, -1.0, 0.0)).unwrap();
        assert!((t - 1.0).abs() < 1e-3);
        assert!(n.abs_diff_eq(Vec3::Y, 1e-3));
    }

    #[test]
    fn moves_in_the_open_cross_nothing() {
        let _g = globals();
        set_world(&[floor(0.0)]);
        assert!(crossed_surface(Vec3::new(0.0, 2.0, 0.0), Vec3::new(1.0, 1.0, 0.0)).is_none());
        assert!(crossed_surface(Vec3::new(0.0, 1.0, 0.0), Vec3::new(0.0, 1.001, 0.0)).is_none(), "too short to check");
        assert!(crossed_surface(Vec3::new(0.0, 30.0, 0.0), Vec3::new(0.0, -30.0, 0.0)).is_none(), "a teleport, not a move");
    }

    #[test]
    fn a_spot_near_a_wall_moves_half_a_metre_off_it_and_no_further() {
        for x in [0.02f32, 0.05, 0.3, 0.49] {
            set_world(&[floor(0.0), plane(Vec3::ZERO, Vec3::X)]);
            for side in [1.0, -1.0] {
                let h = clear_of_walls(Vec3::new(x * side, 0.2, 0.0), 0.5);
                assert!(h.abs_diff_eq(Vec3::new(0.5 * side, 0.5, 0.0), 1e-3), "{x} from the wall: {h:?}");
            }
        }
        // A corner: off both walls, and one that is at an angle to the rays.
        set_world(&[plane(Vec3::ZERO, Vec3::X), plane(Vec3::ZERO, Vec3::Z)]);
        let h = clear_of_walls(Vec3::new(0.1, 5.0, 0.2), 0.5);
        assert!(h.abs_diff_eq(Vec3::new(0.5, 5.0, 0.5), 1e-3), "{h:?}");
        let n = Vec3::new(1.0, 0.0, 0.4).normalize();
        set_world(&[plane(Vec3::ZERO, n)]);
        let off = clear_of_walls(n * 0.05, 0.5).dot(n);
        assert!((0.45..0.6).contains(&off), "{off}");
        set_world(&[]);
        assert_eq!(clear_of_walls(Vec3::ONE, 0.5), Vec3::ONE);
    }

    #[test]
    fn a_spot_between_two_walls_goes_half_way_between_them() {
        // F05, 2026-12-26: R put a drone wedged between two walls behind one.
        for cm in (10..100).step_by(5) {
            let gap = cm as f32 / 100.0;
            for at in [0.02, gap * 0.3, gap * 0.5, gap - 0.02] {
                set_world(&[plane(Vec3::ZERO, Vec3::Z), plane(Vec3::Z * gap, -Vec3::Z)]);
                let h = clear_of_walls(Vec3::new(3.0, 9.0, at), 0.5);
                assert!((h.z - gap / 2.0).abs() < 0.01, "{at} m into a gap of {gap} m: {h:?}");
                // Between a floor and a ceiling the same.
                set_world(&[floor(0.0), floor(gap)]);
                let h = clear_of_walls(Vec3::new(3.0, at, 9.0), 0.5);
                assert!((h.y - gap / 2.0).abs() < 0.01, "{at} m over the floor of {gap} m: {h:?}");
            }
        }
        set_world(&[]);
    }

    #[test]
    fn the_near_plane_follows_the_closest_surface() {
        let (r, u, f) = (Vec3::X, Vec3::Y, Vec3::Z);
        let fov = 90f32.to_radians();
        set_world(&[]);
        assert_eq!(near_plane(Vec3::ZERO, r, u, f, fov, 16.0 / 9.0), 0.05);
        set_world(&[plane(Vec3::new(0.0, 0.0, 0.1), -Vec3::Z)]);
        assert!((near_plane(Vec3::ZERO, r, u, f, fov, 16.0 / 9.0) - 0.08).abs() < 1e-4);
        set_world(&[plane(Vec3::new(0.0, 0.0, 0.4), -Vec3::Z)]);
        assert_eq!(near_plane(Vec3::ZERO, r, u, f, fov, 16.0 / 9.0), 0.2);
        set_world(&[plane(Vec3::new(0.0, 0.0, 0.004), -Vec3::Z)]);
        assert_eq!(near_plane(Vec3::ZERO, r, u, f, fov, 16.0 / 9.0), 0.01);
        // On the surface itself.
        set_world(&[plane(Vec3::ZERO, -Vec3::Z)]);
        assert_eq!(near_plane(Vec3::ZERO, r, u, f, fov, 16.0 / 9.0), 0.01);
        // A camera with no direction (never) has nothing before it.
        assert_eq!(near_plane(Vec3::ZERO, r, u, Vec3::ZERO, 0.0, 1.0), 0.05);
    }

    #[test]
    fn the_line_of_sight_camera_looks_from_the_pilot_at_the_drone() {
        let f = frame_at(Vec3::new(0.0, 5.0, 10.0));
        let eye = Vec3::new(0.0, PILOT_EYE, 0.0);
        let c = los_camera(&f, eye);
        let (fwd, right, up) = (Vec3::from_array(c.forward), Vec3::from_array(c.right), Vec3::from_array(c.up));
        assert!(fwd.abs_diff_eq((Vec3::new(0.0, 5.0, 10.0) - eye).normalize(), 1e-5));
        assert!(right.y.abs() < 1e-5, "level");
        assert!(fwd.dot(right).abs() < 1e-5 && fwd.dot(up).abs() < 1e-5 && up.y > 0.0);
        assert_eq!(c.position, eye.to_array());
        assert_eq!((c.fov_y_degrees, c.distortion_k1, c.distortion_zoom), (50.0, 0.0, 1.0));
    }

    #[test]
    fn the_line_of_sight_view_is_libfpvs_pilot_view_heard_from_home() {
        let _g = globals();
        let api: &'static Api = Box::leak(Box::new(crate::testing::recording_api()));
        let mut m = Mod::new(temp_dir("los-pilot-view"), Some(api));
        m.set_view(1);
        m.set_view(2);
        assert_eq!(views(), vec![fpv::FPV_VIEW_CHASE, fpv::FPV_VIEW_PILOT]);
        m.set_view(0);
        assert_eq!(views(), vec![fpv::FPV_VIEW_FPV]);
    }

    #[test]
    fn in_the_line_of_sight_view_libfpv_hears_from_home_each_frame() {
        let mut s = InGame::launched("los-listener");
        s.m.set_view(2);
        let _ = (views(), listeners());
        s.fly(Vec3::new(0.0, 0.0, 10.0), 0.5);
        let heard = listeners();
        assert!(heard.len() >= 25 && heard.iter().all(|l| l.is_some()), "{heard:?}");
        let home = s.m.flight.as_ref().map(|f| f.home + UP * PILOT_EYE).unwrap();
        assert!(heard.iter().flatten().all(|(p, _)| Vec3::from_array(*p).abs_diff_eq(home, 1e-4)));
        // In the other views too (the player can choose to hear it from the
        // pilot there), facing as at the launch.
        s.m.flight.as_mut().unwrap().pilot_yaw = 0.5;
        for view in [0, 1] {
            s.m.set_view(view);
            s.frames(3);
            let heard = listeners();
            assert_eq!(heard.len(), 3, "{heard:?}");
            let (p, q) = heard[2].unwrap();
            assert!(Vec3::from_array(p).abs_diff_eq(home, 1e-4));
            assert!((Quat::from_array(q) * Vec3::Z).abs_diff_eq(Vec3::new(0.5f32.sin(), 0.0, 0.5f32.cos()), 1e-5));
        }
        s.m.set_view(2);
        s.f9();
        s.frames(120);
        assert!(!s.flying());
        assert_eq!(listeners().last(), Some(&None), "cleared at the end");
    }

    #[test]
    fn the_listener_is_the_cameras_position_and_turn() {
        let f = frame_at(Vec3::new(10.0, 5.0, 0.0));
        let eye = Vec3::new(0.0, PILOT_EYE, 0.0);
        let c = los_camera(&f, eye);
        let (p, r) = listener_of(&c);
        let q = Quat::from_array(r);
        assert_eq!(p, eye.to_array());
        assert!((q * Vec3::Z).abs_diff_eq(Vec3::from_array(c.forward), 1e-5));
        assert!((q * Vec3::X).abs_diff_eq(Vec3::from_array(c.right), 1e-5));
        assert!((q * Vec3::Y).abs_diff_eq(Vec3::from_array(c.up), 1e-5));
    }

    #[test]
    fn the_chase_view_keeps_libfpvs_fov() {
        let _g = globals();
        set_world(&[]);
        let mut f = frame_at(Vec3::new(0.0, 5.0, 0.0));
        f.chase_camera.fov_y_degrees = 75.0;
        f.chase_camera.position = [0.0, 6.0, -2.0];
        f.chase_camera.forward = [0.0, 0.0, 1.0];
        f.chase_camera.right = [1.0, 0.0, 0.0];
        f.chase_camera.up = [0.0, 1.0, 0.0];
        let (cw, cam) = camera_from_frame(&f, 1, Vec3::ZERO);
        assert!((cw.fov - 75f32.to_radians()).abs() < 1e-5);
        assert_eq!(cam.position, [0.0, 6.0, -2.0]);
        assert_eq!(cw.pos, Vec3::new(0.0, 6.0, -2.0));
        assert_eq!(cw.near, 0.05);
    }

    #[test]
    fn the_fpv_view_without_lens_keeps_the_cameras_fov() {
        let _g = globals();
        set_world(&[]);
        let mut f = frame_at(Vec3::ZERO);
        f.camera.fov_y_degrees = 100.0;
        f.camera.forward = [0.0, 0.0, 1.0];
        f.camera.right = [1.0, 0.0, 0.0];
        f.camera.up = [0.0, 1.0, 0.0];
        f.camera.distortion_zoom = 1.0;
        let (cw, _) = camera_from_frame(&f, 0, Vec3::ZERO);
        assert!((cw.fov - 100f32.to_radians()).abs() < 1e-5);
        let (los, _) = camera_from_frame(&f, 2, Vec3::new(0.0, 0.0, -5.0));
        assert!((los.fov - 50f32.to_radians()).abs() < 1e-5);
    }

    #[test]
    fn with_the_lens_the_fpv_view_widens_to_what_the_lens_shows_at_the_games_aspect() {
        let _g = globals();
        set_world(&[]);
        let mut f = frame_at(Vec3::ZERO);
        f.camera.fov_y_degrees = 100.0;
        (f.camera.forward, f.camera.right, f.camera.up) = ([0.0, 0.0, 1.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]);
        (f.camera.distortion_k1, f.camera.distortion_zoom, f.camera.aspect_hint) = (0.2, 1.0, 4.0 / 3.0);
        // libfpv's FOV is for a 4:3 picture; the game's is 16:9 (no camera:
        // its default): the barrel lens bends its edge in further.
        let (cw, _) = camera_from_frame(&f, 0, Vec3::ZERO);
        let edge = |a: f32| 1.0 + 0.2 / (1.0 + a * a);
        let want = 2.0 * ((50f32.to_radians()).tan() * edge(4.0 / 3.0) / edge(16.0 / 9.0)).atan();
        assert!((cw.fov - want).abs() < 1e-5 && cw.fov > 100f32.to_radians(), "{} vs {want}", cw.fov);
        // Without a hint: the game's own aspect, nothing to widen.
        f.camera.aspect_hint = 0.0;
        assert!((camera_from_frame(&f, 0, Vec3::ZERO).0.fov - 100f32.to_radians()).abs() < 1e-5);
        // With the video feed's resolution effect libfpv's FOV is exact.
        f.camera.aspect_hint = 4.0 / 3.0;
        f.video_feed.flags = fpv::FPV_VIDEO_FEED_RESOLUTION;
        assert!((camera_from_frame(&f, 0, Vec3::ZERO).0.fov - 100f32.to_radians()).abs() < 1e-5);
    }

    #[test]
    fn still_reports_list_motors_and_nearby_surfaces() {
        let mut f = frame_at(Vec3::ZERO);
        f.motors[0].rpm = 12345.0;
        set_world(&[]);
        let open = still_report(&f, Vec3::new(0.0, 0.5, 0.0));
        assert!(open.starts_with("STILL: up"));
        assert_eq!(open.matches(" rpm ").count(), 4);
        assert!(open.contains("12345 rpm"));
        assert!(open.ends_with(" rays"));
        set_world(&[floor(0.0)]);
        let near = still_report(&f, Vec3::new(0.0, 0.5, 0.0));
        assert!(near.len() > open.len(), "the floor shows: {near}");
    }

    #[test]
    fn a_return_waits_for_the_launch_spots_ground() {
        let feet = Vec3::new(10.0, 50.0, -3.0);
        assert_eq!(home_step(0.2, HOME_TIMEOUT, feet, Some(feet)), HomeStep::Wait, "not before the shortest wait");
        assert_eq!(home_step(3.0, HOME_TIMEOUT, feet, None), HomeStep::Wait, "not loaded yet");
        assert_eq!(home_step(0.6, HOME_TIMEOUT, feet, Some(feet - UP * 0.3)), HomeStep::Land(feet - UP * 0.25));
    }

    #[test]
    fn a_return_ignores_ground_far_from_the_feet() {
        let feet = Vec3::new(0.0, 50.0, 0.0);
        // a cave roof above or a floor far below: not the launch spot's ground
        assert_eq!(home_step(5.0, HOME_TIMEOUT, feet, Some(feet - UP * (HOME_REACH + 0.5))), HomeStep::Wait);
        assert_eq!(home_step(5.0, HOME_TIMEOUT, feet, Some(feet + UP * (HOME_REACH + 0.5))), HomeStep::Wait);
    }

    #[test]
    fn a_return_gives_up_after_the_longest_wait() {
        let feet = Vec3::ZERO;
        assert_eq!(home_step(HOME_TIMEOUT, HOME_TIMEOUT, feet, None), HomeStep::GiveUp);
        assert_eq!(home_step(0.5, HOME_MIN_WAIT, feet, None), HomeStep::GiveUp);
        assert_eq!(home_step(HOME_TIMEOUT + 1.0, HOME_TIMEOUT, feet, Some(feet)), HomeStep::Land(feet + UP * 0.05), "ground still wins");
    }

    #[test]
    fn a_dungeon_launch_spot_needs_the_character_in_that_dungeon() {
        let stormveil = BlockId::from_parts(10, 0, 0, 0);
        assert!(home_map_ready(Some(stormveil), BlockId::from_parts(10, 0, 0, 0)));
        assert!(!home_map_ready(Some(stormveil), BlockId::from_parts(60, 10, 9, 2)), "the castle's overworld stand-in");
        assert!(!home_map_ready(Some(stormveil), BlockId::from_parts(10, 1, 0, 0)), "another map of area 10");
        assert!(!home_map_ready(Some(stormveil), BlockId::from_parts(255, 255, 255, 255)));
    }

    #[test]
    fn an_overworld_launch_spot_needs_the_character_out_of_dungeons() {
        let limgrave = BlockId::from_parts(60, 42, 36, 0);
        assert!(home_map_ready(Some(limgrave), BlockId::from_parts(60, 43, 37, 0)));
        assert!(home_map_ready(Some(limgrave), BlockId::from_parts(61, 46, 40, 0)));
        assert!(home_map_ready(Some(limgrave), BlockId::from_parts(255, 255, 255, 255)), "no collision yet");
        assert!(!home_map_ready(Some(limgrave), BlockId::from_parts(10, 0, 0, 0)), "still in Stormveil");
        assert!(home_map_ready(None, BlockId::from_parts(60, 43, 37, 0)), "an unknown launch block: the overworld");
    }

    #[test]
    fn the_flight_marker_sits_next_to_the_dll() {
        let dir = std::path::Path::new(r"C:\mods\libfpv");
        assert_eq!(flight_marker(dir), dir.join("libfpv_eldenring.flight"));
    }

    fn entry(kind: EntryKind, started: f64, floor: Option<f64>) -> Entry {
        Entry { map: BlockId(0x0E00_0000), kind, grace: Vec3::ZERO, key: 7, started, floor }
    }

    #[test]
    fn an_entry_is_done_when_the_game_did_its_part() {
        let e = entry(EntryKind::Enter, 0.0, None);
        assert_eq!(entry_check(&e, true, 100.0, None, true), EntryCheck::Done);
        // Done wins over every wait.
        assert_eq!(entry_check(&e, true, 0.1, Some(0.0), true), EntryCheck::Done);
    }

    #[test]
    fn an_entry_waits_on_the_floor_then_gives_up() {
        let e = entry(EntryKind::Enter, 10.0, Some(10.5));
        assert_eq!(entry_check(&e, false, 11.4, None, false), EntryCheck::Wait);
        assert_eq!(entry_check(&e, false, 11.6, None, false), EntryCheck::GiveUp(600.0));
        // No floor found: the whole wait.
        let e = entry(EntryKind::Enter, 10.0, None);
        assert_eq!(entry_check(&e, false, 12.9, None, false), EntryCheck::Wait);
        assert_eq!(entry_check(&e, false, 13.1, None, false), EntryCheck::GiveUp(600.0));
    }

    #[test]
    fn an_entry_keeps_waiting_while_the_dungeon_settles_after_its_door() {
        let e = entry(EntryKind::Enter, 10.0, Some(10.2));
        // The door loaded the dungeon at 9.0: no giving up before 15.0.
        assert_eq!(entry_check(&e, false, 14.9, Some(9.0), false), EntryCheck::Wait);
        assert_eq!(entry_check(&e, false, 15.1, Some(9.0), false), EntryCheck::GiveUp(600.0));
        // A door long ago doesn't hold anything.
        assert_eq!(entry_check(&e, false, 11.3, Some(1.0), false), EntryCheck::GiveUp(600.0));
    }

    #[test]
    fn an_entry_on_the_overworlds_floor_waits_at_every_grace_then_comes_back_soon() {
        // No door: on the overworld's floor the entry stays under way
        // (F17: in at its second or third grace, or the retry).
        let e = entry(EntryKind::Enter, 0.0, Some(0.1));
        assert_eq!(entry_check(&e, false, 2.0, None, true), EntryCheck::Wait);
        assert_eq!(entry_check(&e, false, 5.9, None, true), EntryCheck::Wait);
        assert_eq!(entry_check(&e, false, 6.1, None, true), EntryCheck::GiveUp(ENTER_RETRY));
        // Off the overworld's floor (an object, the dungeon's own): the
        // usual waits and the long rest.
        assert_eq!(entry_check(&e, false, 2.0, None, false), EntryCheck::GiveUp(EntryKind::Enter.rest()));
        // Other steps don't wait for the dungeon's floor.
        let e = entry(EntryKind::Exit, 0.0, Some(0.1));
        assert_eq!(entry_check(&e, false, 2.0, None, true), EntryCheck::GiveUp(EntryKind::Exit.rest()));
    }

    #[test]
    fn other_steps_ignore_the_door_settling_and_the_quick_retry() {
        for (kind, give_up_at) in [(EntryKind::Anchor, 2.6), (EntryKind::Exit, 1.1), (EntryKind::Door, 6.1)] {
            let e = entry(kind, 0.0, Some(0.0));
            assert_eq!(entry_check(&e, false, give_up_at - 0.2, Some(0.0), true), EntryCheck::Wait, "{kind:?}");
            assert_eq!(entry_check(&e, false, give_up_at, Some(0.0), true), EntryCheck::GiveUp(kind.rest()), "{kind:?}");
        }
    }

    fn spot(x: f32, y: f32, z: f32, key: i64) -> Spot {
        (BlockId(0x0E00_0000), Vec3::new(x, y, z), key, 0)
    }

    #[test]
    fn spots_are_tried_nearest_first_on_the_level() {
        let dg = Vec3::new(0.0, 100.0, 0.0);
        let r = rank_spots(vec![spot(50.0, 100.0, 0.0, 1), spot(0.0, 0.0, 10.0, 2), spot(-30.0, 120.0, 0.0, 3)], EntryKind::Door, dg, EXIT_REACH, &[]);
        assert_eq!(r.iter().map(|c| c.1.2).collect::<Vec<_>>(), vec![2, 3, 1]);
        assert!((r[0].0 - 10.0).abs() < 1e-4, "height doesn't count");
    }

    #[test]
    fn resting_spots_are_skipped_for_their_own_step_only() {
        let dg = Vec3::ZERO;
        let rests = [(EntryKind::Enter, 1i64, 999.0)];
        let spots = vec![spot(1.0, 0.0, 0.0, 1), spot(2.0, 0.0, 0.0, 2)];
        let keys = |k| rank_spots(spots.clone(), k, dg, EXIT_REACH, &rests).iter().map(|c| c.1.2).collect::<Vec<_>>();
        assert_eq!(keys(EntryKind::Enter), vec![2]);
        assert_eq!(keys(EntryKind::Anchor), vec![1, 2]);
    }

    #[test]
    fn entries_skip_graces_far_up_or_down() {
        let dg = Vec3::new(0.0, 500.0, 0.0);
        let spots = vec![spot(5.0, 500.0 - ENTRY_HEIGHT - 1.0, 0.0, 1), spot(9.0, 500.0 + ENTRY_HEIGHT - 1.0, 0.0, 2)];
        assert_eq!(rank_spots(spots.clone(), EntryKind::Enter, dg, EXIT_REACH, &[]).len(), 1);
        // Other steps go to any height (a dungeon under a cliff).
        assert_eq!(rank_spots(spots, EntryKind::Anchor, dg, EXIT_REACH, &[]).len(), 2);
    }

    #[test]
    fn exits_reach_only_so_far() {
        let dg = Vec3::ZERO;
        let spots = vec![spot(EXIT_REACH + 1.0, 0.0, 0.0, 1), spot(EXIT_REACH - 1.0, 0.0, 0.0, 2)];
        assert_eq!(rank_spots(spots.clone(), EntryKind::Exit, dg, EXIT_REACH, &[]).iter().map(|c| c.1.2).collect::<Vec<_>>(), vec![2]);
        assert_eq!(rank_spots(spots.clone(), EntryKind::Exit, dg, f32::MAX, &[]).len(), 2, "going home, any");
        assert_eq!(rank_spots(spots, EntryKind::Door, dg, EXIT_REACH, &[]).len(), 2);
    }

    #[test]
    fn anchors_try_the_measured_ways_out_first() {
        let dg = Vec3::ZERO;
        let way_out = legacy::EXIT_KEY - 1;
        let spots = vec![spot(500.0, 0.0, 0.0, way_out), spot(10.0, 0.0, 0.0, 5), spot(300.0, 0.0, 0.0, legacy::EXIT_KEY)];
        let keys: Vec<i64> = rank_spots(spots, EntryKind::Anchor, dg, EXIT_REACH, &[]).iter().map(|c| c.1.2).collect();
        assert_eq!(keys, vec![legacy::EXIT_KEY, way_out, 5]);
    }

    #[test]
    fn an_end_lands_on_the_ground_under_the_drone() {
        let g = Vec3::new(1.0, 2.0, 3.0);
        assert_eq!(end_target(Some(g), false, Vec3::ZERO), EndTarget::Ground(g));
        assert_eq!(end_target(Some(g), true, Vec3::ZERO), EndTarget::Ground(g));
    }

    #[test]
    fn an_end_without_ground_is_refused_unless_forced() {
        assert_eq!(end_target(None, false, Vec3::ONE), EndTarget::Refuse);
        assert_eq!(end_target(None, true, Vec3::ONE), EndTarget::LastGround(Vec3::ONE));
    }

    fn row(src: (u8, u8, u8), src_pos: Vec3, dst: (u8, u8, u8), dst_pos: Vec3) -> ConvRow {
        ConvRow { src, src_pos, dst, dst_pos }
    }

    /// The game's WorldMapLegacyConvParam: Stormveil's (5, 0, 2) is
    /// overworld tile 40,38's (-11, 70, 30).
    fn stormveil_conversion(g: &mut FakeGame) {
        use eldenring::cs::WorldMapLegacyConvParam;
        let r = g.set_param::<WorldMapLegacyConvParam>(&[100]).pop().unwrap();
        r.set_src_area_no(10);
        r.set_src_pos_x(5.0);
        r.set_src_pos_z(2.0);
        r.set_dst_area_no(60);
        r.set_dst_grid_x_no(40);
        r.set_dst_grid_z_no(38);
        r.set_dst_pos_x(-11.0);
        r.set_dst_pos_y(70.0);
        r.set_dst_pos_z(30.0);
    }

    #[test]
    fn a_launch_in_a_dungeon_finds_its_overworld_through_the_games_conversion() {
        let mut s = in_game("launch-in-stormveil");
        stormveil_conversion(&mut s.game);
        let p = player();
        p.current_block_id = BlockId::from_parts(10, 0, 0, 0);
        p.block_position.x = 15.0;
        p.block_position.y = 1.0;
        p.block_position.z = 2.0;
        s.f9();
        s.frames(3);
        assert!(s.flying());
        assert!(s.saw("legacy conversion row 100: m10_00_00 Vec3(5.0, 0.0, 2.0) -> m60_40_38"), "{:?}", s.log);
        assert!(s.saw("overworld tile m60_40_38 at Vec3(-1.0, 71.0, 30.0)"), "{:?}", s.log);
    }

    #[test]
    fn a_launch_in_a_map_with_no_conversion_leaves_the_block_to_the_game() {
        let mut s = in_game("launch-no-conversion");
        stormveil_conversion(&mut s.game);
        player().current_block_id = BlockId::from_parts(14, 0, 0, 0);
        s.f9();
        s.frames(3);
        assert!(s.flying());
        assert!(s.saw("no overworld conversion found; the block is left to the game"), "{:?}", s.log);
        // Without the game's params: no conversion either.
        assert!(world_base(BlockId::from_parts(10, 0, 0, 0), Vec3::ZERO, false).is_some());
        drop(s);
        assert!(world_base(BlockId::from_parts(10, 0, 0, 0), Vec3::ZERO, false).is_none());
        assert!(world_base(BlockId::from_parts(60, 42, 36, 0), Vec3::ONE, false).is_some(), "a tile is its own");
    }

    #[test]
    fn a_launch_before_the_game_knows_the_players_map_takes_it_once_it_does() {
        let mut s = in_game("launch-unknown-block");
        player().current_block_id = BlockId(-1);
        s.f9();
        s.frames(3);
        assert!(s.flying() && s.m.flight.as_ref().unwrap().world_base.is_none());
        let p = player();
        p.current_block_id = BlockId::from_parts(60, 42, 36, 0);
        p.block_position.x = 128.0;
        p.block_position.z = 128.0;
        s.frames(2);
        assert!(s.saw("the player's block is known now: m60_42_36_00"), "{:?}", s.log);
        assert_eq!(s.m.flight.as_ref().unwrap().world_base.map(|b| (b.0, b.1, b.2)), Some((60, 42, 36)));
    }

    #[test]
    fn a_map_known_only_in_the_air_leaves_the_launch_spot_where_it_was() {
        let mut s = in_game("late-block-home");
        player().current_block_id = BlockId(-1);
        s.f9();
        s.frames(5);
        s.fly(Vec3::new(20.0, 5.0, 0.0), 2.0);
        assert!(s.feet().x > 30.0, "carried away: {:?}", s.feet());
        // The game knows the map now, and the character's place in it.
        let p = player();
        p.current_block_id = BlockId::from_parts(60, 42, 36, 0);
        p.block_position.x = 128.0 + s.feet().x;
        p.block_position.z = 128.0 + s.feet().z;
        s.frames(2);
        assert!(s.saw("the player's block is known now"));
        let f = s.m.flight.as_ref().unwrap();
        assert!(world::to_havok(f.home).length() < 0.1, "the launch spot: {:?}", f.home);
        let home = f.global_of(f.home).unwrap() - Vec3::new(42.0 * 256.0, 0.0, 36.0 * 256.0);
        assert!((home.x - 128.0).abs() < 0.5 && (home.z - 128.0).abs() < 0.5, "in its tile: {home:?}");
        // Y goes back there.
        REQ_END_FLIGHT.store(true, Ordering::Relaxed);
        s.frames(60);
        assert!(s.saw("FLIGHT ENDED (returned)"), "{:?}", &s.log[s.log.len().saturating_sub(5)..]);
        assert!(s.feet().length() < 0.2, "{:?}", s.feet());
    }

    #[test]
    fn a_legacy_position_converts_through_its_nearest_row() {
        let stormveil = BlockId::from_parts(10, 0, 0, 0);
        let rows = [
            row((10, 0, 0), Vec3::new(0.0, 0.0, 0.0), (60, 40, 38), Vec3::new(10.0, 100.0, 20.0)),
            row((10, 0, 0), Vec3::new(200.0, 0.0, 0.0), (60, 41, 38), Vec3::new(-50.0, 110.0, 20.0)),
        ];
        let c = convert_legacy(stormveil, Vec3::new(190.0, 5.0, 1.0), &rows).unwrap();
        assert_eq!((c.0, c.1, c.2), (60, 41, 38));
        assert!((c.3 - Vec3::new(-60.0, 115.0, 21.0)).length() < 1e-4);
        let c = convert_legacy(stormveil, Vec3::new(3.0, 0.0, 0.0), &rows).unwrap();
        assert_eq!((c.1, c.3.x), (40, 13.0));
    }

    #[test]
    fn rows_of_other_maps_and_to_other_dungeons_are_skipped() {
        let raya = BlockId::from_parts(14, 0, 0, 0);
        let rows = [
            row((10, 0, 0), Vec3::ZERO, (60, 35, 46), Vec3::ZERO),
            row((14, 0, 0), Vec3::ZERO, (16, 0, 0), Vec3::ZERO),
            row((14, 0, 1), Vec3::ZERO, (60, 35, 46), Vec3::ZERO),
        ];
        assert!(convert_legacy(raya, Vec3::ZERO, &rows).is_none());
        let shadow = row((20, 0, 0), Vec3::ZERO, (61, 44, 43), Vec3::ONE);
        assert_eq!(convert_legacy(BlockId::from_parts(20, 0, 0, 0), Vec3::ZERO, &[shadow]).map(|c| c.0), Some(61));
    }

    #[test]
    fn the_forced_block_is_the_tile_the_point_is_in() {
        let (id, at) = forced_block(60, 42, 36, Vec3::new(10.0, 50.0, -20.0), None).unwrap();
        assert_eq!(maps::name(id), "m60_42_36_00");
        assert_eq!(at, Vec3::new(10.0, 50.0, -20.0));
        // Tiles are centred: 130 m east is the next tile, 126 m west of its centre.
        let (id, at) = forced_block(60, 42, 36, Vec3::new(130.0, 0.0, -129.0), None).unwrap();
        assert_eq!(maps::name(id), "m60_43_35_00");
        assert_eq!((at.x, at.z), (-126.0, 127.0));
        let (id, _) = forced_block(61, 46, 40, Vec3::new(0.0, 0.0, 300.0), None).unwrap();
        assert_eq!(maps::name(id), "m61_46_41_00");
    }

    #[test]
    fn no_block_is_forced_off_the_grid() {
        assert!(forced_block(60, 0, 10, Vec3::new(-200.0, 0.0, 0.0), None).is_none());
        assert!(forced_block(60, 255, 10, Vec3::new(200.0, 0.0, 0.0), None).is_none());
        assert!(forced_block(60, 10, 255, Vec3::new(0.0, 0.0, 129.0), None).is_none());
    }

    #[test]
    fn a_legacy_dungeon_near_the_point_takes_its_block() {
        let raya = maps::Legacy { block: BlockId::from_parts(14, 0, 0, 0), origin: Vec3::new(8848.0, 311.0, 11714.0), world: 60 };
        // Tile 34_46's centre is (8704, 11776): the point is 100 m east of the origin.
        let local = Vec3::new(8948.0 - 8704.0, 400.0, 11714.0 - 11776.0);
        let (id, at) = forced_block(60, 34, 46, local, Some(raya)).unwrap();
        assert_eq!(id.0, raya.block.0);
        assert!((at - Vec3::new(100.0, 89.0, 0.0)).length() < 1e-3);
        // 800 m away: the overworld tile.
        let far = Vec3::new(8848.0 + 801.0 - 8704.0, 400.0, local.z);
        let (id, _) = forced_block(60, 34, 46, far, Some(raya)).unwrap();
        assert_eq!(id.area(), 60);
    }

    #[test]
    fn a_launch_in_the_open_starts_2_m_ahead_on_the_ground() {
        set_world(&[floor(0.0)]);
        for fwd in [Vec3::X, Vec3::Z, -Vec3::Z, Vec3::new(0.6, 0.0, -0.8)] {
            let (ahead, ground) = launch_spot(Vec3::ZERO, fwd);
            assert_eq!(ahead, 2.0, "{fwd:?}");
            assert!((ground - fwd * 2.0).length() < 1e-4, "{fwd:?}: {ground:?}");
        }
        set_world(&[]);
    }

    #[test]
    fn a_wall_ahead_shortens_the_launch() {
        set_world(&[floor(0.0), plane(Vec3::new(1.0, 0.0, 0.0), Vec3::X)]);
        let (ahead, ground) = launch_spot(Vec3::ZERO, Vec3::X);
        assert!((ahead - 0.6).abs() < 1e-4, "{ahead}");
        assert!((ground - Vec3::new(0.6, 0.0, 0.0)).length() < 1e-4);
        set_world(&[]);
    }

    /// Level ground along X, 10 m wide, in steps: from x to x at a height,
    /// with a face down to the next one.
    fn steps(parts: &[(f32, f32, f32)]) -> crate::testing::Mesh {
        let mut t = Vec::new();
        let mut quad = |a: Vec3, b: Vec3| {
            let z = Vec3::Z * 5.0;
            t.push([a - z, a + z, b + z]);
            t.push([a - z, b + z, b - z]);
        };
        for (i, (from, to, y)) in parts.iter().enumerate() {
            quad(Vec3::new(*from, *y, 0.0), Vec3::new(*to, *y, 0.0));
            if let Some(next) = parts.get(i + 1) {
                quad(Vec3::new(*to, *y, 0.0), Vec3::new(next.0, next.2, 0.0));
            }
        }
        crate::testing::Mesh::new(t)
    }

    #[test]
    fn a_launch_has_room_for_the_props_beside_a_low_ledge() {
        use crate::testing::set_mesh;
        // The First Step: the character 0.59 m up, a 24 cm ledge that ends
        // 14 cm before the spot 2 m ahead. The drone flipped there.
        set_mesh(steps(&[(-5.0, 1.0, 0.59), (1.0, 1.86, 0.24), (1.86, 8.0, 0.0)]));
        let feet = Vec3::Y * 0.59;
        assert!(!launch_room(Vec3::new(2.0, 0.0, 0.0), UP, true));
        assert!(launch_room(Vec3::new(2.0, 0.0, 0.0), UP, false), "the ledge is lower than the camera");
        let (ahead, ground) = launch_spot(feet, Vec3::X);
        assert!((ahead - 1.6).abs() < 1e-4 && (ground.y - 0.24).abs() < 1e-3, "on the ledge: {ahead} {ground:?}");
        // The ledge ends under the frame: half of it would hang over.
        assert!(!launch_room(Vec3::new(1.8, 0.24, 0.0), UP, true));
        // A step up ahead, as low.
        set_mesh(steps(&[(-5.0, 2.1, 0.0), (2.1, 8.0, 0.2)]));
        let (ahead, ground) = launch_spot(Vec3::ZERO, Vec3::X);
        assert!((ahead - 1.6).abs() < 1e-4 && ground.y.abs() < 1e-3, "before the step: {ahead} {ground:?}");
        set_world(&[]);
    }

    #[test]
    fn a_launch_on_a_slope_or_rough_ground_starts_2_m_ahead_too() {
        use crate::testing::set_mesh;
        for degrees in [-35.0f32, 20.0, 40.0] {
            let up = Quat::from_rotation_z(degrees.to_radians()) * UP;
            set_world(&[plane(Vec3::ZERO, up)]);
            let (ground, n) = launch_ground(Vec3::X * 0.2);
            assert!(n.abs_diff_eq(up, 1e-2), "{degrees}: {n:?}");
            assert!(launch_room(ground, n, true), "{degrees}");
        }
        set_world(&[plane(Vec3::ZERO, Quat::from_rotation_z(-0.3) * UP)]);
        assert_eq!(launch_spot(Vec3::ZERO, Vec3::X).0, 2.0, "downhill");
        // Low stones everywhere, no room anywhere: as in the open.
        let stones: Vec<_> = (-10..20).flat_map(|i| [(i as f32 * 0.3, i as f32 * 0.3 + 0.15, 0.0), (i as f32 * 0.3 + 0.15, i as f32 * 0.3 + 0.3, 0.18)]).collect();
        set_mesh(steps(&stones));
        assert_eq!(launch_spot(Vec3::Y * 0.18, Vec3::X).0, 2.0);
        set_world(&[]);
    }

    #[test]
    fn a_wall_alongside_brings_the_launch_back_to_the_feet() {
        set_world(&[floor(0.0), plane(Vec3::new(0.0, 0.0, 0.2), Vec3::Z)]);
        let (ahead, ground) = launch_spot(Vec3::ZERO, Vec3::X);
        assert_eq!(ahead, 0.0);
        assert!(ground.length() < 1e-4);
        set_world(&[]);
    }

    #[test]
    fn the_launch_ground_is_found_under_a_ceiling_and_down_a_slope() {
        set_world(&[floor(-3.0), floor(1.5)]);
        let (_, ground) = launch_spot(Vec3::ZERO, Vec3::X);
        assert!((ground.y + 3.0).abs() < 1e-4, "under the ceiling, not on it: {ground:?}");
        set_world(&[floor(-5.0)]);
        let (_, ground) = launch_spot(Vec3::ZERO, Vec3::X);
        assert_eq!(ground, Vec3::new(2.0, 0.0, 0.0), "more than 4 m down: the spot itself");
        set_world(&[]);
    }

    fn switches() -> Switches {
        Switches {
            carry_ground: false,
            force_block: true,
            mesh: true,
            unpin: true,
            legacy: 0,
            origin_override: true,
            touch: 0.5,
            touch_frames: 2,
            touch_gravity: true,
            touch_reach: 200.0,
            touch_move: 10.0,
            legacy_entry: true,
            legacy_block: false,
        }
    }

    #[test]
    fn touchdowns_come_every_10_m_of_travel_up_high() {
        let sw = switches();
        let p = Vec3::new(0.0, 50.0, 0.0);
        assert_eq!(sw.touch_due(Some(40.0), p, None, None, 5.0, 0.0), Some(5.5), "the first");
        assert_eq!(sw.touch_due(Some(40.0), p + Vec3::X * 9.0, Some(p), None, 6.0, 5.5), None, "9 m");
        // Climbing doesn't count: level travel only.
        assert_eq!(sw.touch_due(Some(40.0), p + Vec3::Y * 30.0, Some(p), None, 6.0, 5.5), None);
        assert_eq!(sw.touch_due(Some(40.0), p + Vec3::Z * 10.0, Some(p), None, 6.0, 5.5), Some(6.5));
        // Not before the next one is due.
        assert_eq!(sw.touch_due(Some(40.0), p + Vec3::Z * 50.0, Some(p), None, 5.4, 5.5), None);
    }

    #[test]
    fn touchdowns_need_ground_within_reach() {
        let sw = switches();
        assert_eq!(sw.touch_due(None, Vec3::ZERO, None, None, 1.0, 0.0), None);
        assert_eq!(sw.touch_due(Some(200.5), Vec3::ZERO, None, None, 1.0, 0.0), None);
        assert!(sw.touch_due(Some(199.0), Vec3::ZERO, None, None, 1.0, 0.0).is_some());
        let off = Switches { touch: 0.0, ..switches() };
        assert_eq!(off.touch_due(Some(5.0), Vec3::ZERO, None, None, 1.0, 0.0), None);
    }

    #[test]
    fn near_the_ground_touchdowns_follow_every_2_m_and_keep_the_floor_known() {
        let sw = switches();
        let p = Vec3::ZERO;
        assert_eq!(sw.touch_due(Some(1.0), p + Vec3::X * 2.0, Some(p), Some(9.5), 10.0, 0.0), Some(10.1));
        assert_eq!(sw.touch_due(Some(1.0), p + Vec3::X * 1.0, Some(p), Some(9.5), 10.0, 0.0), None);
        // Hovering: once the floor is 2 s old.
        assert_eq!(sw.touch_due(Some(1.0), p, Some(p), Some(7.9), 10.0, 0.0), Some(10.1));
        assert_eq!(sw.touch_due(Some(1.0), p, Some(p), None, 10.0, 0.0), Some(10.1));
        // Up high, hovering brings none.
        assert_eq!(sw.touch_due(Some(5.0), p, Some(p), None, 10.0, 0.0), None);
    }

    #[test]
    fn the_legacy_step_follows_where_the_drone_and_the_character_are() {
        let stormveil = BlockId::from_parts(10, 0, 0, 0);
        let raya = BlockId::from_parts(14, 0, 0, 0);
        let tile = BlockId::from_parts(60, 42, 36, 0);
        // Over a loaded dungeon, from the overworld: in.
        assert_eq!(legacy_step(Some(stormveil), tile, None, None, false), LegacyStep::Enter(stormveil));
        // Already in it: nothing.
        assert_eq!(legacy_step(Some(stormveil), stormveil, Some(stormveil), None, false), LegacyStep::None);
        // Over one that isn't loaded: its door.
        assert_eq!(legacy_step(None, tile, None, Some(raya), false), LegacyStep::Door(raya));
        // In a dungeon, leaving it: out; not yet leaving: nothing.
        assert_eq!(legacy_step(None, stormveil, Some(stormveil), None, true), LegacyStep::Out(stormveil));
        assert_eq!(legacy_step(None, stormveil, Some(stormveil), None, false), LegacyStep::None);
        // From one dungeon over another loaded one: in, before any way out.
        assert_eq!(legacy_step(Some(raya), stormveil, Some(stormveil), None, true), LegacyStep::Enter(raya));
        assert_eq!(legacy_step(None, tile, None, None, true), LegacyStep::None);
    }

    fn saved(hud: Option<u8>, no_dead: Option<bool>) -> Saved {
        Saved {
            gravity_multiplier: 1.0,
            gravity_disabled: false,
            no_gravity: false,
            disabled_hit: false,
            disabled_movement: false,
            disabled_secondary: false,
            disable_map_collision: false,
            disable_capsule: false,
            hud_type: hud,
            camera_mask: None,
            player_no_dead: no_dead,
        }
    }

    #[test]
    fn the_flight_marker_reads_back_what_it_wrote() {
        for (hud, nd) in [(Some(0), Some(false)), (Some(3), Some(true)), (None, None), (Some(255), None)] {
            assert_eq!(marker_values(&marker_text(&saved(hud, nd))), (hud, nd), "{hud:?} {nd:?}");
        }
    }

    #[test]
    fn a_damaged_flight_marker_restores_nothing_wrong() {
        assert_eq!(marker_values(""), (None, None));
        assert_eq!(marker_values("hud_type=x\nplayer_no_dead=-1"), (None, None));
        assert_eq!(marker_values("hud_type=999\n"), (None, None), "no HUD option that big");
        assert_eq!(marker_values("  player_no_dead = 1 \r\nhud_type=2\r\n"), (Some(2), Some(true)), "spaces and CRLF");
    }

    #[test]
    fn a_repair_over_the_void_goes_back_to_the_last_ground() {
        let _g = globals();
        set_world(&[]);
        let g = Vec3::new(10.0, 5.0, 10.0);
        assert_eq!(repair_spot(Vec3::new(0.0, 900.0, 0.0), None, g, false), g + UP * 0.5);
        assert_eq!(repair_spot(Vec3::new(0.0, 900.0, 0.0), None, g, true), g + UP * 1.5);
    }

    #[test]
    fn a_repair_beside_a_low_ledge_lands_with_room_for_the_props() {
        use crate::testing::set_mesh;
        let _g = globals();
        let repair = |x: f32, ground: f32| repair_spot(Vec3::new(x, ground + 0.04, 0.0), Some(0.04), Vec3::ZERO, false);
        // An 18 cm ledge up to x 0; the lab's drone caught its props under one.
        set_mesh(steps(&[(-5.0, 0.0, 0.18), (0.0, 5.0, 0.0)]));
        let p = repair(0.14, 0.0);
        assert!(p.x >= 0.35 && p.x < 0.75 && (p.y - 0.5).abs() < 1e-2, "off the ledge's face: {p:?}");
        let p = repair(-0.06, 0.18);
        assert!(p.x <= -0.2 && p.x > -0.7 && (p.y - 0.68).abs() < 1e-2, "off the ledge's edge: {p:?}");
        let p = repair(1.0, 0.0);
        assert!(p.abs_diff_eq(Vec3::new(1.0, 0.5, 0.0), 1e-2), "room enough there: {p:?}");
        // Over the void: the last ground was the edge of a cliff.
        set_mesh(steps(&[(-5.0, 0.0, 0.0)]));
        let p = repair_spot(Vec3::new(9.0, -50.0, 0.0), None, Vec3::new(-0.02, 0.0, 0.0), false);
        assert!(p.x <= -0.2 && p.x > -0.7 && (p.y - 0.5).abs() < 1e-2, "back from the edge: {p:?}");
        set_world(&[]);
    }

    #[test]
    fn a_repair_with_no_room_around_or_high_up_stays_put() {
        use crate::testing::set_mesh;
        let _g = globals();
        // Low stones everywhere.
        let stones: Vec<_> = (-10..10).flat_map(|i| [(i as f32 * 0.3, i as f32 * 0.3 + 0.15, 0.0), (i as f32 * 0.3 + 0.15, i as f32 * 0.3 + 0.3, 0.18)]).collect();
        set_mesh(steps(&stones));
        assert_eq!(room_to_land(Vec3::new(0.05, 0.5, 0.0)), Vec3::new(0.05, 0.5, 0.0));
        // 3 m over a ledge, the pilot flies on.
        set_mesh(steps(&[(-5.0, 0.0, 0.18), (0.0, 5.0, 0.0)]));
        assert_eq!(room_to_land(Vec3::new(0.14, 3.0, 0.0)), Vec3::new(0.14, 3.0, 0.0));
        // Not through a wall, to the room behind it.
        set_world(&[floor(0.0), plane(Vec3::X * 0.3, -Vec3::X), plane(Vec3::X * -0.3, Vec3::X), plane(Vec3::Z * 0.3, -Vec3::Z), plane(Vec3::Z * -0.3, Vec3::Z)]);
        assert_eq!(room_to_land(Vec3::Y * 0.5), Vec3::Y * 0.5);
        set_world(&[]);
    }

    #[test]
    fn a_repair_under_a_ceiling_stays_under_it() {
        let _g = globals();
        let far = Vec3::new(50.0, 0.0, 0.0);
        // (libfpv has the drone's centre 5 cm over the spot.)
        let under = |p: Vec3, ceiling: f32| p.y >= 0.04 && p.y + 0.05 < ceiling - 0.01;
        for ceiling in [0.15f32, 0.2, 0.35, 0.6, 1.2, 3.0] {
            for water in [false, true] {
                set_world(&[floor(0.0), floor(ceiling)]);
                let p = repair_spot(Vec3::Y * 0.04, Some(0.04), far, water);
                assert!(under(p, ceiling), "a ceiling at {ceiling}, in water {water}: {p:?}");
                // Back from the void, to ground with that ceiling.
                let p = repair_spot(Vec3::new(9.0, -50.0, 0.0), None, Vec3::ZERO, water);
                assert!(under(p, ceiling), "back under a ceiling at {ceiling}, in water {water}: {p:?}");
            }
        }
        // Room enough: as high as ever.
        assert!((repair_spot(Vec3::Y * 0.04, Some(0.04), far, true).y - 1.5).abs() < 1e-3);
        set_world(&[]);
    }

    fn quad(a: Vec3, b: Vec3, up: Vec3) -> [[Vec3; 3]; 2] {
        [[a, b, b + up], [a, b + up, a + up]]
    }

    fn ground_under(p: Vec3) -> Option<f32> {
        game::cast_ray(p, -UP * 100.0, game::RAY_FILTER_MAP).map(|hit| p.y - hit.y)
    }

    #[test]
    fn a_repair_by_the_end_of_a_wall_doesnt_go_round_it() {
        use crate::testing::{Mesh, set_mesh};
        let _g = globals();
        // F109, 2026-12-26: a gap in the rocks whose one side ends 30 cm
        // further on, with nothing for 50 m behind it. Off the wall at its
        // back, past that end, away from the other side.
        let (x, y, z) = (Vec3::X, UP * 5.0, Vec3::Z);
        set_mesh(Mesh::new(
            [
                quad(x * -0.1, x * 5.0, z * 0.25),
                quad(x * -0.1, x * 0.3, y),
                quad(x * -0.1 + z * 0.25, x * 5.0 + z * 0.25, y),
                quad(x * -0.1, x * -0.1 + z * 0.25, y),
                quad(Vec3::new(-9.0, -50.0, -9.0), Vec3::new(9.0, -50.0, -9.0), z * 18.0),
            ]
            .concat(),
        ));
        for at in [Vec3::new(0.0, 0.04, 0.04), Vec3::new(0.1, 0.04, 0.2), Vec3::new(0.25, 0.3, 0.05)] {
            for water in [false, true] {
                let p = repair_spot(at, ground_under(at), Vec3::ZERO, water);
                assert!(p.z > 0.0 && p.z < 0.25 && p.y > 0.0, "in water {water}: {at:?} to {p:?}");
            }
        }
        set_world(&[]);
    }

    #[test]
    fn a_repair_on_a_ledge_of_a_cliff_stays_on_it() {
        use crate::testing::{Mesh, set_mesh};
        let _g = globals();
        for wide in [0.15f32, 0.25, 0.4, 0.6] {
            let (x, z) = (Vec3::X * 10.0, Vec3::Z);
            let left = Vec3::X * -5.0;
            set_mesh(Mesh::new(
                [
                    quad(left, left + x, z * wide),
                    quad(left - UP * 50.0, left + x - UP * 50.0, UP * 60.0),
                    quad(left + z * wide - UP * 50.0, left + x + z * wide - UP * 50.0, UP * 50.0),
                    quad(left - UP * 50.0, left + x - UP * 50.0, z * 9.0),
                ]
                .concat(),
            ));
            for from in [0.03, wide * 0.5, wide - 0.02] {
                let p = repair_spot(Vec3::new(0.0, 0.04, from), Some(0.04), Vec3::ZERO, false);
                assert!(p.z > 0.0 && p.z < wide && p.y >= 0.2, "{from} m from the wall, {wide} m wide: {p:?}");
            }
        }
        set_world(&[]);
    }

    #[test]
    fn a_repair_among_rocks_stays_in_sight_and_over_the_same_ground() {
        use crate::testing::{Mesh, set_mesh};
        let _g = globals();
        let mut dice = crate::testing::Dice::new(109);
        let mut between = move |a: f32, b: f32| a + (b - a) * dice.below(10_001) as f32 / 10_000.0;
        let mut moved = 0;
        for n in 0..5_000 {
            // Slabs at any angle around the drone, with holes between them,
            // and the ground far below.
            let mut t = quad(Vec3::new(-9.0, -40.0, -9.0), Vec3::new(9.0, -40.0, -9.0), Vec3::Z * 18.0).to_vec();
            for _ in 0..4 + n % 9 {
                let mut p = || Vec3::new(between(-1.5, 1.5), between(-1.0, 1.0), between(-1.5, 1.5));
                t.push([p(), p(), p()]);
            }
            set_mesh(Mesh::new(t));
            let water = n % 5 == 0;
            let before = ground_under(Vec3::ZERO).unwrap();
            let p = repair_spot(Vec3::ZERO, Some(before), Vec3::ZERO, water);
            let after = ground_under(p).unwrap();
            assert!(-before - (p.y - after) < 1.01, "try {n}: the ground {before} m under it, then {after} m: {p:?}");
            if !water {
                assert!(game::cast_ray(Vec3::ZERO, p, game::RAY_FILTER_MAP).is_none(), "try {n}: out of sight at {p:?}");
            }
            moved += (p.with_y(0.0).length() > 0.05) as u32;
        }
        assert!(moved > 1000, "{moved}");
        set_world(&[]);
    }

    #[test]
    fn no_repair_goes_through_a_wall() {
        let _g = globals();
        let mut dice = crate::testing::Dice::new(20261226);
        let mut between = move |a: f32, b: f32| a + (b - a) * dice.below(10_001) as f32 / 10_000.0;
        let mut tight = 0;
        for n in 0..20_000 {
            // Up to seven walls at any angle, as close as a drone can lie to them.
            let at = Vec3::new(between(-50.0, 50.0), between(-50.0, 50.0), between(-50.0, 50.0));
            let walls: Vec<_> = (0..1 + n % 7)
                .map(|_| {
                    let to = Vec3::new(between(-1.0, 1.0), between(-1.0, 1.0), between(-1.0, 1.0)).normalize_or(UP);
                    plane(at + to * between(0.02, 1.2), -to)
                })
                .collect();
            tight += (walls.len() > 3) as u32;
            set_world(&[&walls[..], &[floor(at.y - 3.0)]].concat());
            let p = repair_spot(at, ground_under(at), Vec3::ZERO, n % 5 == 0);
            assert!((p - at).length() < 5.0, "try {n}: {at:?} to {p:?}");
            for w in &walls {
                let (before, after) = ((at - w.point).dot(w.normal), (p - w.point).dot(w.normal));
                assert!(before > 0.0 && after > 0.0, "try {n}: {before} m before a wall, then {after} m: {at:?} to {p:?}, {} walls", walls.len());
            }
        }
        assert!(tight > 8000);
        set_world(&[]);
    }

    #[test]
    fn a_repair_over_ground_stays_put_clear_of_walls() {
        let _g = globals();
        set_world(&[floor(0.0), plane(Vec3::new(0.3, 0.0, 0.0), Vec3::X)]);
        let p = repair_spot(Vec3::new(0.0, 0.1, 0.0), Some(0.1), Vec3::new(50.0, 0.0, 0.0), false);
        assert!(p.x <= -0.19 && p.y >= 0.49, "{p:?}");
        set_world(&[]);
    }

    fn cam_at(pos: Vec3) -> CamWrite {
        CamWrite { right: Vec3::X, up: Vec3::Y, forward: Vec3::Z, pos, fov: 1.0, near: 0.05 }
    }

    #[test]
    fn the_drone_model_is_drawn_outside_fpv_when_in_sight() {
        let _g = globals();
        set_world(&[floor(0.0)]);
        let drone = Vec3::new(0.0, 5.0, 10.0);
        let frame = frame_at(drone);
        let cam = fpv::fpv_camera::default();
        assert!(!scene3d(&frame, 0, &cam_at(Vec3::new(0.0, 5.0, 0.0)), &cam, drone).model, "FPV: the goggles");
        assert!(scene3d(&frame, 1, &cam_at(Vec3::new(0.0, 5.0, 0.0)), &cam, drone).model);
        // A wall between the camera and the drone.
        set_world(&[floor(0.0), plane(Vec3::new(0.0, 0.0, 5.0), Vec3::Z)]);
        assert!(!scene3d(&frame, 2, &cam_at(Vec3::new(0.0, 5.0, 0.0)), &cam, drone).model);
        set_world(&[]);
    }

    #[test]
    fn the_shadow_fades_with_height_and_needs_ground_in_sight() {
        let _g = globals();
        set_world(&[floor(0.0)]);
        let cam = fpv::fpv_camera::default();
        let shadow = |h: f32| {
            let drone = Vec3::new(0.0, h, 10.0);
            scene3d(&frame_at(drone), 1, &cam_at(Vec3::new(0.0, h + 2.0, 0.0)), &cam, drone).shadow
        };
        assert!((shadow(2.0) - 0.55).abs() < 1e-4, "low: full");
        assert!(shadow(30.0) > 0.0 && shadow(30.0) < 0.55, "fading");
        assert_eq!(shadow(SHADOW_REACH + 1.0), 0.0, "too high");
        // A steep wall under the drone casts none.
        set_world(&[plane(Vec3::ZERO, Vec3::new(1.0, 0.1, 0.0))]);
        assert_eq!(shadow(2.0), 0.0);
        set_world(&[]);
    }
}
