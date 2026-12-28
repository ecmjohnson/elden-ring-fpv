//! Explosions near the drone: a gust from each (libfpv's "Explosions:
//! fpv_wind_add_blast") and every prop broken within its radius ("Damage").
//!
//! The game's explosions are bullets (CSBulletManager): a fire pot's burst,
//! a spell's blast, an enemy's bomb. The thrown pot or the flying spell is
//! one bullet; where it hits, the game makes another (BulletParam's
//! hitBulletID) that stands still, lives a moment and hits all around it
//! (`hit_radius`, growing to `hit_radius_max`). A new bullet like that is a
//! blast where it is, with that radius.

use std::collections::HashSet;

use eldenring::cs::CSBulletIns;
use eldenring::param::BULLET_PARAM_ST;
use glam::Vec3;

use crate::game;
#[cfg(feature = "debug-tools")]
use crate::log;

/// A blast's hit radius at least this (metres): smaller hits are a blade,
/// an arrow or a spark, not an explosion.
pub const MIN_RADIUS: f32 = 2.0;
/// Larger radii are clamped (a gust past twelve radii is nothing anyway).
pub const MAX_RADIUS: f32 = 30.0;
/// Standing still: slower than this (m/s), its param's speed included.
const STILL: f32 = 1.0;
/// Short-lived: at most this long (s). Lasting areas (a poison cloud, a
/// fire on the ground) are not blasts.
const MAX_LIFE: f32 = 3.0;
/// Blasts farther from the drone than this (metres) are not looked at.
pub const REACH: f32 = 200.0;

/// An explosion the game just made.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Blast {
    /// Havok coordinates.
    pub pos: Vec3,
    pub radius: f32,
    pub bullet: i32,
}

/// The bullets seen alive at the last scan, by handle.
#[derive(Default)]
pub struct Blasts {
    alive: HashSet<u64>,
    /// Debug: the new bullets near the drone logged so far.
    #[cfg(feature = "debug-tools")]
    logged: u32,
}

impl Blasts {
    /// The blasts among the bullets that appeared since the last scan, within
    /// `REACH` of `near` (Havok).
    pub fn scan(&mut self, near: Vec3) -> Vec<Blast> {
        let mut out = Vec::new();
        let Some(man) = game::instance::<eldenring::cs::CSBulletManager>() else {
            self.alive.clear();
            return out;
        };
        let mut alive = HashSet::with_capacity(self.alive.len() + 8);
        for b in man.bullets() {
            let key = handle_key(b);
            alive.insert(key);
            if self.alive.contains(&key) {
                continue;
            }
            let pos = Vec3::new(b.physics.position.0, b.physics.position.1, b.physics.position.2);
            if (pos - near).length() > REACH {
                continue;
            }
            let v = &b.physics.velocity;
            let speed = Vec3::new(v.0, v.1, v.2).length();
            let rows = rows(b);
            #[cfg(feature = "debug-tools")]
            self.log_bullet(b, pos, speed, near, &rows);
            if let Some((id, r)) = rows.iter().find_map(|&(id, row)| blast_radius(row, speed).map(|r| (id, r))) {
                out.push(Blast { pos, radius: r, bullet: id });
            }
        }
        self.alive = alive;
        out
    }

    /// Forgets the bullets seen (a new flight).
    pub fn clear(&mut self) {
        self.alive.clear();
    }

    #[cfg(feature = "debug-tools")]
    fn log_bullet(&mut self, b: &CSBulletIns, pos: Vec3, speed: f32, near: Vec3, rows: &[(i32, &BULLET_PARAM_ST)]) {
        if self.logged >= 200 || (pos - near).length() > 60.0 {
            return;
        }
        self.logged += 1;
        let ids = [&b.wait_state.base, &b.fly_state.base, &b.exp_state.base].map(|s| s.param.param_id);
        let params: Vec<String> = rows
            .iter()
            .map(|(id, r)| {
                format!(
                    "{id}: r {:.1}..{:.1} spread {:.2} s, life {:.2} s, v0 {:.1}, exp delay {:.2}, hit bullet {}, atk {}",
                    r.hit_radius(),
                    r.hit_radius_max(),
                    r.spread_time(),
                    r.life(),
                    r.init_vellocity(),
                    r.exp_delay(),
                    r.hit_bullet_id(),
                    r.atk_id_bullet()
                )
            })
            .collect();
        log!(
            "bullet: new at {:.1} m from the drone, {speed:.1} m/s, states {ids:?}; {}",
            (pos - near).length(),
            params.join("; ")
        );
    }
}

