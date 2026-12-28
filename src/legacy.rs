//! Legacy dungeons (Stormveil, Raya Lucaria, Leyndell...) from the air.
//!
//! The game makes a legacy dungeon the map the character is in, with its
//! own collision and its detailed models, when the character stands on a
//! floor of it, as a walking player does at its gate; standing on the
//! overworld's ground again takes it back out. The game decides that from
//! the collision under the character (ChrIns + 0x2C8, `maps::current_hit`),
//! and the collision that exists follows it: while the character stands in
//! Stormveil, the overworld's collision around the castle is gone, and the
//! other way round.
//!
//! A drone has no feet, so the mod decides by where the drone is: each
//! dungeon gets a footprint, the outline of its sites of grace (each one
//! stands on a floor of the dungeon) widened by `MARGIN`. Over a loaded
//! dungeon's footprint, the hidden character is put on the floor at one of
//! its lit graces until the game takes the dungeon's collision as the one
//! it stands on; out of it again, the touchdowns under the drone take it
//! back to the overworld, or an overworld grace does where there is no
//! ground under the drone.
//!
//! Two more steps a walking player takes without noticing:
//!
//! - The game loads a dungeon only when the character stands on one of
//!   the overworld's floors in front of it (its "doors": in Stormveil, a
//!   low-detail piece of the castle 40 m from the Stormgate grace). Over a
//!   dungeon that is not loaded, the hidden character first touches one of
//!   its known doors (`Doors`). The mod learns doors by itself: whenever
//!   the game loads a dungeon right after the character stepped on an
//!   overworld floor (a touchdown, a walk), that floor is written down.
//! - In a dungeon, the game loads the overworld only around the way out
//!   the character stands next to (Stormveil's main gate loads the tiles
//!   east of the castle); inside, none. Out of the dungeon where there is
//!   no ground under the drone, the character goes to the dungeon's graces
//!   nearest the drone until one of them makes the game load the overworld
//!   (the anchor, in `flight.rs`), when the drone leaves the dungeon with
//!   no ground under it.
//!
//! What the mod learns goes to `libfpv_eldenring_legacy.txt` next to the
//! DLL, one line a door: "door m10_00_00_00 x y z" (overworld metres).

#[cfg(feature = "debug-tools")]
use std::io::Write as _;
use std::path::Path;
#[cfg(feature = "debug-tools")]
use std::path::PathBuf;

use eldenring::cs::BlockId;
use glam::{Vec2, Vec3};

use crate::log;
use crate::maps::{self, LegacyGrace};

/// The legacy dungeons the drone enters: the castles and towers above
/// ground (Stormveil 10, Leyndell 11, Raya Lucaria 14, Volcano Manor 16,
/// the Divine Towers 34, the Ruin-Strewn Precipice 39; in the Realm of
/// Shadow, Belurat 20 and Shadow Keep 21, see `is_dungeon`, and Midra's
/// Manse 28). Not the underground maps (12, 18, the Stone Coffin Fissure
/// 22), the Cathedral of Manus Metyr (25, an interior), the catacombs,
/// caves and tunnels (30-32, 40-43), or the places the game only teleports
/// to (the Haligtree 15, Farum Azula 13, the Isolated Divine Tower 34_15):
/// the drone stays in the overworld over those.
///
/// A flight can still start in any of them: in a legacy map that is not
/// one of these, the touchdowns keep the character on that map's floors
/// under the drone, with no entry or exit steps.
pub const DUNGEON_AREAS: [u8; 9] = [10, 11, 14, 16, 34, 39, 20, 21, 28];

/// A legacy dungeon the drone enters: one of `DUNGEON_AREAS`, but not the
/// maps the game loads only from inside another dungeon, never from the
/// overworld (a character in one has no way back out but through the
/// other): Enir-Ilim (m20_01, from the top of Belurat), Shadow Keep's
/// upper floors and back gate (m21_01, m21_02, from Shadow Keep m21_00).
/// Over those the drone stays in the dungeon they hang off. Nor the maps
/// the game only teleports to: the Isolated Divine Tower (m34_15) and the
/// Roundtable Hold (m11_10, beside Leyndell's m11_00 and m11_05).
pub fn is_dungeon(m: BlockId) -> bool {
    DUNGEON_AREAS.contains(&m.area()) && !matches!((m.area(), m.block()), (20, 1) | (21, 1) | (21, 2) | (34, 15) | (11, 10))
}

/// How far around the outline of a dungeon's graces the drone counts as
/// over it (metres, level). Stormveil's Stormgate grace, outside the castle,
/// is 105 m from the nearest castle grace.
pub const MARGIN: f32 = 90.0;

/// How far from the outline the drone takes the character out of the
/// dungeon it is in again (more than `MARGIN`: no back and forth along it).
pub const LEAVE_MARGIN: f32 = 130.0;

/// How far from the outline the anchor and exit steps help the character
/// out of the dungeon it is in. Farther (a long flight or a jump), the game
/// often streams the overworld around the carried character by itself, and
/// the touchdowns take it out; graces back at the dungeon would only hold
/// that up. Going home they help from anywhere: there it often doesn't.
pub const EXIT_NEAR: f32 = 500.0;

/// A legacy dungeon's graces and their outline (x, z).
pub struct Footprint {
    pub map: eldenring::cs::BlockId,
    /// The overworld it stands in (60, 61).
    pub world: u8,
    pub graces: Vec<LegacyGrace>,
    hull: Vec<Vec2>,
}

