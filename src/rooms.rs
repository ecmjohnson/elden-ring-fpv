//! The rooms of a dungeon that the game draws.
//!
//! In a legacy dungeon the game draws by the floor the character stands on:
//! each floor has the bit of its room, and each piece of the map lists the
//! rooms it is seen from. A walking player doesn't notice, but a drone is in
//! the next room within a second, sees several at once from the air, and the
//! character only follows it from floor to floor: rooms were missing, or came
//! in while it flew through them.
//!
//! So during a flight the floors under the drone, along its way and in its
//! view get each other's bits too: whichever of them the character stands on,
//! the game draws the rooms of all of them, and it loads them as early. (With
//! the bits of all rooms of a dungeon it draws 30 frames a second.) A floor
//! the drone has left gets its own bits back, and all do at the flight's end.
//!
//! When the character stands on an asset (a roof, a bridge, in some dungeons
//! every floor there is), the game draws by the map's own floor of the
//! asset's room instead: those have the bits of that room too, and get the
//! others' with it.

use std::collections::HashMap;

use eldenring::cs::{BlockId, ChrIns};
use glam::Vec3;

use crate::msb::rd;
use crate::{game, log, maps};

pub type Bits = [u32; 8];

/// Where the bits of its room are: in a map collision (HitIns), in an asset's
/// (CSWorldGeomHitIns), and in the character, which has those of the floor it
/// stepped on last (by them the game loads what it draws). And a floor's own
/// handle (eldenring.exe 2.7.2.0).
const HIT_ROOM: usize = 0xf0;
const ASSET_ROOM: usize = 0x48;
const CHR_ROOM: usize = 0x27c;
const HANDLE: usize = 0x08;
/// The map's own floors (HitIns) stand one after the other in memory, by
/// their numbers from 0 on, this far apart.
pub(crate) const HIT_SIZE: usize = 0x368;

/// The floors looked for: under where the drone is in so many seconds, and
/// under what is so many metres ahead in its view.
const AHEAD: [f32; 7] = [0.0, 0.5, 1.0, 1.5, 2.0, 2.5, 3.0];
const VIEW: [f32; 4] = [15.0, 30.0, 50.0, 75.0];
/// So many of them each frame, down to so far below.
const PER_FRAME: usize = 3;
const REACH: f32 = 200.0;
/// How long a floor counts after it was last found.
const KEEP: f64 = 4.0;
/// So many bodies looked at each frame until one is of a floor of the map's.
const PER_LOOK: u32 = 256;

/// Test (`set room 80`, `set room -80`): rooms that count too; the rooms that
/// count now.
#[cfg(feature = "debug-tools")]
pub static MORE: std::sync::Mutex<(Bits, Bits)> = std::sync::Mutex::new(([0; 8], [0; 8]));

struct Floor {
    object: usize,
    own: Bits,
    /// What it has now.
    has: Bits,
    seen: f64,
}

#[derive(Default)]
pub struct Rooms {
    floors: HashMap<u64, Floor>,
    next: usize,
    /// The own floors of the map `of`: handle, object, room.
    map: Vec<(u64, usize, Bits)>,
    of: i32,
    body: u32,
    /// The floors aren't as expected (another version of the game): left alone.
    off: bool,
}

fn or(a: Bits, b: Bits) -> Bits {
    std::array::from_fn(|i| a[i] | b[i])
}

/// The address of a floor's bits, while it is still that floor.
fn place(object: usize, handle: u64) -> Option<usize> {
    let at = object + if handle as u32 >> 28 == 0 { HIT_ROOM } else { ASSET_ROOM };
    (rd::<u64>(object + HANDLE) == Some(handle) && crate::msb::readable(at, size_of::<Bits>())).then_some(at)
}

fn write(at: usize, bits: Bits) {
    // SAFETY: `place` found the floor there, this frame, on the game's thread.
    unsafe { std::ptr::write_unaligned(at as *mut Bits, bits) }
}

fn chr_bits(chr: &mut ChrIns) -> *mut Bits {
    (chr as *mut ChrIns as usize + CHR_ROOM) as *mut Bits
}

