//! Water and lava (INTEGRATION.md, "Damage": "Water and other liquids: let
//! the drone in", "Hot or burning liquids").
//!
//! Elden Ring's water has no surface of its own to find: the map collision
//! is its floor, flat and shallow, and the floor's material says what it is
//! (HitMtrlParam rows). Havok ray filter 0x10, tried first, hits
//! characters, not water. The mod learns the material under the drone from
//! the touchdowns (the hidden character on the ground there for two frames,
//! `flight.rs`; under 3 m, every 0.1 s and every 2 m of travel).
//!
//! - Water: the rows whose on-hit SpEffect is 4190, the "wet" effect (20, 21
//!   and 22), and row 23 (no effect, seen as water on Mt Gelmir). Seen: the
//!   sea (floor at y 0, the Weeping Peninsula's coast), Liurnia's lake
//!   (floor at y 237.7), a river in a gorge in eastern Limgrave (floor at
//!   y 2.4). The surface is a little over the floor: 0.15 m plus 0.2 m per
//!   step of the row's foot effect height (0.35 m for row 21; from the drone
//!   resting on the floor, the water there is a few tens of centimetres
//!   deep). Under it the drone is held back (`fpv_drone_push` with
//!   -v (1 - e^(-6 dt)): a dead quad sinks, one at full throttle still
//!   climbs out), and each prop whose hub is under water takes 1 damage per
//!   second.
//! - Lava: rows with foot effect height 2 and floor height 1 (7, seen on
//!   Mt Gelmir, and 62). The floor stays solid; each prop within 0.3 m of
//!   it takes 2 damage per second.
//!
//! libfpv ignores the damage while the player has damage off (F8 > Drone),
//! which this mod's first run sets; it is called all the same.

use glam::{Quat, Vec3};

use crate::fpv::{self, Api, fpv_frame};
use crate::{log, maps, world};

/// Drag rate under water, 1/s.
const DRAG: f32 = 6.0;
/// Prop damage per second under water.
const WATER_DAMAGE: f32 = 1.0;
/// Prop damage per second near lava, and how near (m).
const LAVA_DAMAGE: f32 = 2.0;
const LAVA_REACH: f32 = 0.3;
/// A touchdown tells what the ground is made of this far around it
/// (metres, level), for this long (s).
const GROUND_REACH: f32 = 4.0;
const GROUND_AGE: f64 = 5.0;

/// What a floor material is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Liquid {
    /// Water this deep over the floor (m).
    Water(f32),
    /// Lava: the floor is its surface.
    Lava,
}

/// What the ground under the drone is made of, from the last touchdown.
#[derive(Debug, Clone, Copy)]
pub struct Ground {
    /// HitMtrlParam row.
    pub material: i32,
    /// Where the drone was (libfpv's frame).
    pub at: Vec3,
    pub time: f64,
}

#[derive(Default)]
pub struct Water {
    under: bool,
    entries: u32,
    /// Props in the liquid (bit per motor), for the log.
    wet: u32,
    logs: u32,
    damage_logged: f64,
    /// The liquid materials, read once.
    materials: Option<Vec<(i32, Liquid)>>,
}

impl Water {
    /// The drone's centre is under water.
    pub fn is_under(&self) -> bool {
        self.under
    }