impl Footprint {
    /// Level distance from the outline (0 inside).
    pub fn distance(&self, p: Vec3) -> f32 {
        hull_distance(&self.hull, Vec2::new(p.x, p.z))
    }
}

pub struct Footprints {
    pub maps: Vec<Footprint>,
    /// The rooms of the maps inside a dungeon (`inner`), by their graces.
    inner: Vec<Footprint>,
    /// The overworlds' graces (ways back out where there is no ground).
    pub overworld: Vec<LegacyGrace>,
}

impl Footprints {
    pub fn new() -> Self {
        let all = Self::from_parts(maps::legacy_graces(), &maps::legacy_maps(), maps::overworld_graces());
        #[cfg(feature = "debug-tools")]
        for f in &all.maps {
            let at = |g: &LegacyGrace| format!("{:.0?}{}", g.pos.to_array(), if maps::event_flag(g.flag) { "" } else { " unlit" });
            log!("legacy: {} in m{}, its graces: {}", maps::name(f.map), f.world, f.graces.iter().map(at).collect::<Vec<_>>().join(", "));
        }
        all
    }

    /// The footprints of the enterable dungeons from their graces (grouped
    /// by map; each in the overworld of its legacy map, m60 if unknown),
    /// and the overworld's graces.
    pub(crate) fn from_parts(graces: Vec<LegacyGrace>, legacy: &[maps::Legacy], overworld: Vec<LegacyGrace>) -> Self {
        let mut maps_out: Vec<Footprint> = Vec::new();
        for g in graces.into_iter().filter(|g| is_dungeon(g.map) || inner(g.map).is_some()) {
            match maps_out.iter_mut().find(|f| f.map.0 == g.map.0) {
                Some(f) => f.graces.push(g),
                None => {
                    let world = legacy.iter().find(|l| l.block.0 == g.map.0).map_or(60, |l| l.world);
                    maps_out.push(Footprint { map: g.map, world, graces: vec![g], hull: Vec::new() })
                }
            }
        }
        for f in &mut maps_out {
            let pts: Vec<Vec2> = f.graces.iter().map(|g| Vec2::new(g.pos.x, g.pos.z)).collect();
            f.hull = convex_hull(pts);
        }
        let (inner, maps_out) = maps_out.into_iter().partition(|f| inner(f.map).is_some());
        Self { maps: maps_out, inner, overworld }
    }

    /// The map inside a dungeon whose rooms `p` is in.
    pub fn inner_at(&self, p: Vec3, world: u8) -> Option<BlockId> {
        self.inner
            .iter()
            .find(|f| {
                let (low, high) = f.graces.iter().fold((f32::MAX, f32::MIN), |(l, h), g| (l.min(g.pos.y), h.max(g.pos.y)));
                f.world == world && f.distance(p) <= INNER_MARGIN && p.y >= low - INNER_BELOW && p.y <= high + INNER_ABOVE
            })
            .map(|f| f.map)
    }

    /// The nearest dungeon of `world` that is not loaded whose footprint
    /// the drone is over.
    pub fn unloaded_near(&self, p: Vec3, loaded: &[BlockId], world: u8) -> Option<&Footprint> {
        self.maps
            .iter()
            .filter(|f| f.world == world && !loaded.iter().any(|l| l.0 == f.map.0))
            .map(|f| (f.distance(p), f))
            .filter(|(d, _)| *d <= MARGIN)
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, f)| f)
    }

    /// The loaded dungeon whose footprint the drone is over: the one the
    /// character is already in if it is over that one too, else the nearest.
    pub fn over(&self, p: Vec3, loaded: &[eldenring::cs::BlockId], current: eldenring::cs::BlockId, world: u8) -> Option<&Footprint> {
        let mut best: Option<(f32, &Footprint)> = None;
        for f in &self.maps {
            if f.world != world || !loaded.iter().any(|l| l.0 == f.map.0) {
                continue;
            }
            let d = f.distance(p);
            if d > MARGIN {
                continue;
            }
            if f.map.0 == current.0 {
                return Some(f);
            }
            if best.is_none_or(|(bd, _)| d < bd) {
                best = Some((d, f));
            }
        }
        best.map(|(_, f)| f)
    }
}

/// A floor in the overworld (overworld metres) that makes the game load a
/// legacy dungeon when the character stands on it: `map`, or `alt` where
/// the game picks one of two by the story (Leyndell before and after Farum
/// Azula, the Divine Tower of Liurnia's two maps).
#[derive(Debug, Clone, Copy)]
pub struct Door {
    pub map: BlockId,
    pub alt: Option<BlockId>,
    pub pos: Vec3,
}

impl Door {
    /// Standing on it loads `m`.
    pub fn leads_to(&self, m: BlockId) -> bool {
        self.map.0 == m.0 || self.alt.is_some_and(|a| a.0 == m.0)
    }

    /// The overworld tile it stands in is loaded (any of its versions).
    pub fn tile_loaded(&self, loaded: &[BlockId]) -> bool {
        let (x, z) = ((self.pos.x / 256.0).round() as u8, (self.pos.z / 256.0).round() as u8);
        let world = maps::world_of(self.map);
        loaded.iter().any(|l| l.area() == world && l.block() == x && l.region() == z)
    }
}