impl Rooms {
    /// Each frame of a flight with the character on the floor `hit` of the
    /// dungeon `map`: the drone at `from`, on its way and in its view.
    #[allow(clippy::too_many_arguments)]
    pub fn frame(&mut self, chr: &mut ChrIns, map: BlockId, hit: u64, from: Vec3, vel: Vec3, view: Vec3, now: f64) {
        if self.off {
            return;
        }
        self.learn(map);
        for _ in 0..PER_FRAME {
            let i = self.next % (AHEAD.len() + VIEW.len());
            self.next = i + 1;
            let to = if i < AHEAD.len() { vel * AHEAD[i] } else { view * VIEW[i - AHEAD.len()] };
            // (From the drone's height at least: a dive ends on a floor.)
            self.find(from + Vec3::new(to.x, to.y.max(0.0) + 0.5, to.z), map, now);
        }
        if !self.floors.contains_key(&hit) {
            // The one it stands on, not under the drone (at a grace).
            if let Some(p) = game::physics(chr) {
                let at = Vec3::new(p.position.0, p.position.1, p.position.2);
                self.find(at + Vec3::Y * 0.5, map, now);
            }
        }
        let chr = chr_bits(chr);
        let stood = unsafe { chr.read_unaligned() };
        if let Some(f) = self.floors.get(&hit).filter(|f| f.has == f.own && f.own != [0; 8] && or(stood, f.own) != stood) {
            log!("rooms: {} has {:08x?}, the character {stood:08x?}: not this game's build; the rooms stay as they are", maps::hit_name(hit), f.own);
            self.off = true;
            return;
        }
        // What it stands on, whichever it is (not every one is found).
        self.rooms_of(self.floors.get(&hit).map_or(stood, |f| f.own), now);
        let counts = |h: &u64, f: &Floor| *h == hit || now - f.seen < KEEP;
        let all = self.floors.iter().filter(|(h, f)| counts(h, f)).fold([0; 8], |a, (_, f)| or(a, f.own));
        #[cfg(feature = "debug-tools")]
        let all = MORE.lock().map_or(all, |mut m| {
            m.1 = all;
            or(all, m.0)
        });
        self.floors.retain(|h, f| {
            let Some(at) = place(f.object, *h) else { return false };
            let stays = counts(h, f);
            let bits = if stays { all } else { f.own };
            if f.has != bits {
                write(at, bits);
                f.has = bits;
            }
            stays
        });
        if self.floors.contains_key(&hit) && or(stood, all) != stood {
            unsafe { chr.write_unaligned(or(stood, all)) };
        }
    }

    /// The bits of a floor's own room, whatever it has for now.
    #[cfg(feature = "debug-tools")]
    pub fn own(&self, handle: u64, object: usize) -> Option<Bits> {
        let had = self.floors.get(&handle).filter(|f| f.object == object).map(|f| f.own);
        had.or_else(|| place(object, handle).and_then(rd::<Bits>))
    }

    /// The floor under `at`, if it is one of `map`.
    fn find(&mut self, at: Vec3, map: BlockId, now: f64) {
        let Some(hit) = game::cast_ray_body(at, -Vec3::Y * REACH, game::RAY_FILTER_MAP) else { return };
        let Some(bodies) = game::bodies() else { return };
        let (Some(handle), Some(object)) = (bodies.floor(hit.body), bodies.object(hit.body)) else { return };
        if maps::hit_block(handle).0 != map.0 {
            return;
        }
        self.seen(handle, object, now);
        if let Some(own) = self.floors.get(&handle).filter(|_| handle as u32 >> 28 != 0).map(|f| f.own) {
            self.rooms_of(own, now);
        }
    }

    fn seen(&mut self, handle: u64, object: usize, now: f64) {
        // (Its map was loaded again since: another object.)
        if let Some(f) = self.floors.get_mut(&handle).filter(|f| f.object == object) {
            f.seen = now;
        } else if let Some(own) = place(object, handle).and_then(rd::<Bits>) {
            self.floors.insert(handle, Floor { object, own, has: own, seen: now });
        }
    }