/// The bullet's handle as one number.
fn handle_key(b: &CSBulletIns) -> u64 {
    unsafe { *(&b.field_ins_handle as *const _ as *const u64) }
}

/// The bullet's param rows (its wait, fly and explosion states'; each once).
fn rows(b: &CSBulletIns) -> Vec<(i32, &'static BULLET_PARAM_ST)> {
    let mut out: Vec<(i32, &'static BULLET_PARAM_ST)> = Vec::with_capacity(3);
    for s in [&b.wait_state.base, &b.fly_state.base, &b.exp_state.base] {
        let Some(row) = s.param.param_row else { continue };
        if !game::valid(row.as_ptr() as usize) || out.iter().any(|(id, _)| *id == s.param.param_id) {
            continue;
        }
        out.push((s.param.param_id, unsafe { &*row.as_ptr() }));
    }
    out
}

/// A bullet with this param moving at `speed` is a blast of this radius:
/// it stands still, lives a moment and hits at least `MIN_RADIUS` around
/// it.
pub fn blast_radius(row: &BULLET_PARAM_ST, speed: f32) -> Option<f32> {
    let r = row.hit_radius().max(row.hit_radius_max());
    let still = speed < STILL && row.init_vellocity().abs() < STILL;
    let brief = row.life() > 0.0 && row.life() <= MAX_LIFE;
    (r >= MIN_RADIUS && still && brief).then(|| r.min(MAX_RADIUS))
}

/// Test (`blast_ids` in scripts): BulletParam rows that make blasts, the
/// first `max` of them (id, radius).
#[cfg(feature = "debug-tools")]
pub fn dump_blast_rows(max: usize) {
    use eldenring::cs::{Bullet, SoloParamRepository};
    let Some(repo) = game::instance::<SoloParamRepository>() else { return };
    let mut n = 0;
    let mut shown = Vec::new();
    for (id, r) in repo.rows::<Bullet>() {
        if let Some(radius) = blast_radius(r, 0.0) {
            n += 1;
            if shown.len() < max {
                shown.push(format!("{id} ({radius:.1} m, life {:.2} s, atk {})", r.life(), r.atk_id_bullet()));
            }
        }
    }
    log!("blast rows: {n} of BulletParam; the first: {}", shown.join(", "));
}

/// Test (`bullet` in scripts): the game makes bullet `id` at `at` (Havok),
/// owned by the player, pointing down.
#[cfg(feature = "debug-tools")]
pub fn spawn(id: i32, at: Vec3) {
    use eldenring::cs::{BulletSpawnData, CSBulletManager};
    let Some(man) = game::instance::<CSBulletManager>() else { return };
    let Some(p) = game::main_player() else { return };
    // BulletSpawnData's fields are private: its bytes (fromsoftware-rs's
    // layout).
    // Aligned as the struct is: the game loads its vectors with movaps, and
    // a plain array on the stack is so only by luck.
    #[repr(C, align(16))]
    struct Raw([u8; std::mem::size_of::<BulletSpawnData>()]);
    let mut raw = Raw([0; std::mem::size_of::<BulletSpawnData>()]);
    let raw = &mut raw.0;
    let owner: u64 = unsafe { *(&p.chr_ins.field_ins_handle as *const _ as *const u64) };
    let put_i32 = |raw: &mut [u8], at: usize, v: i32| raw[at..at + 4].copy_from_slice(&v.to_le_bytes());
    let put_f32 = |raw: &mut [u8], at: usize, v: f32| raw[at..at + 4].copy_from_slice(&v.to_le_bytes());
    raw[0..8].copy_from_slice(&owner.to_le_bytes());
    put_i32(raw, 0x08, -1); // behaviour
    put_i32(raw, 0x0C, -1); // magic
    put_i32(raw, 0x14, id);
    put_i32(raw, 0x18, -1); // goods
    put_i32(raw, 0x1C, -1); // dummy poly
    put_i32(raw, 0x20, -1); // no target
    put_i32(raw, 0x24, -1);
    put_f32(raw, 0x74, -1.0); // angle: down
    for (i, v) in [at.x, at.y, at.z, 1.0].into_iter().enumerate() {
        put_f32(raw, 0x80 + 4 * i, v);
    }
    let data = unsafe { &*(raw.as_ptr() as *const BulletSpawnData) };
    match man.spawn_bullet(data) {
        Ok(()) => log!("bullet {id} made at {at:.1?}"),
        Err(e) => log!("bullet {id} not made: error {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(r: f32, r_max: f32, life: f32, v0: f32) -> Box<BULLET_PARAM_ST> {
        let mut b: Box<BULLET_PARAM_ST> = Box::new(unsafe { std::mem::zeroed() });
        b.set_hit_radius(r);
        b.set_hit_radius_max(r_max);
        b.set_life(life);
        b.set_init_vellocity(v0);
        b
    }

    #[test]
    fn a_still_brief_wide_hit_is_a_blast_of_its_largest_radius() {
        assert_eq!(blast_radius(&row(1.0, 4.0, 0.5, 0.0), 0.0), Some(4.0), "a fire pot's burst");
        assert_eq!(blast_radius(&row(6.0, 0.0, 1.0, 0.0), 0.2), Some(6.0));
        assert_eq!(blast_radius(&row(80.0, 0.0, 1.0, 0.0), 0.0), Some(MAX_RADIUS));
    }

    #[test]
    fn moving_small_or_lasting_bullets_are_not_blasts() {
        assert_eq!(blast_radius(&row(0.3, 0.3, 2.0, 40.0), 40.0), None, "an arrow");
        assert_eq!(blast_radius(&row(4.0, 4.0, 0.5, 0.0), 12.0), None, "a moving one");
        assert_eq!(blast_radius(&row(4.0, 4.0, 0.5, 20.0), 0.0), None, "a fast one, at its start");
        assert_eq!(blast_radius(&row(1.0, 1.6, 0.5, 0.0), 0.0), None, "a small hit");
        assert_eq!(blast_radius(&row(5.0, 5.0, 10.0, 0.0), 0.0), None, "a lasting cloud");
        assert_eq!(blast_radius(&row(5.0, 5.0, -1.0, 0.0), 0.0), None, "no life: endless");
    }

    #[test]
    fn without_the_bullet_manager_there_are_no_blasts() {
        let _g = crate::testing::globals();
        let mut b = Blasts::default();
        assert!(b.scan(Vec3::ZERO).is_empty());
        b.clear();
    }

    #[test]
    fn only_new_bullets_in_reach_with_a_blast_row_are_blasts() {
        use crate::testing::{FakeGame, link};
        use eldenring::cs::{BlockId, CSBulletManager};
        let _g = crate::testing::globals();
        let mut g = FakeGame::new();
        let man = g.singleton::<CSBulletManager>();
        let blast = g.zeroed::<BULLET_PARAM_ST>();
        *blast = *row(1.0, 4.0, 0.5, 0.0);
        let arrow = g.zeroed::<BULLET_PARAM_ST>();
        *arrow = *row(0.3, 0.3, 2.0, 40.0);
        let at = |b: &mut CSBulletIns, p: Vec3, key: u8| {
            b.physics.position.0 = p.x;
            b.physics.position.1 = p.y;
            b.physics.position.2 = p.z;
            b.field_ins_handle.block_id = BlockId::from_parts(60, key, 1, 0);
        };
        // A burst near the drone: its arrow row in the wait and fly states
        // (once), the blast row in the explosion state.
        let burst = g.zeroed::<CSBulletIns>();
        at(burst, Vec3::new(3.0, 0.0, 0.0), 1);
        for (state, id) in [(&mut burst.wait_state.base, 7), (&mut burst.fly_state.base, 7)] {
            state.param.param_id = id;
            link(&mut state.param.param_row, arrow);
        }
        burst.exp_state.base.param.param_id = 10500;
        link(&mut burst.exp_state.base.param.param_row, blast);
        // An arrow near the drone, and a blast out of reach.
        let near_arrow = g.zeroed::<CSBulletIns>();
        at(near_arrow, Vec3::new(0.0, 1.0, 0.0), 2);
        near_arrow.fly_state.base.param.param_id = 7;
        link(&mut near_arrow.fly_state.base.param.param_row, arrow);
        let far = g.zeroed::<CSBulletIns>();
        at(far, Vec3::new(REACH + 1.0, 0.0, 0.0), 3);
        far.exp_state.base.param.param_id = 10500;
        link(&mut far.exp_state.base.param.param_row, blast);
        link(&mut man.bullets.head, burst);
        link(&mut burst.next_bullet, near_arrow);
        link(&mut near_arrow.next_bullet, far);
        assert_eq!(rows(burst).iter().map(|r| r.0).collect::<Vec<_>>(), vec![7, 10500]);
        let mut b = Blasts::default();
        assert_eq!(b.scan(Vec3::ZERO), vec![Blast { pos: Vec3::new(3.0, 0.0, 0.0), radius: 4.0, bullet: 10500 }]);
        assert!(b.scan(Vec3::ZERO).is_empty(), "seen already");
        // A blast is the moment the game makes it: the far one, now in reach,
        // went off out of it.
        assert!(b.scan(Vec3::new(REACH, 0.0, 0.0)).is_empty());
    }
}