/// The doors built into the mod: the overworld collisions the game's own
/// map data marks as the connections into each legacy dungeon
/// (ConnectCollision parts, `msb.rs`), one point on each, measured in game
/// with `hit_scan`. The Haligtree, the Isolated
/// Divine Tower and Farum Azula have none: the game only teleports there.
fn built_in() -> Vec<Door> {
    let m = |a: u8, b: u8| BlockId::from_parts(a, b, 0, 0);
    let d = |map: BlockId, alt: Option<BlockId>, x: f32, y: f32, z: f32| Door { map, alt, pos: Vec3::new(x, y, z) };
    vec![
        // Stormveil: the HitGeom on the way from the Stormgate grace to the
        // main gate (HitGeom 1236 in m60_10_09_02), and the castle's
        // connect collisions in m60_41_38 and m60_41_39.
        d(m(10, 0), None, 10474.4, 216.6, 9734.5),
        d(m(10, 0), None, 10505.2, 217.2, 9791.2),
        d(m(10, 0), None, 10417.2, 251.5, 9799.2),
        d(m(10, 0), None, 10496.3, 242.7, 9879.0),
        // Raya Lucaria: m60_35_45 and m60_35_46.
        d(m(14, 0), None, 9049.2, 285.2, 11569.1),
        d(m(14, 0), None, 8921.1, 315.9, 11719.0),
        d(m(14, 0), None, 8857.1, 321.6, 11719.0),
        // Volcano Manor: m60_36_53 and m60_36_54.
        d(m(16, 0), None, 9209.1, 977.5, 13681.0),
        d(m(16, 0), None, 9160.5, 999.0, 13783.7),
        // Leyndell: the Ashen Capital after Farum Azula, the Royal Capital
        // before, both by this floor outside the main gate (the tile is
        // m60_45_52_16 in the ashen world; Hit 1 is its connect collision
        // h455201).
        d(m(11, 5), Some(m(11, 0)), 11536.5, 1023.5, 13359.6),
        // The Ruin-Strewn Precipice: the canyon floor (m60_37_50, m60_38_50)
        // and the top (m60_37_51).
        d(m(39, 20), None, 9568.3, 237.7, 12880.1),
        d(m(39, 20), None, 9600.2, 237.8, 12856.1),
        d(m(39, 20), None, 9440.4, 659.8, 12904.0),
        // The Divine Tower of Liurnia (two maps, by the story): the bridge's
        // four tiles, m60_38_44, m60_39_44, m60_38_45, m60_39_45.
        d(m(34, 11), Some(m(34, 16)), 9830.5, 298.1, 11318.6),
        d(m(34, 11), Some(m(34, 16)), 9888.2, 301.1, 11319.7),
        d(m(34, 11), Some(m(34, 16)), 9822.9, 314.7, 11456.5),
        d(m(34, 11), Some(m(34, 16)), 9912.6, 247.3, 11463.4),
        // The Divine Tower of Caelid: all of m60_49_41's ground (Hit 0).
        d(m(34, 13), None, 12521.4, -25.4, 10543.5),
        // The Divine Tower of West Altus: m60_43_50.
        d(m(34, 12), None, 10953.5, 808.0, 12903.5),
        // The Divine Tower of East Altus: all of m60_47_51's ground (Hit 0).
        d(m(34, 14), None, 12088.5, 989.4, 13031.8),
        // The Realm of Shadow (m61, its own overworld metres).
        // Belurat, Tower Settlement: the path to its gate, Hit 1 of
        // m61_44_43 (the game loads m20_00 0.2 s after a touch).
        d(m(20, 0), None, 11385.7, 433.5, 10970.4),
        // Shadow Keep: the approach to its gate, Hit 4 and Hit 1 of
        // m61_48_46 and Hit 1 of m61_48_47 (its connect collisions).
        d(m(21, 0), None, 12305.9, 422.2, 11782.2),
        d(m(21, 0), None, 12341.7, 427.9, 11866.3),
        d(m(21, 0), None, 12329.6, 439.3, 11938.5),
        // Midra's Manse, in the Abyssal Woods: no connect collision leads
        // to it; the game loads it when the character is near. This floor
        // east of the manse (HitGeom 312 of m61_49_40) loads it in 0.7 s.
        d(m(28, 0), None, 12580.1, -539.7, 10359.7),
    ]
}

/// Whether nothing leads out of `map` from the air: the Ashen Capital, a world
/// of its own. The game loads no overworld from anywhere in it.
pub fn shut(map: BlockId) -> bool {
    (map.area(), map.block()) == (11, 5)
}