    /// The map's own floors of the rooms `of`.
    fn rooms_of(&mut self, of: Bits, now: f64) {
        let theirs: Vec<_> = self.map.iter().filter(|f| f.2 != [0; 8] && or(f.2, of) == of).map(|f| (f.0, f.1)).collect();
        for (handle, object) in theirs {
            self.seen(handle, object, now);
        }
    }

    /// Finds `map`'s own floors, once, by any body of theirs.
    fn learn(&mut self, map: BlockId) {
        if self.of == map.0 && self.map.first().is_some_and(|f| place(f.1, f.0).is_some()) {
            return;
        }
        self.map.clear();
        self.of = map.0;
        let Some(bodies) = game::bodies() else { return };
        for _ in 0..PER_LOOK.min(bodies.count()) {
            let id = self.body % bodies.count();
            self.body = id + 1;
            let (Some(handle), Some(object)) = (bodies.floor(id), bodies.object(id)) else { continue };
            if handle as u32 >> 28 != 0 || maps::hit_block(handle).0 != map.0 {
                continue;
            }
            let n = handle as usize & 0xf_ffff;
            let first = object.wrapping_sub(n * HIT_SIZE);
            let own = |i: usize| {
                let (h, o) = (handle - n as u64 + i as u64, first.wrapping_add(i * HIT_SIZE));
                let has = place(o, h).and_then(rd::<Bits>)?;
                Some((h, o, self.floors.get(&h).filter(|f| f.object == o).map_or(has, |f| f.own)))
            };
            let floors: Vec<_> = (0..0xf_ffff).map_while(own).collect();
            if floors.len() > n {
                log!("rooms: {} has {} floors of its own", maps::name(map), floors.len());
                self.map = floors;
                return;
            }
        }
    }

    /// Every floor its own bits again: the flight, or its part in the
    /// dungeon, is over, or the goggles are off.
    pub fn end(&mut self) {
        if self.floors.is_empty() {
            return;
        }
        let hit = game::main_player().map(|p| maps::current_hit(p));
        for (h, f) in self.floors.drain() {
            if let Some(at) = place(f.object, h).filter(|_| f.has != f.own) {
                write(at, f.own);
            }
            if let Some(p) = game::main_player().filter(|_| hit == Some(h)) {
                unsafe { chr_bits(&mut p.chr_ins).write_unaligned(f.own) };
            }
        }
    }
}

impl Drop for Rooms {
    fn drop(&mut self) {
        self.end();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::testing::{FakeGame, HavokBody, MAP_LAYER, Plane, plane, set_havok, set_world};

    const M14: u64 = 0x0e00_0000;
    const SHAPE: [u8; 0x50] = [0; 0x50];

    fn hit(n: u64) -> u64 {
        M14 << 32 | n
    }

    /// The fake game with these floors (their handles, body by body) and the
    /// character on the first of them, whose bit is the body's number + 1.
    fn dungeon(floors: &[u64]) -> (FakeGame, crate::testing::Globals) {
        let g = crate::testing::globals();
        let mut game = FakeGame::in_game(Vec3::ZERO, 100);
        set_havok(&floors.iter().map(|f| Some(HavokBody { shape: SHAPE.as_ptr() as usize, layer: MAP_LAYER, pos: Vec3::ZERO, rot: glam::Quat::IDENTITY, moving: false, floor: *f })).collect::<Vec<_>>());
        for i in 0..floors.len() {
            set(i, bit(i));
        }
        game.set_hit(floors[0]);
        in_room(0);
        (game, g)
    }

    fn chr() -> &'static mut ChrIns {
        &mut game::main_player().unwrap().chr_ins
    }

    fn at(i: usize) -> usize {
        let b = game::bodies().unwrap();
        place(b.object(i as u32).unwrap(), b.floor(i as u32).unwrap()).unwrap()
    }

    /// The character has the bits of body `i`'s floor.
    pub(crate) fn in_room(i: usize) {
        unsafe { chr_bits(chr()).write_unaligned(bit(i)) };
    }

    pub(crate) fn set(i: usize, bits: Bits) {
        write(at(i), bits);
    }

    pub(crate) fn has(i: usize) -> Bits {
        rd(at(i)).unwrap()
    }

    pub(crate) fn bit(i: usize) -> Bits {
        let mut b = [0; 8];
        b[(i + 1) / 32] = 1 << ((i + 1) % 32);
        b
    }

