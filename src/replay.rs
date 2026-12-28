//! Flight replays (F8 > Replay): a recording's frames in the game's world.
//!
//! libfpv records every flight and plays it back through `fpv_drone_tick`:
//! while a replay plays, the simulation is paused and the frames are the
//! recording's, with `FPV_DRONE_REPLAY` set. `flight.rs` draws them like any
//! frame; what this game needs besides is here:
//!
//! - **Where it was.** libfpv's coordinates are the mod's steady frame
//!   (`world.rs`), whose origin differs from one start of the game to the
//!   next. Each recording holds where that origin was ([`Place`], libfpv's
//!   host data), and its frames are moved into the flight's coordinates
//!   ([`shift_frame`]).
//! - **The world there.** Elden Ring loads its land around the character, so
//!   the character is carried along with the replayed drone as with the real
//!   one. After a jump (the start, a seek) the replay waits until the ground
//!   under the drone is as far down as it was in the flight ([`Wait`]), and
//!   so does the real drone when the replay is over.
//! - **A flight elsewhere.** Some maps can only be reached through the game's
//!   own doors and warps (caves, Farum Azula): a recording made in one plays
//!   in a flight launched there, and is refused elsewhere.

use glam::Vec3;

use eldenring::cs::BlockId;

use crate::fpv::{self, Api, fpv_frame};
use crate::maps;

/// The mod's data in libfpv's recordings.
const TAG_PLACE: u32 = u32::from_le_bytes(*b"ERPL");
const VERSION: u32 = 1;

/// Where a flight is in the game: what turns its coordinates into another
/// flight's.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Place {
    version: u32,
    /// The game's map at the launch spot (its `BlockId`), and libfpv's origin
    /// in its coordinates (metres).
    map: i32,
    local: [f32; 3],
    /// The overworld (60, or 61, the Realm of Shadow) that map has its place
    /// in, and libfpv's origin there; 0: none.
    world: u32,
    global: [f32; 3],
    /// Of the frame before: the map whose floor the character was on (its
    /// `BlockId`), the drone's height above the ground (negative: none within
    /// reach) and where it was, in the flight's coordinates.
    floor: i32,
    agl: f32,
    drone: [f32; 3],
}

impl Place {
    pub fn new(map: BlockId, local: Vec3, world: Option<(u8, Vec3)>) -> Place {
        let (world, global) = world.map_or((0, Vec3::ZERO), |(w, at)| (w as u32, at));
        Place { version: VERSION, map: map.0, local: local.to_array(), world, global: global.to_array(), floor: -1, agl: -1.0, drone: [0.0; 3] }
    }

    /// The same flight with the drone at `drone` and this around it.
    pub fn at(self, drone: Vec3, around: Around) -> Place {
        Place { floor: around.floor.0, agl: around.agl.map_or(-1.0, |a| a.max(0.0)), drone: drone.to_array(), ..self }
    }

    pub fn map(&self) -> BlockId {
        BlockId(self.map)
    }

    /// What was around the drone at `drone` (the flight's coordinates). None:
    /// this is of a frame before the drone jumped there (F8's respawn, Y).
    pub fn around(&self, drone: Vec3) -> Option<Around> {
        let here = Vec3::from_array(self.drone).distance(drone) < JUMP;
        here.then(|| Around { floor: BlockId(self.floor), agl: (self.agl >= 0.0).then_some(self.agl) })
    }

    /// What to add to this flight's coordinates to get those of `other`:
    /// None when the two have no world in common.
    pub fn to(&self, other: &Place) -> Option<Vec3> {
        let (then, now) = if self.map == other.map {
            (self.local, other.local)
        } else if self.world != 0 && self.world == other.world {
            (self.global, other.global)
        } else {
            return None;
        };
        Some(Vec3::from_array(then) - Vec3::from_array(now))
    }
}

/// What the game has loaded around the drone: the map whose floor the
/// character is on, and how far down the ground is.
#[derive(Clone, Copy, Debug)]
pub struct Around {
    pub floor: BlockId,
    pub agl: Option<f32>,
}

impl std::fmt::Display for Around {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let floor = if self.floor.0 == -1 { "no map".into() } else { maps::name(self.floor) };
        match self.agl {
            Some(a) => write!(f, "{floor}, the ground {a:.1} m down"),
            None => write!(f, "{floor}, no ground"),
        }
    }
}