/// Floors inside a dungeon (overworld metres) where the game loads the
/// overworld by its way out, the only ones known to: the anchor's first
/// stops. The dungeon's other doors and graces are for the others, and
/// cost 2.5 s each.
pub fn exits(map: BlockId) -> Vec<Vec3> {
    let m = |a: u8, b: u8| BlockId::from_parts(a, b, 0, 0);
    let all = [
        // The Divine Tower of East Altus: the north end of its bridge
        // (HitGeom 538 of m34_14); m60_47_51 loads 0.3 s later. Its own
        // connect collisions mostly lead into Leyndell (Hit 9, on the
        // bridge, loads m11_05).
        (m(34, 14), Vec3::new(12011.8, 1024.5, 12969.4)),
        // Stormveil: a grace 70 m south-west of its doors. Raya Lucaria:
        // its west door, on its own floor (Hit 1; 52 m over the door's
        // height, which is from outside). Volcano Manor: its grace by the
        // front.
        (m(10, 0), Vec3::new(10407.7, 262.3, 9707.0)),
        (m(14, 0), Vec3::new(8857.1, 374.1, 11719.0)),
        (m(16, 0), Vec3::new(9268.8, 983.9, 13617.6)),
        // Leyndell, Royal Capital: inside its main gate (HitGeom 2149, where
        // the game's own warps into it land); m60_45_52 with its door is
        // loaded there. None of its graces does that. (The Ashen Capital has
        // no way out.)
        (m(11, 0), Vec3::new(11536.7, 1093.5, 13164.4)),
        // The Ruin-Strewn Precipice: its door at the top, itself an
        // overworld floor (Hit 1 of m60_37_51). Those at the canyon's
        // floor aren't loaded from up in it.
        (m(39, 20), Vec3::new(9440.4, 659.8, 12904.0)),
        // Belurat: its west grace (the game loads m61_44_43, with the door,
        // 1.2 s after the character stands there).
        (m(20, 0), Vec3::new(11268.8, 476.6, 11107.6)),
    ];
    all.iter().filter(|(d, _)| d.0 == map.0).map(|(_, p)| *p).collect()
}

/// Keys of the exits in an entry visit (doors are -1 - index).
pub const EXIT_KEY: i64 = -1000;

/// A map the game loads only from inside another dungeon, `parent`, and
/// the floors that make it load the one from the other (overworld metres,
/// measured in game): `door`, in the dungeon, loads the map; `out`, in the
/// map, loads the dungeon again (farther in the game has only the map).
#[derive(Debug, Clone, Copy)]
pub struct Inner {
    pub parent: BlockId,
    pub door: Vec3,
    pub out: Vec3,
}

/// Keys of an inner map's door and way out in an entry visit.
pub const INNER_KEY: i64 = -2000;
pub const INNER_OUT_KEY: i64 = -2001;

/// The key of one of the `exits`.
pub fn is_exit(key: i64) -> bool {
    INNER_KEY < key && key <= EXIT_KEY
}

/// How far around the outline of an inner map's graces, under the lowest
/// and over the highest of them, its rooms reach (metres).
const INNER_MARGIN: f32 = 15.0;
const INNER_BELOW: f32 = 5.0;
const INNER_ABOVE: f32 = 25.0;

pub fn inner(map: BlockId) -> Option<Inner> {
    let m = |a: u8, b: u8| BlockId::from_parts(a, b, 0, 0);
    match (map.area(), map.block()) {
        // Shadow Keep's storehouse (m21_01): the floor by the foot of the
        // lift that goes up to it, and its first floor.
        (21, 1) => Some(Inner {
            parent: m(21, 0),
            door: Vec3::new(12508.8, 614.0, 12098.2),
            out: Vec3::new(12529.2, 699.0, 12134.0),
        }),
        _ => None,
    }
}

/// Where the character in `from` makes the game load `to`, a map inside
/// that dungeon or the dungeon it is inside of, and the key of that place.
pub fn inner_way(from: BlockId, to: BlockId) -> Option<(Vec3, i64)> {
    let door = inner(to).filter(|i| i.parent.0 == from.0).map(|i| (i.door, INNER_KEY));
    door.or(inner(from).filter(|i| i.parent.0 == to.0).map(|i| (i.out, INNER_OUT_KEY)))
}

/// The known doors, and the learning of new ones.
pub struct Doors {
    pub list: Vec<Door>,
    /// How many built in, at the start of `list`.
    built: usize,
    /// Failed visits in a row, per door; a learned door is forgotten after
    /// FORGET_AFTER (one learned on a distant-view floor that is not loaded
    /// any more, or a dungeon the game loaded for another reason).
    failures: Vec<u32>,
    #[cfg(feature = "debug-tools")]
    file: PathBuf,
    /// The character's last change of floor: when, the floor, where.
    #[cfg(feature = "debug-tools")]
    stepped: Option<(f64, u64, Vec3)>,
    #[cfg(feature = "debug-tools")]
    prev_loaded: Option<Vec<BlockId>>,
    #[cfg(feature = "debug-tools")]
    next_check: f64,
}

const FORGET_AFTER: u32 = 3;
/// A door is new when it is this far from the known ones of its dungeon.
#[cfg(feature = "debug-tools")]
const DOOR_SPACING: f32 = 30.0;
/// How soon after the character stepped on a floor the game loads the
/// dungeon it leads to (0.6 s measured).
#[cfg(feature = "debug-tools")]
const DOOR_DELAY: f64 = 3.0;

impl Doors {
    /// The built-in doors, and in debug builds (`debug-tools`) the learned
    /// ones.
    #[cfg(not(feature = "debug-tools"))]
    pub fn load(_dir: &Path) -> Self {
        let list = built_in();
        let built = list.len();
        log!("legacy: {built} doors built in");
        let failures = vec![0; list.len()];
        Self { list, built, failures }
    }