    pub(crate) fn bits(of: &[usize]) -> Bits {
        of.iter().fold([0; 8], |a, i| or(a, bit(*i)))
    }

    /// The drone 10 m up over the floor of body `i` alone, for `frames`.
    fn over(r: &mut Rooms, i: usize, frames: usize, now: f64) {
        set_world(&[Plane { body: i as u32, ..plane(Vec3::ZERO, Vec3::Y) }]);
        for _ in 0..frames {
            r.frame(chr(), BlockId(M14 as i32), rd_hit(), Vec3::Y * 10.0, Vec3::X, Vec3::Z, now);
        }
    }

    fn rd_hit() -> u64 {
        maps::current_hit(game::main_player().unwrap())
    }

    #[test]
    fn floors_on_the_way_have_each_others_rooms_until_they_are_left() {
        // A map collision, an asset, another map's floor, a third of its own.
        let (mut game, _g) = dungeon(&[hit(1), hit(0x8ff0_0002), 0x3c2a_2400_0000_0001, hit(3)]);
        let mut r = Rooms::default();
        over(&mut r, 0, 1, 0.0);
        assert_eq!(has(0), bit(0), "alone");
        over(&mut r, 1, 1, 1.0);
        assert_eq!([has(0), has(1)], [bits(&[0, 1]); 2], "the drone is over the next");
        assert_eq!(unsafe { *chr_bits(chr()) }, bits(&[0, 1]), "and it is loaded");
        over(&mut r, 2, 20, 1.5);
        assert_eq!([has(2), has(3)], [bit(2), bit(3)], "not another map's, nor one not seen");
        // The character steps onto the asset, which has them all already.
        game.set_hit(hit(0x8ff0_0002));
        over(&mut r, 3, 1, 3.0);
        assert_eq!([has(0), has(1), has(3)], [bits(&[0, 1, 3]); 3]);
        // The first is left: its own again, and the others without it.
        over(&mut r, 3, 1, 4.5);
        assert_eq!([has(0), has(1), has(3)], [bit(0), bits(&[1, 3]), bits(&[1, 3])]);
        // The one it stands on counts however long ago the drone was over it.
        over(&mut r, 3, 1, 60.0);
        assert_eq!(has(1), bits(&[1, 3]));
        // The flight ends: all as they were, the character's too.
        drop(r);
        assert_eq!([has(0), has(1), has(3)], [bit(0), bit(1), bit(3)]);
        assert_eq!(unsafe { *chr_bits(chr()) }, bit(1));
        set_havok(&[]);
    }

    #[test]
    fn the_way_ahead_and_the_view_are_looked_at_in_turn() {
        let (_game, _g) = dungeon(&[hit(1), hit(2)]);
        let mut r = Rooms::default();
        // Floor 2 rises out of floor 1 from 38 m to the east.
        set_world(&[Plane { body: 0, ..plane(Vec3::ZERO, Vec3::Y) }, Plane { body: 1, ..plane(Vec3::X * 38.0, Vec3::new(-1.0, 1.0, 0.0)) }]);
        let mut frames = |vel: Vec3, view: Vec3, now: f64| {
            for _ in 0..4 {
                r.frame(chr(), BlockId(M14 as i32), hit(1), Vec3::Y * 60.0, vel, view, now);
            }
            has(1) == bits(&[0, 1])
        };
        assert!(!frames(Vec3::X * 5.0, Vec3::Z, 0.0), "15 m on in 3 s");
        assert!(frames(Vec3::X * 15.0, Vec3::Z, 1.0), "45 m on");
        assert!(!frames(Vec3::ZERO, Vec3::Z, 10.0), "hovering");
        assert!(frames(Vec3::ZERO, Vec3::X, 11.0), "looking there");
        set_havok(&[]);
    }

