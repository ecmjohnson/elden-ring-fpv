//! A drone pressed against a wall or a ceiling by its own thrust.
//!
//! After a crash the quad often ends up with its props facing the rock a few
//! centimetres away. Every motor then pushes its own corner into the
//! surface, so no motor can tilt it away (about any point of contact, each
//! thrust turns its arm into the rock), friction from that push holds it
//! against gravity, and the flight controller, unable to turn it, winds up
//! and keeps the motors high even at zero throttle (air mode). In the
//! user's flights the drone stayed on the wall for good. libfpv models prop
//! strikes for discs edge-on to a surface, not this.
//!
//! While the drone is pressed there and nearly still, the part of its
//! thrust that presses it into the surface is taken back each frame
//! (`fpv_drone_push` with that acceleration times the frame time, opposite
//! to it), after a small kick off the surface. The drone then hangs at the
//! surface with nothing pressing it: it slides down a wall, drops from a
//! ceiling, and the flight controller can turn it away. A quad lying on its
//! back on a floor is left alone (that's for turtle mode, as in reality).
//!
//! The push needs the quad's mass, which libfpv doesn't give: it is
//! estimated in free flight from the motors' thrust and the acceleration
//! along the quad's up (a = T/m + g), as a running least-squares fit.

use glam::{Quat, Vec3};

use crate::fpv::{self, Api, fpv_frame};
use crate::{game, log};

const UP: Vec3 = Vec3::Y;
const GRAVITY: Vec3 = Vec3::new(0.0, -9.81, 0.0);
/// From the drone's origin along its up: frame, battery and props.
const REACH: f32 = 0.15;
/// Pressed this long before the thrust is taken back.
const PRESSED_FOR: f32 = 0.1;
/// The first push of an episode, m/s off the surface.
const KICK: f32 = 0.3;
/// A little more than the thrust that presses it: mass errors then err on
/// the side of letting go.
const OVER: f32 = 1.25;
/// Mass samples only with no map collision this close in any axis direction.
const CLEAR: f32 = 0.6;
/// 1/kg until the fit has enough samples (a 5" quad, about 0.65 kg).
const DEFAULT_INV_MASS: f32 = 1.0 / 0.65;

#[derive(Default)]
pub struct Pin {
    // the mass fit: y = (a - g)·up = T / m
    s_tt: f64,
    s_ty: f64,
    samples: u32,
    prev_v: Option<Vec3>,
    /// No samples before this (after impacts, pushes and resets).
    quiet_until: f64,
    // pinned state
    pinned_for: f32,
    pushing: bool,
    pushed_frames: u32,
    last_kick: f64,
    pub episodes: u32,
}

impl Pin {
    /// 1/kg from the fit, once it has enough samples.
    pub fn inv_mass(&self) -> Option<f32> {
        if self.samples < 60 || self.s_tt <= 0.0 {
            return None;
        }
        let im = (self.s_ty / self.s_tt) as f32;
        (0.1..=100.0).contains(&im).then_some(im)
    }

    /// The drone's mass from the same fit, in kg.
    pub fn mass(&self) -> Option<f32> {
        self.inv_mass().map(|im| 1.0 / im)
    }

    /// The thrust into a surface is being taken back now.
    pub fn pushing(&self) -> bool {
        self.pushing
    }

    /// The drone was teleported (reset, repair, a test's placement).
    pub fn moved(&mut self) {
        self.prev_v = None;
        self.quiet_until = log::elapsed() + 0.3;
    }

    /// Every flight frame after the tick. `havok` is the drone's origin in
    /// Havok space, `agl` its height over the ground under it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn frame(&mut self, api: &Api, drone: *mut fpv::fpv_drone, frame: &fpv_frame, havok: Vec3, agl: Option<f32>, dt: f32, enabled: bool) {
        let now = log::elapsed();
        let v = Vec3::from_array(frame.velocity);
        let up = Quat::from_array(frame.rotation) * UP;
        let thrust: f32 = frame.motors.iter().map(|m| m.thrust_newton.max(0.0)).sum();
        let armed = frame.flags & fpv::FPV_DRONE_ARMED != 0;
        if frame.impact_count > 0 {
            self.quiet_until = self.quiet_until.max(now + 0.3);
        }