    /// The built-in doors and the learned ones.
    #[cfg(feature = "debug-tools")]
    pub fn load(dir: &Path) -> Self {
        let file = dir.join("libfpv_eldenring_legacy.txt");
        let mut list = built_in();
        let built = list.len();
        let mut ignored = 0;
        if let Ok(text) = std::fs::read_to_string(&file) {
            // A dungeon with doors built in uses only those: learned ones
            // can be distant-view floors (they work, slowly, and leave the
            // character on the overworld's stand-in model of the dungeon).
            let learned: Vec<Door> = text.lines().filter_map(parse_line).filter(|(k, _)| *k == "door").map(|(_, d)| d).collect();
            for d in learned {
                if list[..built].iter().any(|b| b.leads_to(d.map)) {
                    ignored += 1;
                } else {
                    list.push(d);
                }
            }
        }
        log!(
            "legacy: {built} doors built in, {} learned, {ignored} learned ones ignored for dungeons with built-in doors ({})",
            list.len() - built,
            file.display()
        );
        let failures = vec![0; list.len()];
        Self { list, built, failures, file, stepped: None, prev_loaded: None, next_check: 0.0 }
    }

    /// The door can be visited (not forgotten).
    pub fn usable(&self, i: usize) -> bool {
        i < self.built || self.failures.get(i).is_some_and(|f| *f < FORGET_AFTER)
    }

    /// A visit to door `i` made the game load its dungeon, or not.
    pub fn visited(&mut self, i: usize, worked: bool) {
        let Some(f) = self.failures.get_mut(i) else { return };
        *f = if worked { 0 } else { *f + 1 };
        #[cfg(feature = "debug-tools")]
        if *f == FORGET_AFTER && i >= self.built {
            log!("legacy: the learned door of {} at {:.1?} failed {FORGET_AFTER} times in a row; forgotten", maps::name(self.list[i].map), self.list[i].pos);
            let kept: String = (self.built..self.list.len())
                .filter(|k| self.usable(*k))
                .map(|k| line("door", self.list[k]))
                .collect();
            if let Err(e) = std::fs::write(&self.file, kept) {
                log!("legacy: could not write {}: {e}", self.file.display());
            }
        }
    }

    #[cfg(feature = "debug-tools")]
    fn write(&self, kind: &str, d: Door) {
        let line = line(kind, d);
        let written = std::fs::OpenOptions::new().create(true).append(true).open(&self.file).and_then(|mut f| f.write_all(line.as_bytes()));
        if let Err(e) = written {
            log!("legacy: could not write {}: {e}", self.file.display());
        }
    }

    /// Some door built into the mod leads to `m`.
    #[cfg(feature = "debug-tools")]
    pub fn built_in_for(&self, m: BlockId) -> bool {
        self.list[..self.built].iter().any(|d| d.leads_to(m))
    }

    /// The character stepped on another floor (`pos`: overworld metres).
    #[cfg(feature = "debug-tools")]
    pub fn stepped(&mut self, now: f64, hit: u64, pos: Option<Vec3>) {
        self.stepped = pos.map(|p| (now, hit, p));
    }

    /// Every frame: a dungeon the game loaded right after the character
    /// stepped on an overworld floor makes that floor a door.
    #[cfg(feature = "debug-tools")]
    pub fn tick(&mut self, now: f64) {
        if now < self.next_check {
            return;
        }
        self.next_check = now + 0.25;
        let loaded = maps::loaded();
        let Some(prev) = self.prev_loaded.replace(loaded.clone()) else { return };
        let Some((at, hit, pos)) = self.stepped else { return };
        let world = maps::hit_block(hit).area();
        if now - at > DOOR_DELAY || !maps::is_world(world) {
            return;
        }
        for m in loaded
            .iter()
            .filter(|m| is_dungeon(**m) && maps::world_of(**m) == world && !prev.iter().any(|p| p.0 == m.0))
        {
            // Learned only for dungeons without built-in doors (the DLC's).
            if self.built_in_for(*m) || self.list.iter().any(|d| d.leads_to(*m) && (d.pos - pos).length() < DOOR_SPACING) {
                continue;
            }
            let d = Door { map: *m, alt: None, pos };
            log!(
                "legacy door learned: the character stood on {} at {:.1?} {:.2} s before the game loaded {}",
                maps::hit_name(hit),
                pos,
                now - at,
                maps::name(*m)
            );
            self.list.push(d);
            self.failures.push(0);
            self.write("door", d);
        }
    }
}

#[cfg(feature = "debug-tools")]
fn line(kind: &str, d: Door) -> String {
    format!("{kind} {} {:.1} {:.1} {:.1}\n", maps::name(d.map), d.pos.x, d.pos.y, d.pos.z)
}

#[cfg(feature = "debug-tools")]
fn parse_line(line: &str) -> Option<(&str, Door)> {
    let mut it = line.split_whitespace();
    let kind = it.next()?;
    let name = it.next()?.strip_prefix('m')?;
    let parts: Vec<u8> = name.split('_').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    let [a, b, r, i] = parts[..] else { return None };
    let v: Vec<f32> = it.map(|p| p.parse().ok()).collect::<Option<_>>()?;
    let [x, y, z] = v[..] else { return None };
    Some((kind, Door { map: BlockId::from_parts(a, b, r, i), alt: None, pos: Vec3::new(x, y, z) }))
}

