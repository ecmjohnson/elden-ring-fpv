//! Spirit springs: the columns of wind that throw Torrent high into the air.
//! The game places them as MountJump regions in its maps (`msb.rs`); the
//! mod reads them from the overworld tiles it has loaded and gives each one
//! near the drone to libfpv as a jet blowing straight up (INTEGRATION.md,
//! "Things that blow"), so the drone is thrown up too, with the
//! turbulence of a jet.

use eldenring::cs::BlockId;
use glam::Vec3;

use crate::fpv::{FPV_MAX_WIND_SOURCES, FPV_WIND_SOURCE_JET, fpv_wind_source};
use crate::log;
use crate::msb;

/// The jet's outlet radius when the region gives none (metres); the game's
/// springs are 5 m spheres. libfpv's jet keeps its outlet speed for 6 radii
/// up and then slows as 6 radii over the height.
pub const RADIUS: f32 = 5.0;
/// Springs farther than this (level, metres) are not passed to libfpv.
pub const REACH: f32 = 300.0;

#[derive(Debug, Clone, Copy)]
pub struct Spring {
    /// Overworld metres: the middle of the region at the ground.
    pub pos: Vec3,
    /// The game's jump height for Torrent (20 to 70).
    pub height: f32,
    /// The region's radius: the jet's outlet.
    pub radius: f32,
}

impl Spring {
    /// The outlet speed (m/s): 26 m/s for a 20 m jump, 41 for 70. A 5" quad
    /// with no throttle (falling at about 17 m/s in still air) is thrown up
    /// to where the jet has slowed to that: roughly 45 m over a 20 m spring
    /// and 70 m over a 70 m one; a whoop goes far higher. Measured with the
    /// first try (3 m, 60 m/s): 10 m to 50 m above a 70 m spring in 2 s.
    pub fn speed(&self) -> f32 {
        (20.0 + 0.3 * self.height).clamp(20.0, 45.0)
    }
}

pub struct Springs {
    /// Per loaded MSB (map, base address): its springs.
    maps: Vec<(BlockId, usize, Vec<Spring>)>,
    next: f64,
    /// Sources given to libfpv last frame (0: none to clear).
    pub given: usize,
}

impl Springs {
    pub fn new() -> Self {
        Self { maps: Vec::new(), next: 0.0, given: 0 }
    }

    /// Once a second: the springs of newly loaded tiles of the overworld
    /// `world` (m60 or m61, the 256 m tiles: tile-local positions centred on
    /// the tile).
    pub fn tick(&mut self, now: f64, world: u8) {
        if now < self.next {
            return;
        }
        self.next = now + 1.0;
        let loaded: Vec<(BlockId, usize)> =
            msb::loaded().into_iter().filter(|(b, _)| b.area() == world && b.index() == 0).collect();
        self.update(loaded, msb::mount_jumps);
    }

    /// The springs of these loaded tiles (map, MSB address): tiles gone (or
    /// reloaded elsewhere) are dropped, new ones read with `read` once. A
    /// spring's position is overworld metres (the tile's corner + its
    /// tile-local position), its radius 2 to 10 m.
    fn update(&mut self, loaded: Vec<(BlockId, usize)>, mut read: impl FnMut(usize) -> Vec<msb::Jump>) {
        self.maps.retain(|(b, base, _)| loaded.iter().any(|(lb, lbase)| lb.0 == b.0 && lbase == base));
        for (b, base) in loaded {
            if self.maps.iter().any(|(mb, mbase, _)| mb.0 == b.0 && *mbase == base) {
                continue;
            }
            let origin = Vec3::new(b.block() as f32 * 256.0, 0.0, b.region() as f32 * 256.0);
            let springs: Vec<Spring> =
                read(base).into_iter().map(|j| Spring { pos: origin + j.pos, height: j.height, radius: j.radius.clamp(2.0, 10.0) }).collect();
            if !springs.is_empty() {
                log!(
                    "spirit springs in {}: {}",
                    crate::maps::name(b),
                    springs.iter().map(|s| format!("{:.1?} (jump {:.0} m)", s.pos, s.height)).collect::<Vec<_>>().join(", ")
                );
            }
            self.maps.push((b, base, springs));
        }
    }