        // Pressed against a wall or a ceiling?
        let pressed = if enabled && armed && thrust > 0.2 && v.length() < 4.0 {
            game::cast_ray_with_normal(havok, up, REACH, game::RAY_FILTER_MAP)
                .map(|(_, n)| n)
                .filter(|n| n.dot(up) < -0.5 && n.y < 0.7 && v.dot(*n) < 2.0)
        } else {
            None
        };
        match pressed {
            Some(n) => {
                self.pinned_for += dt;
                if self.pinned_for >= PRESSED_FOR {
                    let im = self.inv_mass().unwrap_or(DEFAULT_INV_MASS);
                    let into = OVER * thrust * im * (-up.dot(n)).max(0.0);
                    let mut push = n * (into * dt.clamp(0.0, 0.05));
                    if !self.pushing {
                        self.episodes += 1;
                        if now - self.last_kick > 0.5 {
                            push += n * KICK;
                            self.last_kick = now;
                        }
                        if self.episodes <= 5 || self.episodes.is_multiple_of(20) {
                            log!(
                                "pinned #{}: props pressed against {:.2?} at {:.1} N ({:.1} m/s² into it, mass {}); taking that thrust back",
                                self.episodes,
                                n,
                                thrust,
                                into,
                                match self.inv_mass() {
                                    Some(im) => format!("{:.3} kg", 1.0 / im),
                                    None => "not measured yet".into(),
                                }
                            );
                        }
                    }
                    self.pushing = true;
                    self.pushed_frames += 1;
                    unsafe { (api.fpv_drone_push)(drone, push.to_array().as_ptr(), 0) };
                    self.quiet_until = now + 0.3;
                }
            }
            None => {
                self.pinned_for = 0.0;
                if self.pushing {
                    self.pushing = false;
                    if self.episodes <= 5 || self.episodes.is_multiple_of(20) {
                        log!("pinned #{}: free after {} frames", self.episodes, self.pushed_frames);
                    }
                    self.pushed_frames = 0;
                }
            }
        }

        // The mass fit, in free flight away from everything.
        if let Some(pv) = self.prev_v {
            let free = armed
                && now >= self.quiet_until
                && (1.0 / 250.0..=1.0 / 15.0).contains(&dt)
                && v.length() < 10.0
                && agl.is_some_and(|a| a > 1.0)
                && thrust > 0.3
                && in_the_clear(havok);
            let a = (v - pv) / dt;
            if free && a.length() < 150.0 {
                let had = self.inv_mass();
                let y = (a - GRAVITY).dot(up) as f64;
                let t = thrust as f64;
                // forget slowly: a preset switched mid-flight is learnt in seconds
                self.s_tt = self.s_tt * 0.998 + t * t;
                self.s_ty = self.s_ty * 0.998 + t * y;
                self.samples += 1;
                if had.is_none() {
                    if let Some(im) = self.inv_mass() {
                        log!("drone mass measured in flight: {:.3} kg", 1.0 / im);
                    }
                }
            }
        }
        self.prev_v = Some(v);
    }
}