/// Convex hull (counter-clockwise, Andrew's monotone chain).
fn convex_hull(mut pts: Vec<Vec2>) -> Vec<Vec2> {
    pts.sort_by(|a, b| a.x.total_cmp(&b.x).then(a.y.total_cmp(&b.y)));
    pts.dedup_by(|a, b| (*a - *b).length() < 0.01);
    if pts.len() < 3 {
        return pts;
    }
    let cross = |o: Vec2, a: Vec2, b: Vec2| (a - o).perp_dot(b - o);
    let mut lower: Vec<Vec2> = Vec::new();
    for &p in &pts {
        while lower.len() >= 2 && cross(lower[lower.len() - 2], lower[lower.len() - 1], p) <= 0.0 {
            lower.pop();
        }
        lower.push(p);
    }
    let mut upper: Vec<Vec2> = Vec::new();
    for &p in pts.iter().rev() {
        while upper.len() >= 2 && cross(upper[upper.len() - 2], upper[upper.len() - 1], p) <= 0.0 {
            upper.pop();
        }
        upper.push(p);
    }
    lower.pop();
    upper.pop();
    lower.extend(upper);
    lower
}

fn segment_distance(a: Vec2, b: Vec2, p: Vec2) -> f32 {
    let ab = b - a;
    let t = if ab.length_squared() > 0.0 { ((p - a).dot(ab) / ab.length_squared()).clamp(0.0, 1.0) } else { 0.0 };
    (a + ab * t - p).length()
}