    /// The springs within `REACH` (level) of an overworld position, nearest
    /// first.
    pub fn near(&self, at: Vec3) -> Vec<Spring> {
        let mut v: Vec<(f32, Spring)> = self
            .maps
            .iter()
            .flat_map(|(_, _, s)| s.iter().copied())
            .map(|s| (Vec3::new(s.pos.x - at.x, 0.0, s.pos.z - at.z).length(), s))
            .filter(|(d, _)| *d <= REACH)
            .collect();
        v.sort_by(|a, b| a.0.total_cmp(&b.0));
        v.into_iter().map(|(_, s)| s).take(FPV_MAX_WIND_SOURCES).collect()
    }
}

/// A spring as libfpv's jet, at `outlet` (libfpv's coordinates).
pub fn source(s: &Spring, outlet: Vec3) -> fpv_wind_source {
    fpv_wind_source {
        position: outlet.to_array(),
        direction: [0.0, 1.0, 0.0],
        speed: s.speed(),
        radius: s.radius,
        kind: FPV_WIND_SOURCE_JET,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spring(x: f32, z: f32, height: f32) -> Spring {
        Spring { pos: Vec3::new(x, 0.0, z), height, radius: 5.0 }
    }

    fn springs(list: Vec<Spring>) -> Springs {
        let mut s = Springs::new();
        s.maps.push((BlockId::from_parts(60, 42, 35, 0), 0x1000, list));
        s
    }

    #[test]
    fn jets_blow_harder_for_higher_jumps() {
        assert_eq!(spring(0.0, 0.0, 20.0).speed(), 26.0);
        assert_eq!(spring(0.0, 0.0, 70.0).speed(), 41.0);
    }

    #[test]
    fn jet_speed_stays_between_20_and_45() {
        assert_eq!(spring(0.0, 0.0, -100.0).speed(), 20.0);
        assert_eq!(spring(0.0, 0.0, 500.0).speed(), 45.0);
    }

    #[test]
    fn a_spring_is_a_jet_blowing_up() {
        let s = source(&spring(0.0, 0.0, 70.0), Vec3::new(1.0, 2.0, 3.0));
        assert_eq!(s.position, [1.0, 2.0, 3.0]);
        assert_eq!(s.direction, [0.0, 1.0, 0.0]);
        assert_eq!(s.kind, FPV_WIND_SOURCE_JET);
        assert_eq!((s.speed, s.radius), (41.0, 5.0));
    }

    #[test]
    fn near_lists_springs_in_reach_nearest_first() {
        let s = springs(vec![spring(200.0, 0.0, 20.0), spring(10.0, 0.0, 30.0), spring(REACH + 1.0, 0.0, 40.0)]);
        let n = s.near(Vec3::new(0.0, 500.0, 0.0));
        assert_eq!(n.len(), 2);
        assert_eq!(n[0].height, 30.0);
        assert_eq!(n[1].height, 20.0);
    }

    #[test]
    fn near_ignores_height_and_caps_the_count() {
        let many: Vec<Spring> = (0..50).map(|i| spring(i as f32, 0.0, 20.0)).collect();
        let s = springs(many);
        assert_eq!(s.near(Vec3::new(0.0, 10_000.0, 0.0)).len(), FPV_MAX_WIND_SOURCES);
    }

    #[test]
    fn a_new_list_is_empty() {
        let s = Springs::new();
        assert!(s.near(Vec3::ZERO).is_empty());
        assert_eq!(s.given, 0);
    }

    fn jump(x: f32, z: f32, radius: f32) -> msb::Jump {
        msb::Jump { pos: Vec3::new(x, 1.0, z), radius, height: 30.0 }
    }

    #[test]
    fn springs_are_read_once_per_loaded_tile() {
        let mut s = Springs::new();
        let tile = BlockId::from_parts(60, 42, 36, 0);
        let mut reads = 0;
        let mut read = |_| {
            reads += 1;
            vec![jump(10.0, -20.0, 5.0)]
        };
        s.update(vec![(tile, 0x10)], &mut read);
        s.update(vec![(tile, 0x10)], &mut read);
        assert_eq!(reads, 1);
        let near = s.near(Vec3::new(42.0 * 256.0 + 10.0, 0.0, 36.0 * 256.0 - 20.0));
        assert_eq!(near.len(), 1);
        assert_eq!(near[0].pos, Vec3::new(42.0 * 256.0 + 10.0, 1.0, 36.0 * 256.0 - 20.0));
    }

    #[test]
    fn unloaded_or_moved_tiles_drop_their_springs() {
        let mut s = Springs::new();
        let tile = BlockId::from_parts(60, 42, 36, 0);
        let one = |_| vec![jump(0.0, 0.0, 5.0)];
        s.update(vec![(tile, 0x10)], one);
        s.update(Vec::new(), one);
        assert!(s.maps.is_empty());
        s.update(vec![(tile, 0x10)], one);
        // The same tile loaded again at another address: read again.
        let mut reread = false;
        s.update(vec![(tile, 0x20)], |base| {
            reread = base == 0x20;
            Vec::new()
        });
        assert!(reread);
        assert_eq!(s.maps.len(), 1);
    }

    #[test]
    fn spring_radii_are_kept_between_2_and_10_m() {
        let mut s = Springs::new();
        let tile = BlockId::from_parts(60, 0, 0, 0);
        s.update(vec![(tile, 1)], |_| vec![jump(0.0, 0.0, 0.5), jump(50.0, 0.0, 40.0), jump(90.0, 0.0, 6.0)]);
        let radii: Vec<f32> = s.maps[0].2.iter().map(|sp| sp.radius).collect();
        assert_eq!(radii, vec![2.0, 10.0, 6.0]);
    }

    #[test]
    fn once_a_second_the_springs_of_the_flights_overworld_tiles_are_read() {
        use crate::msb::tests::Fake;
        let mut g = crate::testing::FakeGame::new();
        let mut m60 = Fake::new();
        m60.0[..4].copy_from_slice(b"MSB ");
        m60.region(0x200, 0x800, crate::msb::REGION_MOUNT_JUMP, 2, [10.0, 1.0, -20.0], 7.0, 55.0);
        m60.list("POINT_PARAM_ST", &[0x200]);
        let mut m61 = Fake::new();
        m61.0[..4].copy_from_slice(b"MSB ");
        m61.region(0x200, 0x800, crate::msb::REGION_MOUNT_JUMP, 2, [0.0, 0.0, 0.0], 7.0, 55.0);
        m61.list("POINT_PARAM_ST", &[0x200]);
        let mut none = Fake::new();
        none.0[..4].copy_from_slice(b"MSB ");
        // A large tile (index 2) of m60, a tile of m61, a dungeon, and a tile
        // with no springs.
        g.set_msbs(&[
            ("m60_42_36_00", m60.base()),
            ("m60_10_09_02", m60.base()),
            ("m61_44_43_00", m61.base()),
            ("m10_00_00_00", m60.base()),
            ("m60_43_36_00", none.base()),
        ]);
        let mut s = Springs::new();
        s.tick(5.0, 60);
        let tile = Vec3::new(42.0 * 256.0 + 10.0, 1.0, 36.0 * 256.0 - 20.0);
        let near = s.near(tile);
        assert_eq!(near.len(), 1, "only m60's 256 m tile");
        assert_eq!((near[0].pos, near[0].radius, near[0].height), (tile, 7.0, 55.0));
        // Within the second nothing is read again; after it, a tile gone is dropped.
        g.set_msbs(&[]);
        s.tick(5.5, 60);
        assert_eq!(s.near(tile).len(), 1);
        s.tick(6.0, 60);
        assert!(s.near(tile).is_empty());
    }
}