    #[test]
    fn a_character_away_from_the_drone_has_its_floor_found_under_it() {
        let (_game, _g) = dungeon(&[hit(1), hit(2)]);
        // At a grace (at the origin); the drone 100 m off, over floor 2.
        set_world(&[Plane { body: 0, ..plane(Vec3::ZERO, Vec3::Y) }, Plane { body: 1, ..plane(Vec3::X * 60.0, Vec3::new(-1.0, 1.0, 0.0)) }]);
        let mut r = Rooms::default();
        r.frame(chr(), BlockId(M14 as i32), hit(1), Vec3::new(100.0, 60.0, 0.0), Vec3::ZERO, Vec3::Y, 0.0);
        assert_eq!([has(0), has(1)], [bits(&[0, 1]); 2]);
        set_havok(&[]);
    }

    #[test]
    fn on_an_asset_the_maps_floor_of_its_room_has_the_others_rooms_too() {
        // The map's own floors 0 to 2, and assets in the rooms of 1 and 2.
        let (roof, bridge) = (hit(0x8ff0_0005), hit(0x8ff0_0006));
        let (mut game, _g) = dungeon(&[hit(0), hit(1), hit(2), roof, bridge]);
        set(3, bit(1));
        set(4, bit(2));
        let mut r = Rooms::default();
        // The drone finds assets only. It stands on the roof.
        game.set_hit(roof);
        in_room(1);
        crate::log::take_lines();
        over(&mut r, 3, 1, 0.0);
        assert!(crate::log::take_lines().iter().any(|l| l == "rooms: m14_00_00_00 has 3 floors of its own"));
        assert_eq!([has(1), has(3)], [bit(1); 2]);
        over(&mut r, 4, 1, 1.0);
        assert_eq!([has(1), has(2), has(3), has(4)], [bits(&[1, 2]); 4], "the game draws by floor 1 there");
        assert_eq!(has(0), bit(0), "not by one of a room it isn't near");
        // Left for the bridge: its floor keeps both for a while.
        game.set_hit(bridge);
        over(&mut r, 4, 1, 3.0);
        assert_eq!([has(1), has(2)], [bits(&[1, 2]); 2]);
        over(&mut r, 4, 1, 6.0);
        assert_eq!([has(1), has(2)], [bit(1), bit(2)]);
        drop(r);
        assert_eq!([has(1), has(2), has(3), has(4)], [bit(1), bit(2), bit(1), bit(2)]);
        set_havok(&[]);
    }

    #[test]
    fn an_asset_no_ray_finds_has_the_floor_of_the_room_the_character_got() {
        let (mut game, _g) = dungeon(&[hit(0), hit(1), hit(0x8ff0_0005), hit(0x8ff0_0006)]);
        set(2, bit(0));
        set(3, bit(1));
        // It stands on asset 6, under asset 5, which is all the rays see.
        game.set_hit(hit(0x8ff0_0006));
        in_room(1);
        let mut r = Rooms::default();
        over(&mut r, 2, 2, 0.0);
        assert_eq!([has(0), has(1)], [bits(&[0, 1]); 2]);
        assert_eq!(has(3), bit(1), "not found itself");
        drop(r);
        assert_eq!([has(0), has(1)], [bit(0), bit(1)]);
        set_havok(&[]);
    }

    #[test]
    fn a_map_loaded_anew_has_its_floors_looked_for_again() {
        let floors = [hit(0x8ff0_0005), hit(0), hit(1)];
        let (mut game, _g) = dungeon(&floors);
        game.set_hit(floors[0]);
        let mut r = Rooms::default();
        over(&mut r, 0, 1, 0.0);
        assert_eq!(r.map.len(), 2);
        let first = r.map[0].1;
        // Gone: none known, until a body of one is there again.
        write_handle(first, 7);
        over(&mut r, 0, 1, 0.1);
        assert!(r.map.is_empty());
        write_handle(first, hit(0));
        over(&mut r, 0, 1, 0.2);
        assert_eq!(r.map.len(), 2);
        // Another map: not these.
        r.frame(chr(), BlockId(0x0a00_0000), rd_hit(), Vec3::Y * 10.0, Vec3::X, Vec3::Z, 0.3);
        assert!(r.map.is_empty());
        drop(r);
        set_havok(&[]);
    }