/// Distance from a convex hull (0 inside it).
fn hull_distance(hull: &[Vec2], p: Vec2) -> f32 {
    match hull.len() {
        0 => f32::MAX,
        1 => (hull[0] - p).length(),
        2 => segment_distance(hull[0], hull[1], p),
        n => {
            let inside = (0..n).all(|i| (hull[(i + 1) % n] - hull[i]).perp_dot(p - hull[i]) >= 0.0);
            if inside {
                return 0.0;
            }
            (0..n).map(|i| segment_distance(hull[i], hull[(i + 1) % n], p)).fold(f32::MAX, f32::min)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hull_and_distance() {
        let h = convex_hull(vec![
            Vec2::new(0.0, 0.0),
            Vec2::new(10.0, 0.0),
            Vec2::new(10.0, 10.0),
            Vec2::new(0.0, 10.0),
            Vec2::new(5.0, 5.0),
        ]);
        assert_eq!(h.len(), 4);
        assert_eq!(hull_distance(&h, Vec2::new(5.0, 5.0)), 0.0);
        assert!((hull_distance(&h, Vec2::new(15.0, 5.0)) - 5.0).abs() < 1e-4);
        assert!((hull_distance(&h, Vec2::new(-3.0, -4.0)) - 5.0).abs() < 1e-4);
        assert!((hull_distance(&[Vec2::new(0.0, 0.0)], Vec2::new(3.0, 4.0)) - 5.0).abs() < 1e-4);
        // Two graces: the distance to the line between them.
        let two = [Vec2::new(0.0, 0.0), Vec2::new(10.0, 0.0)];
        assert!((hull_distance(&two, Vec2::new(5.0, 3.0)) - 3.0).abs() < 1e-4);
        assert!((hull_distance(&two, Vec2::new(13.0, 4.0)) - 5.0).abs() < 1e-4);
        assert_eq!(hull_distance(&[], Vec2::ZERO), f32::MAX);
    }

    #[test]
    fn enterable_dungeons() {
        let m = |a: u8, b: u8| BlockId::from_parts(a, b, 0, 0);
        for (a, b) in [(10, 0), (11, 0), (11, 5), (14, 0), (16, 0), (34, 11), (34, 14), (39, 20), (20, 0), (21, 0), (28, 0)] {
            assert!(is_dungeon(m(a, b)), "m{a}_{b:02} is entered");
        }
        // Reached only by the game's teleports, or only from inside
        // another dungeon; and the maps that aren't legacy dungeons.
        for (a, b) in [(15, 0), (13, 0), (34, 15), (11, 10), (20, 1), (21, 1), (21, 2), (12, 1), (30, 0), (60, 42), (61, 46)] {
            assert!(!is_dungeon(m(a, b)), "m{a}_{b:02} is not entered");
        }
    }

    #[test]
    fn built_in_doors_lead_to_enterable_dungeons() {
        for d in built_in() {
            assert!(is_dungeon(d.map), "door at {:?} leads to {:?}", d.pos, d.map);
            assert!(d.pos.is_finite());
        }
    }

    #[cfg(feature = "debug-tools")]
    #[test]
    fn door_lines() {
        let (k, d) = parse_line("door m10_00_00_00 10474.4 216.6 9734.5").unwrap();
        assert_eq!(k, "door");
        assert_eq!((d.map.area(), d.map.block()), (10, 0));
        assert!((d.pos.x - 10474.4).abs() < 1e-3);
        assert_eq!(parse_line("anchor m14_00_00_00 1 2 3").unwrap().0, "anchor");
        assert!(parse_line("door m10_00_00 1 2 3").is_none());
        assert!(parse_line("door m10_00_00_00 1 2").is_none());
        assert!(parse_line("").is_none());
    }

    fn grace(map: BlockId, x: f32, z: f32) -> LegacyGrace {
        LegacyGrace { map, pos: Vec3::new(x, 100.0, z), flag: 0 }
    }

    /// A dungeon whose graces stand on the corners of a square of side
    /// `side` from (x0, z0).
    fn square(map: BlockId, world: u8, x0: f32, z0: f32, side: f32) -> Footprint {
        let graces = vec![grace(map, x0, z0), grace(map, x0 + side, z0), grace(map, x0, z0 + side), grace(map, x0 + side, z0 + side)];
        let hull = convex_hull(graces.iter().map(|g| Vec2::new(g.pos.x, g.pos.z)).collect());
        Footprint { map, world, graces, hull }
    }

    fn m(a: u8, b: u8) -> BlockId {
        BlockId::from_parts(a, b, 0, 0)
    }

    #[test]
    fn hulls_drop_inner_duplicate_and_collinear_points() {
        let h = convex_hull(vec![
            Vec2::new(0.0, 0.0),
            Vec2::new(5.0, 0.0),
            Vec2::new(10.0, 0.0),
            Vec2::new(10.0, 10.0),
            Vec2::new(0.0, 10.0),
            Vec2::new(0.0, 10.001),
            Vec2::new(4.0, 6.0),
        ]);
        assert_eq!(h.len(), 4);
        assert!(!h.contains(&Vec2::new(5.0, 0.0)));
        assert!(!h.contains(&Vec2::new(4.0, 6.0)));
    }

    #[test]
    fn segment_distance_measures_to_the_nearest_point() {
        let (a, b) = (Vec2::new(0.0, 0.0), Vec2::new(10.0, 0.0));
        assert_eq!(segment_distance(a, b, Vec2::new(5.0, 3.0)), 3.0);
        assert_eq!(segment_distance(a, b, Vec2::new(-4.0, 3.0)), 5.0);
        assert_eq!(segment_distance(a, b, Vec2::new(13.0, 4.0)), 5.0);
        assert_eq!(segment_distance(a, a, Vec2::new(3.0, 4.0)), 5.0);
        assert_eq!(hull_distance(&[], Vec2::ZERO), f32::MAX);
    }

    #[test]
    fn footprints_measure_level_distance() {
        let f = square(m(10, 0), 60, 0.0, 0.0, 100.0);
        assert_eq!(f.distance(Vec3::new(50.0, 900.0, 50.0)), 0.0);
        assert!((f.distance(Vec3::new(150.0, 0.0, 50.0)) - 50.0).abs() < 1e-3);
    }

    #[test]
    fn the_drone_is_over_a_loaded_dungeon_within_the_margin() {
        let fps = Footprints { maps: vec![square(m(10, 0), 60, 0.0, 0.0, 100.0)], inner: Vec::new(), overworld: Vec::new() };
        let loaded = [m(10, 0)];
        let none = BlockId::from_parts(60, 42, 36, 0);
        assert!(fps.over(Vec3::new(50.0, 0.0, 50.0), &loaded, none, 60).is_some());
        assert!(fps.over(Vec3::new(100.0 + MARGIN - 1.0, 0.0, 50.0), &loaded, none, 60).is_some());
        assert!(fps.over(Vec3::new(100.0 + MARGIN + 1.0, 0.0, 50.0), &loaded, none, 60).is_none());
        assert!(fps.over(Vec3::new(50.0, 0.0, 50.0), &[], none, 60).is_none(), "not loaded");
        assert!(fps.over(Vec3::new(50.0, 0.0, 50.0), &loaded, none, 61).is_none(), "other world");
    }

    #[test]
    fn over_prefers_the_dungeon_the_character_is_in() {
        let fps = Footprints {
            maps: vec![square(m(10, 0), 60, 0.0, 0.0, 100.0), square(m(14, 0), 60, 120.0, 0.0, 100.0)],
            inner: Vec::new(),
            overworld: Vec::new(),
        };
        let loaded = [m(10, 0), m(14, 0)];
        let p = Vec3::new(115.0, 0.0, 50.0); // nearer m14's outline
        let world_block = BlockId::from_parts(60, 42, 36, 0);
        assert_eq!(fps.over(p, &loaded, world_block, 60).unwrap().map.0, m(14, 0).0);
        assert_eq!(fps.over(p, &loaded, m(10, 0), 60).unwrap().map.0, m(10, 0).0);
        // Nearer the first one listed: that one.
        assert_eq!(fps.over(Vec3::new(105.0, 0.0, 50.0), &loaded, world_block, 60).unwrap().map.0, m(10, 0).0);
    }

    #[test]
    fn unloaded_near_finds_the_nearest_dungeon_not_loaded() {
        let fps = Footprints {
            maps: vec![square(m(10, 0), 60, 0.0, 0.0, 100.0), square(m(14, 0), 60, 1000.0, 0.0, 100.0)],
            inner: Vec::new(),
            overworld: Vec::new(),
        };
        assert_eq!(fps.unloaded_near(Vec3::new(50.0, 0.0, 50.0), &[], 60).unwrap().map.0, m(10, 0).0);
        assert!(fps.unloaded_near(Vec3::new(50.0, 0.0, 50.0), &[m(10, 0)], 60).is_none());
        assert!(fps.unloaded_near(Vec3::new(500.0, 0.0, 50.0), &[], 60).is_none());
        // Two near: the nearer one.
        let two = Footprints {
            maps: vec![square(m(10, 0), 60, 0.0, 0.0, 100.0), square(m(14, 0), 60, 130.0, 0.0, 100.0)],
            inner: Vec::new(),
            overworld: Vec::new(),
        };
        assert_eq!(two.unloaded_near(Vec3::new(120.0, 0.0, 50.0), &[], 60).unwrap().map.0, m(14, 0).0);
        assert_eq!(two.unloaded_near(Vec3::new(105.0, 0.0, 50.0), &[], 60).unwrap().map.0, m(10, 0).0);
    }

    #[test]
    fn doors_lead_to_their_map_or_its_alternative() {
        let d = Door { map: m(11, 0), alt: Some(m(11, 5)), pos: Vec3::ZERO };
        assert!(d.leads_to(m(11, 0)) && d.leads_to(m(11, 5)));
        assert!(!d.leads_to(m(10, 0)));
        let single = Door { map: m(10, 0), alt: None, pos: Vec3::ZERO };
        assert!(!single.leads_to(m(11, 5)));
    }

    #[test]
    fn a_door_needs_its_overworld_tile_loaded() {
        let d = Door { map: m(10, 0), alt: None, pos: Vec3::new(10474.4, 216.6, 9734.5) };
        assert!(d.tile_loaded(&[BlockId::from_parts(60, 41, 38, 0)]));
        assert!(d.tile_loaded(&[BlockId::from_parts(60, 41, 38, 2)]), "any version of the tile");
        assert!(!d.tile_loaded(&[BlockId::from_parts(60, 42, 38, 0)]));
        assert!(!d.tile_loaded(&[BlockId::from_parts(61, 41, 38, 0)]), "the other overworld");
        let dlc = Door { map: m(20, 0), alt: None, pos: Vec3::new(44.0 * 256.0, 0.0, 43.0 * 256.0) };
        assert!(dlc.tile_loaded(&[BlockId::from_parts(61, 44, 43, 0)]));
    }

    #[test]
    fn the_known_ways_out_are_their_dungeons_own() {
        for map in [m(10, 0), m(11, 0), m(14, 0), m(16, 0), m(20, 0), m(34, 14), m(39, 20)] {
            let out = exits(map);
            assert_eq!(out.len(), 1, "{map:?}");
            let door = |d: &Door| d.leads_to(map) && d.pos.distance(out[0]) < 250.0;
            assert!(built_in().iter().any(door), "a door near it: {map:?}");
        }
        assert!(exits(m(15, 0)).is_empty() && exits(m(11, 5)).is_empty(), "no way out: the Haligtree, the Ashen Capital");
        assert!(shut(m(11, 5)) && ![m(11, 0), m(11, 10), m(15, 0), m(10, 0)].into_iter().any(shut));
        assert!(is_exit(EXIT_KEY) && is_exit(EXIT_KEY - 1));
        assert!(![71001, 0, -1, -30, INNER_KEY, INNER_OUT_KEY].into_iter().any(is_exit), "graces, doors, maps inside");
    }

    #[test]
    fn built_in_doors_stay_usable_after_failures() {
        let mut d = Doors::load(&std::env::temp_dir().join("elden-ring-fpv-no-such-dir"));
        assert!(d.list.len() >= 20);
        for _ in 0..10 {
            d.visited(0, false);
        }
        assert!(d.usable(0));
        assert!(!d.usable(d.list.len() + 5));
        d.visited(d.list.len() + 5, false); // out of range: ignored
        // A learned door is forgotten after its failures.
        d.list.push(d.list[0]);
        d.failures.push(0);
        let learned = d.list.len() - 1;
        assert!(d.usable(learned));
        for _ in 0..FORGET_AFTER {
            d.visited(learned, false);
        }
        assert!(!d.usable(learned));
    }

    #[test]
    fn footprints_group_the_graces_of_each_enterable_dungeon() {
        let stormveil = m(10, 0);
        let belurat = BlockId::from_parts(20, 0, 0, 0);
        let roundtable = BlockId::from_parts(11, 10, 0, 0);
        let graces = vec![
            grace(stormveil, 0.0, 0.0),
            grace(belurat, 500.0, 500.0),
            grace(stormveil, 100.0, 0.0),
            grace(stormveil, 0.0, 100.0),
            grace(roundtable, 9.0, 9.0),
        ];
        let legacy = [maps::Legacy { block: belurat, origin: Vec3::ZERO, world: 61 }];
        let fps = Footprints::from_parts(graces, &legacy, vec![grace(m(60, 42), 1.0, 1.0)]);
        let maps: Vec<i32> = fps.maps.iter().map(|f| f.map.0).collect();
        assert_eq!(maps, vec![stormveil.0, belurat.0], "the Roundtable is no dungeon to enter");
        assert_eq!(fps.maps[0].graces.len(), 3);
        assert_eq!(fps.maps[0].hull.len(), 3);
        assert_eq!((fps.maps[0].world, fps.maps[1].world), (60, 61));
        assert_eq!(fps.overworld.len(), 1);
    }

    #[test]
    fn a_dungeon_with_one_grace_has_a_point_for_its_footprint() {
        let fps = Footprints::from_parts(vec![grace(m(16, 0), 5.0, 7.0)], &[], Vec::new());
        assert_eq!(fps.maps[0].hull, vec![Vec2::new(5.0, 7.0)]);
        assert!((fps.maps[0].distance(Vec3::new(8.0, 300.0, 11.0)) - 5.0).abs() < 1e-4);
    }
}