impl Around {
    /// Not known: nothing to wait for.
    pub const UNKNOWN: Around = Around { floor: BlockId(-1), agl: None };

    /// Whether the world is the one that was there then: the same dungeon (or
    /// the overworld), and the ground as far down. (None within reach then:
    /// nothing to wait for.)
    pub fn is(&self, then: &Around) -> bool {
        let same_map = then.floor.0 == -1
            || self.floor.0 == then.floor.0
            || (maps::is_world(then.floor.area()) && maps::is_world(self.floor.area()));
        let same_ground = match (self.agl, then.agl) {
            (_, None) => true,
            (None, Some(_)) => false,
            (Some(a), Some(w)) => (a - w).abs() <= SAME_GROUND + SAME_GROUND_PER_M * w,
        };
        same_map && same_ground
    }
}

/// Gives libfpv's recorder where the flight is (before `fpv_drone_tick`).
pub fn record(api: &Api, place: &Place) {
    unsafe { (api.fpv_record_host_data)(TAG_PLACE, place as *const Place as *const _, size_of::<Place>() as u32) };
}

/// Where the flight being replayed (or flying as a ghost) was at its moment.
/// None: a recording of a version of the mod that didn't note it.
pub fn recorded(api: &Api) -> Option<Place> {
    let mut p = Place::new(BlockId(-1), Vec3::ZERO, None);
    let n = unsafe { (api.fpv_replay_host_data)(std::ptr::null_mut(), 0.0, TAG_PLACE, &mut p as *mut Place as *mut _, size_of::<Place>() as u32) };
    // (A newer version may add to it; what is here keeps its place.)
    let whole = n as usize >= size_of::<Place>() && p.version >= VERSION;
    (whole && p.local.iter().chain(&p.global).chain(&p.drone).all(|v| v.is_finite())).then_some(p)
}

/// The replay libfpv plays: (paused, at so many seconds of so many).
pub fn state(api: &Api) -> (bool, f64, f64) {
    let mut s = fpv::fpv_replay_state { struct_size: size_of::<fpv::fpv_replay_state>() as u32, ..Default::default() };
    unsafe { (api.fpv_replay_get_state)(&mut s) };
    (s.paused != 0, s.time, s.duration)
}

fn add(p: &mut [f32; 3], by: Vec3) {
    *p = (Vec3::from_array(*p) + by).to_array();
}

/// Moves a replay's frame by `by`: every position in it.
pub fn shift_frame(f: &mut fpv_frame, by: Vec3) {
    add(&mut f.position, by);
    for c in [&mut f.camera, &mut f.chase_camera, &mut f.los_camera] {
        add(&mut c.position, by);
    }
    let n = (f.impact_count as usize).min(fpv::FPV_MAX_IMPACTS);
    f.impacts[..n].iter_mut().for_each(|i| add(&mut i.position, by));
    if f.cargo_flags != 0 {
        add(&mut f.cargo_position, by);
    }
}

/// A recorded and a present height above the ground this close are the same
/// ground (metres, and so much more for each metre of height: from high up
/// the land's edges move under the drone faster than the notes of it come).
const SAME_GROUND: f32 = 1.5;
const SAME_GROUND_PER_M: f32 = 0.1;

/// A replayed drone this far from where it was a frame ago jumped: the
/// replay's start or a seek (four times the speed of a fast flight makes less
/// than half of it, metres).
pub const JUMP: f32 = 30.0;

/// Waiting for the world around the drone after a jump.
#[derive(Clone, Copy, Debug)]
pub struct Wait {
    since: f64,
    /// Once the ground is there, this long more: after a long jump the game's
    /// camera has its far plane held short for a second (`flight::CamGuard`).
    settle: f64,
    there: Option<f64>,
    /// The ground came (not only the end of the longest wait).
    pub found: bool,
}

const SETTLE: f64 = 0.2;
const SETTLE_FAR: f64 = 1.6;
/// The longest wait (a dungeon takes its door and then its floors), and the
/// longest over another ground than the one then: a lift that is elsewhere
/// now, a door that is open.
const LONGEST: f64 = 20.0;
const LONGEST_ELSE: f64 = 10.0;

impl Wait {
    pub fn new(now: f64, far: bool) -> Wait {
        Wait { since: now, settle: if far { SETTLE_FAR } else { SETTLE }, there: None, found: false }
    }

    /// The world isn't there yet.
    pub fn loading(&self) -> bool {
        self.there.is_none()
    }