    /// Every flight frame after the tick. `havok` is the drone's centre in
    /// Havok space, `agl` its height over the map collision under it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn frame(&mut self, api: &Api, drone: *mut fpv::fpv_drone, frame: &fpv_frame, havok: Vec3, agl: Option<f32>, ground: Option<Ground>, now: f64, dt: f32) {
        let pos = Vec3::from_array(frame.position);
        let materials = self.materials.get_or_insert_with(|| {
            let m = maps::liquid_materials();
            log!("liquids: floor materials {m:?} (HitMtrlParam rows; water depth in m)");
            m
        });
        let liquid = ground
            .filter(|g| now - g.time < GROUND_AGE && Vec3::new(g.at.x - pos.x, 0.0, g.at.z - pos.z).length() < GROUND_REACH)
            .and_then(|g| materials.iter().find(|(m, _)| *m == g.material).map(|(_, l)| (g.material, *l)));
        // The floor under the drone (Havok).
        let (Some((material, liquid)), Some(a)) = (liquid, agl) else {
            self.set_under(false, pos, 0, 0.0, frame);
            self.wet = 0;
            return;
        };
        let floor = havok.y - a;
        // Up to where it hurts a prop.
        let top = match liquid {
            Liquid::Water(depth) => floor + depth,
            Liquid::Lava => floor + LAVA_REACH,
        };
        let water = matches!(liquid, Liquid::Water(_));
        self.set_under(water && havok.y < top, pos, material, top - havok.y, frame);
        if self.under {
            let v = Vec3::from_array(frame.velocity);
            let dv = -v * (1.0 - (-DRAG * dt).exp());
            unsafe { (api.fpv_drone_push)(drone, dv.to_array().as_ptr(), 0) };
        }
        // Each prop whose hub is in it.
        let rate = if water { WATER_DAMAGE } else { LAVA_DAMAGE };
        let rot = Quat::from_array(frame.rotation);
        let mut wet = 0u32;
        for (i, m) in frame.motors.iter().enumerate() {
            let hub = world::to_havok(pos + rot * Vec3::from_array(m.position));
            if hub.y < top {
                wet |= 1 << i;
                unsafe { (api.fpv_drone_damage_props)(drone, i as i32, rate * dt) };
            }
        }
        let what = if water { "under water" } else { "near lava" };
        if wet != self.wet || (wet != 0 && now - self.damage_logged >= 1.0) {
            self.wet = wet;
            self.damage_logged = now;
            self.logs += 1;
            if self.logs <= 40 {
                let damage: Vec<f32> = frame.motors.iter().map(|m| m.prop_damage).collect();
                log!("liquids: props {what} {wet:#06b} (bit = motor, material {material}) at {pos:.1?}, prop damage {damage:.2?}");
            }
        }
    }

    fn set_under(&mut self, under: bool, pos: Vec3, material: i32, depth: f32, frame: &fpv_frame) {
        if under == self.under {
            return;
        }
        self.under = under;
        if under {
            self.entries += 1;
            if self.entries <= 10 {
                log!(
                    "water: the drone went in at {pos:.1?}, surface {depth:.2} m over its centre (material {material}), {:.1} m/s",
                    Vec3::from_array(frame.velocity).length()
                );
            }
        } else if self.entries <= 10 {
            log!("water: the drone is out at {pos:.1?}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{damage, frame_at, globals, pushes, recording_api};

    const DT: f32 = 1.0 / 60.0;

    fn water() -> Water {
        Water { materials: Some(vec![(21, Liquid::Water(0.35)), (7, Liquid::Lava)]), ..Default::default() }
    }

    /// A drone at rest at `at` with its four props around its centre.
    fn frame(at: Vec3, velocity: Vec3) -> Box<fpv_frame> {
        let mut f = frame_at(at);
        f.velocity = velocity.to_array();
        for (i, (x, z)) in [(0.1, 0.1), (-0.1, 0.1), (0.1, -0.1), (-0.1, -0.1)].iter().enumerate() {
            f.motors[i].position = [*x, 0.0, *z];
        }
        f
    }

    fn ground(material: i32, at: Vec3, time: f64) -> Option<Ground> {
        Some(Ground { material, at, time })
    }

    #[test]
    fn under_water_the_drone_is_held_back_and_its_props_hurt() {
        let _g = globals();
        let api = recording_api();
        let mut w = water();
        let at = Vec3::new(0.0, 0.1, 0.0);
        let f = frame(at, Vec3::new(2.0, 0.0, 0.0));
        w.frame(&api, std::ptr::null_mut(), &f, at, Some(0.1), ground(21, at, 0.0), 1.0, DT);
        assert!(w.is_under());
        let p = pushes();
        assert_eq!(p.len(), 1);
        assert!(p[0].x < 0.0 && p[0].x > -2.0, "drag against the velocity: {:?}", p[0]);
        let d = damage();
        assert_eq!(d.len(), 4);
        assert!(d.iter().all(|(_, a)| (a - WATER_DAMAGE * DT).abs() < 1e-6));
    }

    #[test]
    fn above_the_surface_nothing_happens() {
        let _g = globals();
        let api = recording_api();
        let mut w = water();
        let at = Vec3::new(0.0, 1.0, 0.0);
        w.frame(&api, std::ptr::null_mut(), &frame(at, Vec3::ZERO), at, Some(1.0), ground(21, at, 0.0), 1.0, DT);
        assert!(!w.is_under());
        assert!(pushes().is_empty() && damage().is_empty());
    }

    #[test]
    fn lava_burns_props_near_it_without_drag() {
        let _g = globals();
        let api = recording_api();
        let mut w = water();
        let at = Vec3::new(0.0, 0.2, 0.0);
        w.frame(&api, std::ptr::null_mut(), &frame(at, Vec3::ZERO), at, Some(0.2), ground(7, at, 0.0), 1.0, DT);
        assert!(!w.is_under());
        assert!(pushes().is_empty());
        let d = damage();
        assert_eq!(d.len(), 4);
        assert!(d.iter().all(|(_, a)| (a - LAVA_DAMAGE * DT).abs() < 1e-6));
    }

    #[test]
    fn an_old_or_distant_touchdown_tells_nothing() {
        let _g = globals();
        let api = recording_api();
        let mut w = water();
        let at = Vec3::new(0.0, 0.1, 0.0);
        let f = frame(at, Vec3::ZERO);
        w.frame(&api, std::ptr::null_mut(), &f, at, Some(0.1), ground(21, at, 0.0), GROUND_AGE + 1.0, DT);
        assert!(!w.is_under());
        w.frame(&api, std::ptr::null_mut(), &f, at, Some(0.1), ground(21, at + Vec3::X * (GROUND_REACH + 1.0), 0.0), 1.0, DT);
        assert!(!w.is_under());
        assert!(damage().is_empty());
    }

    #[test]
    fn ordinary_ground_and_no_ground_are_dry() {
        let _g = globals();
        let api = recording_api();
        let mut w = water();
        let at = Vec3::new(0.0, 0.1, 0.0);
        let f = frame(at, Vec3::ZERO);
        w.frame(&api, std::ptr::null_mut(), &f, at, Some(0.1), ground(44, at, 0.0), 1.0, DT);
        assert!(!w.is_under());
        w.frame(&api, std::ptr::null_mut(), &f, at, None, ground(21, at, 0.0), 1.0, DT);
        assert!(!w.is_under());
        assert!(damage().is_empty() && pushes().is_empty());
    }

    #[test]
    fn climbing_out_ends_the_dive() {
        let _g = globals();
        let api = recording_api();
        let mut w = water();
        let low = Vec3::new(0.0, 0.1, 0.0);
        w.frame(&api, std::ptr::null_mut(), &frame(low, Vec3::ZERO), low, Some(0.1), ground(21, low, 0.0), 1.0, DT);
        assert!(w.is_under());
        let high = Vec3::new(0.0, 2.0, 0.0);
        w.frame(&api, std::ptr::null_mut(), &frame(high, Vec3::Y), high, Some(2.0), ground(21, low, 0.0), 1.1, DT);
        assert!(!w.is_under());
        assert_eq!(w.entries, 1);
    }

    #[test]
    fn dives_and_wet_props_are_logged_a_limited_number_of_times() {
        let _g = globals();
        let api = recording_api();
        let mut w = water();
        let low = Vec3::new(0.0, 0.1, 0.0);
        let high = Vec3::new(0.0, 2.0, 0.0);
        crate::log::take_lines();
        // 12 dives: each in and out, its props wet then dry, a second apart.
        for i in 0..12 {
            let t = 10.0 + 2.0 * i as f64;
            w.frame(&api, std::ptr::null_mut(), &frame(low, Vec3::ZERO), low, Some(0.1), ground(21, low, t), t, DT);
            w.frame(&api, std::ptr::null_mut(), &frame(high, Vec3::Y), high, Some(2.0), ground(21, low, t), t + 1.0, DT);
        }
        // Then 50 more seconds wet: a line a second, up to 40 in all.
        for i in 0..50 {
            let t = 40.0 + i as f64;
            w.frame(&api, std::ptr::null_mut(), &frame(low, Vec3::ZERO), low, Some(0.1), ground(21, low, t), t, DT);
        }
        let log = crate::log::take_lines();
        assert_eq!(w.entries, 13);
        assert_eq!(log.iter().filter(|l| l.contains("water: the drone went in")).count(), 10);
        assert_eq!(log.iter().filter(|l| l.contains("water: the drone is out")).count(), 10);
        assert_eq!(log.iter().filter(|l| l.starts_with("liquids: props under water")).count(), 40);
        let _ = (pushes(), damage());
    }
}