    #[test]
    fn a_map_come_back_to_has_its_floors_own_rooms_not_what_they_were_given() {
        let (_game, _g) = dungeon(&[hit(0), hit(1)]);
        let mut r = Rooms::default();
        over(&mut r, 0, 1, 0.0);
        over(&mut r, 1, 1, 0.1);
        assert_eq!([has(0), has(1)], [bits(&[0, 1]); 2]);
        // For a frame in another map, then back in this one.
        r.frame(chr(), BlockId(0x0a00_0000), rd_hit(), Vec3::Y * 10.0, Vec3::X, Vec3::Z, 0.2);
        over(&mut r, 1, 1, 0.3);
        assert_eq!([has(0), has(1)], [bits(&[0, 1]); 2]);
        assert_eq!(r.map.iter().map(|f| f.2).collect::<Vec<_>>(), [bit(0), bit(1)]);
        drop(r);
        assert_eq!([has(0), has(1)], [bit(0), bit(1)]);
        set_havok(&[]);
    }

    #[test]
    fn a_character_without_a_body_has_no_floor_looked_for_under_it() {
        let (_game, _g) = dungeon(&[hit(1), hit(2)]);
        set_world(&[Plane { body: 0, ..plane(Vec3::ZERO, Vec3::Y) }, Plane { body: 1, ..plane(Vec3::X * 60.0, Vec3::new(-1.0, 1.0, 0.0)) }]);
        // (As it is for a moment while the game loads.)
        unsafe { std::ptr::write_bytes(&raw mut chr().modules as *mut u8, 0, 8) };
        let mut r = Rooms::default();
        r.frame(chr(), BlockId(M14 as i32), hit(1), Vec3::new(100.0, 60.0, 0.0), Vec3::ZERO, Vec3::Y, 0.0);
        assert!(!r.floors.contains_key(&hit(1)) && r.floors.contains_key(&hit(2)));
        drop(r);
        assert_eq!([has(0), has(1)], [bit(0), bit(1)]);
        set_havok(&[]);
    }

    #[test]
    fn a_floor_that_is_gone_is_not_written_to() {
        let (_game, _g) = dungeon(&[hit(1), hit(2)]);
        let mut r = Rooms::default();
        over(&mut r, 0, 1, 0.0);
        over(&mut r, 1, 1, 0.0);
        assert_eq!(has(1), bits(&[0, 1]));
        // Its map was unloaded: something else is there now.
        let object = game::bodies().unwrap().object(1).unwrap();
        write_handle(object, 7);
        set_world(&[]);
        r.frame(chr(), BlockId(M14 as i32), hit(1), Vec3::ZERO, Vec3::ZERO, Vec3::Z, 10.0);
        drop(r);
        assert_eq!(rd::<Bits>(object + HIT_ROOM), Some(bits(&[0, 1])), "left alone");
        write_handle(object, hit(2));
        assert_eq!(has(0), bit(0));
        // And loaded again elsewhere: taken anew.
        let mut r = Rooms::default();
        over(&mut r, 1, 1, 0.0);
        r.floors.get_mut(&hit(2)).unwrap().object = 0x10;
        set(1, bit(5));
        over(&mut r, 1, 1, 0.0);
        assert_eq!(r.floors[&hit(2)].own, bit(5));
        // Another thing at its address before it is looked at: not taken.
        let n = r.floors.len();
        r.seen(hit(3), object, 0.0);
        assert_eq!(r.floors.len(), n);
        set_havok(&[]);
    }

    fn write_handle(object: usize, handle: u64) {
        unsafe { std::ptr::write_unaligned((object + HANDLE) as *mut u64, handle) };
    }

    #[test]
    fn another_version_of_the_game_is_left_alone() {
        let (_game, _g) = dungeon(&[hit(1), hit(2)]);
        // The character has other bits than its floor: they are elsewhere.
        unsafe { chr_bits(chr()).write_unaligned(bit(40)) };
        let mut r = Rooms::default();
        crate::log::take_lines();
        over(&mut r, 0, 1, 0.0);
        over(&mut r, 1, 3, 0.0);
        assert_eq!([has(0), has(1)], [bit(0), bit(1)]);
        assert_eq!(crate::log::take_lines().iter().filter(|l| l.starts_with("rooms: Hit 1 in m14_00_00_00 has")).count(), 1);
        set_havok(&[]);
    }
}