    pub fn waited(&self, now: f64) -> f64 {
        now - self.since
    }

    /// One frame of it, for the world that was around the drone `then`:
    /// whether it is over. (The first moments still have the ground of before
    /// the jump.)
    pub fn step(&mut self, around: &Around, then: &Around, now: f64) -> bool {
        if self.there.is_none() {
            let waited = self.waited(now);
            self.found = around.is(then) && waited >= SETTLE;
            let longest = if around.agl.is_some() { LONGEST_ELSE } else { LONGEST };
            if self.found || waited >= longest {
                self.there = Some(now);
            }
        }
        self.there.is_some_and(|t| now - t >= self.settle)
    }
}

/// Writes `text` (two lines at most) across the goggles' picture, under its
/// middle: into the OSD of `f`, in the capitals and figures its font has.
pub fn note(f: &mut fpv_frame, text: &str) {
    let text = text.to_ascii_uppercase();
    let put = |cells: &mut [u8], stride: usize, cols: usize, rows: usize| {
        for (i, line) in text.lines().take(2).enumerate() {
            let row = &mut cells[(rows / 2 + 2 + i) * stride..][..cols];
            let n = line.len().min(cols);
            let from = (cols - n) / 2;
            // (A blank on each side sets it off from what else is there.)
            row[from.saturating_sub(1)..(from + n + 1).min(cols)].fill(b' ');
            row[from..from + n].copy_from_slice(&line.as_bytes()[..n]);
        }
    };
    put(&mut f.osd, fpv::FPV_OSD_COLS, fpv::FPV_OSD_COLS, fpv::FPV_OSD_ROWS);
    let (cols, rows) = (f.osd_canvas_cols as usize, f.osd_canvas_rows as usize);
    if (1..=fpv::FPV_OSD_MAX_COLS).contains(&cols) && (8..=fpv::FPV_OSD_MAX_ROWS).contains(&rows) {
        put(&mut f.osd_canvas, fpv::FPV_OSD_MAX_COLS, cols, rows);
    }
}