/// Nothing of the map within `CLEAR` along the six axis directions.
fn in_the_clear(havok: Vec3) -> bool {
    [Vec3::X, -Vec3::X, Vec3::Y, -Vec3::Y, Vec3::Z, -Vec3::Z]
        .iter()
        .all(|d| game::cast_ray(havok, *d * CLEAR, game::RAY_FILTER_MAP).is_none())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{frame_at, globals, plane, pushes, recording_api, set_world};

    /// An armed drone at rest at `at` with `thrust` newtons over its props.
    fn armed(at: Vec3, thrust: f32) -> Box<fpv_frame> {
        let mut f = frame_at(at);
        f.flags = fpv::FPV_DRONE_ARMED;
        for m in f.motors.iter_mut() {
            m.thrust_newton = thrust / 4.0;
        }
        f
    }

    fn ceiling(over: Vec3, gap: f32) {
        set_world(&[plane(over + Vec3::Y * gap, -Vec3::Y)]);
    }

    #[test]
    fn no_mass_before_enough_samples() {
        let mut p = Pin::default();
        assert_eq!(p.inv_mass(), None);
        p.samples = 59;
        p.s_tt = 1.0;
        p.s_ty = 1.5;
        assert_eq!((p.inv_mass(), p.mass()), (None, None));
        p.samples = 60;
        assert_eq!((p.inv_mass(), p.mass()), (Some(1.5), Some(1.0 / 1.5)));
    }

    #[test]
    fn an_impossible_mass_is_no_mass() {
        let mut p = Pin { samples: 100, s_tt: 1.0, s_ty: 500.0, ..Default::default() };
        assert_eq!(p.inv_mass(), None);
        p.s_ty = -1.0;
        assert_eq!(p.inv_mass(), None);
    }

    #[test]
    fn a_drone_pressed_against_a_ceiling_is_pushed_off_it() {
        let _g = globals();
        let api = recording_api();
        let at = Vec3::new(0.0, 10.0, 0.0);
        ceiling(at, 0.1);
        let f = armed(at, 8.0);
        let mut p = Pin::default();
        p.frame(&api, std::ptr::null_mut(), &f, at, Some(10.0), 0.05, true);
        assert!(pushes().is_empty(), "not yet: pressed for 0.05 s");
        p.frame(&api, std::ptr::null_mut(), &f, at, Some(10.0), 0.05, true);
        let v = pushes();
        assert_eq!(v.len(), 1);
        assert!(v[0].y < -0.5 && v[0].x.abs() < 1e-3, "down and away: {:?}", v[0]);
        assert!(p.pushing());
        assert_eq!(p.episodes, 1);
    }

    #[test]
    fn each_episode_starts_with_a_kick_off_the_wall_at_most_every_half_second() {
        let _g = globals();
        let api = recording_api();
        let at = Vec3::new(0.0, 10.0, 0.0);
        let f = armed(at, 8.0);
        // The mass measured: 0.5 kg.
        let mut p = Pin { samples: 100, s_tt: 1.0, s_ty: 2.0, ..Default::default() };
        crate::log::set_clock(100.0);
        crate::log::take_lines();
        let mut kicks = Vec::new();
        for episode in 0..8 {
            ceiling(at, 0.1);
            p.frame(&api, std::ptr::null_mut(), &f, at, Some(10.0), 0.05, true);
            p.frame(&api, std::ptr::null_mut(), &f, at, Some(10.0), 0.05, true);
            let v = pushes();
            assert_eq!(v.len(), 1, "episode {episode}");
            // 1.25 x 8 N x 2/kg x 0.05 s = 1.0 m/s back, plus the kick.
            kicks.push(v[0].y < -(1.0 + KICK * 0.5));
            set_world(&[]);
            p.frame(&api, std::ptr::null_mut(), &f, at, Some(10.0), 0.05, true);
            assert!(!p.pushing());
            // The next episode 0.3 s later, then 1 s later, by turns.
            crate::log::set_clock(crate::log::elapsed() + if episode % 2 == 0 { 0.3 } else { 1.0 });
        }
        assert_eq!(kicks, vec![true, false, true, false, true, false, true, false]);
        let log = crate::log::take_lines();
        assert_eq!(log.iter().filter(|l| l.contains("taking that thrust back")).count(), 5, "{log:?}");
        assert_eq!(log.iter().filter(|l| l.contains("free after")).count(), 5);
        assert!(log[0].contains("mass 0.500 kg"), "{}", log[0]);
        crate::log::set_clock(0.0);
    }

    #[test]
    fn it_is_let_go_once_free() {
        let _g = globals();
        let api = recording_api();
        let at = Vec3::new(0.0, 10.0, 0.0);
        ceiling(at, 0.1);
        let f = armed(at, 8.0);
        let mut p = Pin::default();
        for _ in 0..3 {
            p.frame(&api, std::ptr::null_mut(), &f, at, Some(10.0), 0.05, true);
        }
        assert!(p.pushing());
        set_world(&[]);
        p.frame(&api, std::ptr::null_mut(), &f, at, Some(10.0), 0.05, true);
        assert!(!p.pushing());
    }

    #[test]
    fn disabled_disarmed_or_idle_drones_are_left_alone() {
        let _g = globals();
        let api = recording_api();
        let at = Vec3::new(0.0, 10.0, 0.0);
        ceiling(at, 0.1);
        let mut disarmed = armed(at, 8.0);
        disarmed.flags = 0;
        for (f, enabled) in [(armed(at, 8.0), false), (disarmed, true), (armed(at, 0.1), true)] {
            let mut p = Pin::default();
            for _ in 0..4 {
                p.frame(&api, std::ptr::null_mut(), &f, at, Some(10.0), 0.05, enabled);
            }
            assert!(!p.pushing());
        }
        assert!(pushes().is_empty());
    }

    #[test]
    fn hovering_in_the_open_measures_the_mass() {
        let _g = globals();
        set_world(&[]);
        let api = recording_api();
        let at = Vec3::new(0.0, 10.0, 0.0);
        let f = armed(at, 0.65 * 9.81);
        let mut p = Pin::default();
        for _ in 0..70 {
            p.frame(&api, std::ptr::null_mut(), &f, at, Some(10.0), 1.0 / 60.0, true);
        }
        let kg = 1.0 / p.inv_mass().expect("measured");
        assert!((kg - 0.65).abs() < 0.01, "{kg} kg");
    }

    #[test]
    fn a_teleport_pauses_the_measurement() {
        let _g = globals();
        set_world(&[]);
        let api = recording_api();
        let at = Vec3::new(0.0, 10.0, 0.0);
        let f = armed(at, 6.0);
        let mut p = Pin::default();
        p.moved();
        for _ in 0..70 {
            p.frame(&api, std::ptr::null_mut(), &f, at, Some(10.0), 1.0 / 60.0, true);
        }
        assert_eq!(p.samples, 0, "the clock stands at 0 in tests: still quiet");
    }
}