/// The name of a flight's map in F8 > Replay's list.
pub fn level(map: BlockId) -> &'static str {
    match (map.area(), map.block()) {
        (60, _) => "The Lands Between",
        (61, _) => "Realm of Shadow",
        (10, 0) => "Stormveil Castle",
        (11, 0) => "Leyndell, Royal Capital",
        (11, 5) => "Leyndell, Ashen Capital",
        (11, 10) => "Roundtable Hold",
        (12, _) => "Underground",
        (13, _) => "Crumbling Farum Azula",
        (14, _) => "Academy of Raya Lucaria",
        (15, _) => "Miquella's Haligtree",
        (16, _) => "Volcano Manor",
        (20, 0) => "Belurat, Tower Settlement",
        (20, 1) => "Enir-Ilim",
        (21, _) => "Shadow Keep",
        (22, _) => "Stone Coffin Fissure",
        (28, _) => "Midra's Manse",
        (30, _) => "Catacombs",
        (31, _) => "Cave",
        (32, _) => "Tunnel",
        (34, _) => "Divine Tower",
        (35, _) => "Subterranean Shunning-Grounds",
        (39, _) => "Ruin-Strewn Precipice",
        _ => "Another place",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::frame_at;

    fn tile() -> BlockId {
        BlockId::from_parts(60, 42, 36, 0)
    }

    fn around(agl: impl Into<Option<f32>>) -> Around {
        Around { floor: tile(), agl: agl.into() }
    }

    #[test]
    fn two_flights_of_a_world_agree_on_where_things_are() {
        let then = Place::new(tile(), Vec3::ZERO, Some((60, Vec3::new(10700.0, 90.0, 9200.0))));
        let now = Place::new(BlockId::from_parts(60, 48, 38, 0), Vec3::ZERO, Some((60, Vec3::new(12300.0, 40.0, 9700.0))));
        let by = then.to(&now).unwrap();
        // One spot of the overworld, in the coordinates of each.
        let spot = Vec3::new(10750.0, 120.0, 9250.0);
        let (a, b) = (spot - Vec3::from_array(then.global), spot - Vec3::from_array(now.global));
        assert!((a + by).abs_diff_eq(b, 1e-3), "{a} + {by} is {b}");
        assert_eq!(then.to(&then), Some(Vec3::ZERO));
    }

    #[test]
    fn two_flights_from_one_map_go_by_that_maps_own_coordinates() {
        // (The game pairs a dungeon with the overworld by several points,
        // which need not agree to the metre.)
        let castle = BlockId::from_parts(10, 0, 0, 0);
        let then = Place::new(castle, Vec3::new(5.0, 0.0, 0.0), Some((60, Vec3::new(10200.0, 0.0, 9900.0))));
        let now = Place::new(castle, Vec3::new(2.0, 0.0, 0.0), Some((60, Vec3::new(10199.0, 0.0, 9900.0))));
        assert_eq!(then.to(&now), Some(Vec3::new(3.0, 0.0, 0.0)));
    }

    #[test]
    fn two_worlds_have_nothing_in_common_and_a_map_in_neither_only_with_itself() {
        let cave = BlockId::from_parts(31, 3, 0, 0);
        let lands = Place::new(tile(), Vec3::ZERO, Some((60, Vec3::ZERO)));
        let shadow = Place::new(BlockId::from_parts(61, 45, 40, 0), Vec3::ZERO, Some((61, Vec3::ZERO)));
        let inside = Place::new(cave, Vec3::X, None);
        assert_eq!(lands.to(&shadow), None);
        assert_eq!(inside.to(&lands), None);
        assert_eq!(inside.to(&Place::new(BlockId::from_parts(31, 4, 0, 0), Vec3::ZERO, None)), None);
        assert_eq!(inside.to(&Place::new(cave, Vec3::ZERO, None)), Some(Vec3::X));
        assert_eq!((inside.map().0, inside.around(Vec3::ZERO).unwrap().agl), (cave.0, None));
    }

    #[test]
    fn what_was_around_the_drone_is_known_only_where_it_was_noted() {
        let cave = BlockId::from_parts(31, 3, 0, 0);
        let p = Place::new(cave, Vec3::ZERO, None).at(Vec3::X * 100.0, Around { floor: cave, agl: Some(-0.1) });
        let here = p.around(Vec3::X * 101.0).unwrap();
        assert_eq!((here.floor.0, here.agl), (cave.0, Some(0.0)));
        assert!(p.around(Vec3::X * 500.0).is_none(), "of the frame before a jump");
        assert_eq!(here.to_string(), "m31_03_00_00, the ground 0.0 m down");
        assert_eq!(Around::UNKNOWN.to_string(), "no map, no ground");
    }

    #[test]
    fn a_frame_is_moved_with_all_its_positions() {
        let by = Vec3::new(100.0, -5.0, 3.0);
        let mut f = frame_at(Vec3::ONE);
        f.impact_count = 1;
        shift_frame(&mut f, by);
        let at = |p: [f32; 3]| Vec3::from_array(p);
        assert_eq!(at(f.position), Vec3::ONE + by);
        assert_eq!([at(f.camera.position), at(f.chase_camera.position), at(f.los_camera.position)], [by; 3]);
        assert_eq!((at(f.impacts[0].position), at(f.impacts[1].position)), (by, Vec3::ZERO), "only the frame's own impacts");
        assert_eq!(at(f.cargo_position), Vec3::ZERO, "nothing carried");
        f.cargo_flags = 1;
        f.impact_count = 99;
        shift_frame(&mut f, by);
        assert_eq!((at(f.cargo_position), at(f.impacts[15].position)), (by, by));
    }

    #[test]
    fn the_ground_is_the_same_within_a_margin_that_grows_with_the_height() {
        assert!(around(3.0).is(&around(2.0)) && !around(8.0).is(&around(2.0)));
        assert!(around(108.0).is(&around(100.0)) && !around(120.0).is(&around(100.0)));
        assert!(!around(None).is(&around(5.0)), "not loaded");
        assert!(around(None).is(&around(None)) && around(4.0).is(&around(None)), "over the void: nothing to wait for");
    }

    #[test]
    fn the_overworld_is_one_map_and_each_dungeon_another() {
        let on = |a, b, c| Around { floor: BlockId::from_parts(a, b, c, 0), agl: Some(5.0) };
        assert!(on(60, 10, 9).is(&on(60, 42, 36)), "whichever tile the character is on");
        assert!(!on(60, 42, 36).is(&on(10, 0, 0)), "the castle's stand-in from afar is not the castle");
        assert!(on(10, 0, 0).is(&on(10, 0, 0)) && !on(10, 0, 0).is(&on(60, 42, 36)));
        assert!(on(10, 0, 0).is(&Around { floor: BlockId(-1), agl: Some(5.0) }), "no floor was known");
    }

    #[test]
    fn a_wait_ends_once_the_ground_is_there_and_has_settled() {
        let (there, gone, then) = (around(5.0), around(None), around(5.0));
        let mut w = Wait::new(10.0, true);
        assert!(!w.step(&there, &then, 10.1) && w.loading(), "still the ground of before the jump");
        assert!(!w.step(&gone, &then, 12.0) && w.loading());
        assert!(!w.step(&there, &then, 13.0) && !w.loading(), "there: the camera has a moment to catch up");
        assert!(!w.step(&gone, &then, 14.0), "a gap in the ground doesn't start it again");
        assert!(w.step(&there, &then, 14.7) && w.found);
        assert_eq!(w.waited(14.5), 4.5);
        // A short jump goes on almost at once.
        let mut w = Wait::new(10.0, false);
        assert!(!w.step(&there, &then, 10.25) && w.step(&there, &then, 10.5));
    }

    #[test]
    fn a_wait_for_ground_that_never_comes_has_an_end() {
        for (now, longest) in [(around(None), LONGEST), (around(80.0), LONGEST_ELSE)] {
            let (mut w, then) = (Wait::new(0.0, false), around(5.0));
            assert!(!w.step(&now, &then, longest - 0.1) && w.loading());
            assert!(!w.step(&now, &then, longest) && !w.loading() && !w.found);
            assert!(w.step(&now, &then, longest + SETTLE + 0.01));
        }
    }

    #[test]
    fn a_note_goes_into_both_grids_of_the_osd() {
        let mut f = frame_at(Vec3::ZERO);
        f.osd.fill(b'X');
        (f.osd_canvas_cols, f.osd_canvas_rows) = (53, 20);
        note(&mut f, "Replay: loading\nTwo\nThree");
        let row = |cells: &[u8], from: usize, n: usize| String::from_utf8_lossy(&cells[from..from + n]).trim_matches('\0').to_string();
        assert_eq!(row(&f.osd, 10 * 30, 30), "XXXXXX REPLAY: LOADING XXXXXXX");
        assert_eq!(row(&f.osd_canvas, 12 * 60, 53).trim(), "REPLAY: LOADING");
        assert_eq!(row(&f.osd, 11 * 30, 30), "XXXXXXXXXXXX TWO XXXXXXXXXXXXX");
        assert_eq!(row(&f.osd, 12 * 30, 30), "X".repeat(30), "two lines at most");
        // Longer than the screen: what fits. No HD canvas: only the other.
        (f.osd_canvas_cols, f.osd_canvas_rows) = (0, 0);
        note(&mut f, "a note much longer than the thirty columns there are");
        assert_eq!(row(&f.osd, 10 * 30, 30), "A NOTE MUCH LONGER THAN THE TH");
        assert_eq!(row(&f.osd_canvas, 12 * 60, 53).trim(), "REPLAY: LOADING");
    }

    #[test]
    fn the_list_names_the_maps() {
        assert_eq!(level(tile()), "The Lands Between");
        assert_eq!(level(BlockId::from_parts(61, 46, 40, 0)), "Realm of Shadow");
        for (area, block, name) in [
            (10, 0, "Stormveil Castle"),
            (11, 0, "Leyndell, Royal Capital"),
            (11, 5, "Leyndell, Ashen Capital"),
            (11, 10, "Roundtable Hold"),
            (12, 2, "Underground"),
            (13, 0, "Crumbling Farum Azula"),
            (14, 0, "Academy of Raya Lucaria"),
            (15, 0, "Miquella's Haligtree"),
            (16, 0, "Volcano Manor"),
            (20, 0, "Belurat, Tower Settlement"),
            (20, 1, "Enir-Ilim"),
            (21, 1, "Shadow Keep"),
            (22, 0, "Stone Coffin Fissure"),
            (28, 0, "Midra's Manse"),
            (30, 10, "Catacombs"),
            (31, 3, "Cave"),
            (32, 1, "Tunnel"),
            (34, 12, "Divine Tower"),
            (35, 0, "Subterranean Shunning-Grounds"),
            (39, 20, "Ruin-Strewn Precipice"),
            (11, 1, "Another place"),
        ] {
            assert_eq!(level(BlockId::from_parts(area, block, 0, 0)), name);
        }
        assert_eq!(level(BlockId(-1)), "Another place");
    }
}
