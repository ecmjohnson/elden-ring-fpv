//! libfpv's rays (fpv_world_set_raycast_callback_ex), answered with Havok
//! rays against the map's collision, for all that libfpv doesn't have as
//! triangles (`mesh.rs`): a ray that hits one of those is a miss here,
//! libfpv finds that surface itself.
//!
//! Moving surfaces (lifts, the walking mausoleums): a hit on a Havok body
//! that has a motion of its own says where that body is this frame (its
//! pose, the same for every ray of a tick), so libfpv's planes ride with
//! it and a drone perched on it is carried along (libfpv's guide, "Moving
//! surfaces"), without sliding off (`mesh::CARRIES`). The map's static
//! collision has no motion and no pose.
//!
//! Havok's ray test is two-sided: a ray that starts behind a surface (inside
//! a rock) hits that surface's back. libfpv casts rays from the drone's
//! centre and, near a surface, from each arm's sphere; when a prop dips
//! into rock, the rays from its sphere start inside it, and their hits
//! become planes facing into the rock. The drone is then between two planes
//! facing each other and sticks to the wall (seen in flights:
//! an impact with the wall's normal, then one with the opposite normal).
//!
//! The guard: a ray must start where the drone's centre can see. Each batch
//! of rays (one `fpv_drone_tick`, `fpv_drone_create` or `fpv_drone_reset`)
//! starts with the centre's ray along the X axis; every later ray whose
//! origin is near the centre but behind a surface seen from the centre is
//! answered as a miss. libfpv's own cut logic then treats the sphere as in
//! free space, as it does for a sphere that starts behind a plane.

use std::ffi::{c_int, c_void};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use glam::Vec3;

use crate::game::BodyPose;
use crate::{fpv, game, log, log_every, mesh, world};

/// Runtime switch (`set ray_guard 0` in a test script).
pub static GUARD: AtomicBool = AtomicBool::new(true);

/// Test (`set quiet 1`): the drone goes through characters and loose things.
#[cfg(feature = "debug-tools")]
pub static QUIET: AtomicBool = AtomicBool::new(false);

/// Whether the drone goes through `body` in such a test: it belongs to no map
/// and has a motion of its own (a character's limb, a broken crate).
#[cfg(feature = "debug-tools")]
pub fn let_through(body: u32) -> bool {
    QUIET.load(Ordering::Relaxed) && game::bodies().is_some_and(|b| b.floor(body).is_none() && b.pose(body).is_some_and(|p| p.moving))
}

/// A body with no motion of its own carries what rests on it for this long
/// after it moved (s).
const CARRIES_FOR: f64 = 0.5;

#[derive(Default, Debug, Clone, Copy)]
pub struct Counts {
    /// Rays that hit a surface libfpv has as triangles.
    pub on_triangles: u32,
    /// Rays answered as misses because their origin is hidden from the centre.
    pub hidden_rays: u32,
    /// Distinct hidden origins (one per sphere per tick).
    pub hidden_origins: u32,
    /// Ticks whose centre was behind a surface seen from the last free centre.
    pub centre_hidden: u32,
}

#[derive(Default)]
struct State {
    batch_start: bool,
    /// This batch's centre (libfpv coordinates).
    centre: Option<Vec3>,
    /// The last centre that was seen from the one before it.
    free_centre: Option<Vec3>,
    /// The last origin checked in this batch: (origin, visible).
    cache: Option<(Vec3, bool)>,
    counts: Counts,
    /// Bodies hit in this batch and their poses when they move (one pose
    /// per body per tick), and whether they carry what rests on them.
    poses: Vec<(u32, Option<(BodyPose, bool)>)>,
    /// Moving bodies seen so far (logged once each, up to 30).
    movers: Vec<u32>,
    /// The last position of the bodies hit lately (up to 64; libfpv
    /// coordinates), and when they last moved.
    last: Vec<(u32, Vec3, Option<f64>)>,
}

static STATE: Mutex<State> = Mutex::new(State {
    batch_start: false,
    centre: None,
    free_centre: None,
    cache: None,
    counts: Counts { on_triangles: 0, hidden_rays: 0, hidden_origins: 0, centre_hidden: 0 },
    poses: Vec::new(),
    movers: Vec::new(),
    last: Vec::new(),
});

/// Before each libfpv call that casts a batch of rays.
pub fn new_batch() {
    let mut s = state();
    s.batch_start = true;
    s.centre = None;
    s.cache = None;
    s.poses.clear();
}

/// The rays' state; still there after a panic while it was held (each ray
/// is answered in its own `catch_unwind`).
fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|p| p.into_inner())
}

/// The pose of the body a ray hit: read once per batch. Every body gets
/// one, still or not: the game moves some bodies it keeps without a motion
/// of its own (they read as still to libfpv while they are). A body seen
/// to move (or with a motion) is logged once, and carries what rests on it
/// (while it moves, if it has no motion).
fn hit_pose(body: u32, hit: Vec3) -> Option<(BodyPose, bool)> {
    let mut s = state();
    if let Some((_, p)) = s.poses.iter().find(|(b, _)| *b == body) {
        return *p;
    }
    let p = game::body_pose(body);
    let mut carries = false;
    if let Some(p) = p {
        // In libfpv's steady frame: the game's re-basing moves every body
        // (the map's too) in Havok's.
        let at = world::to_fpv(p.pos);
        let now = log::elapsed();
        let moved = match s.last.iter_mut().find(|(b, ..)| *b == body) {
            Some((_, last, when)) => {
                if (*last - at).length() > 0.005 {
                    *when = Some(now);
                }
                *last = at;
                when.is_some_and(|t| now - t < CARRIES_FOR)
            }
            None => {
                if s.last.len() >= 64 {
                    s.last.remove(0);
                }
                s.last.push((body, at, None));
                false
            }
        };
        carries = p.moving || moved;
        if carries && !s.movers.contains(&body) && s.movers.len() < 30 {
            s.movers.push(body);
            log!(
                "moving surface: body {body} at Havok {:.2?} (rotation {:.3?}, {}), hit {:.2} m from it",
                p.pos,
                p.rot,
                if p.moving { "a motion of its own" } else { "seen to move" },
                (hit - p.pos).length()
            );
        }
    }
    let p = p.map(|p| (p, carries));
    s.poses.push((body, p));
    p
}

/// At a launch: forget the last flight.
pub fn reset() {
    *state() = State::default();
}

pub fn counts() -> Counts {
    state().counts
}

/// Whether the body a ray hit is on the move. A drone that rides it can
/// seem to be on either side of its surface: libfpv shows the drone where
/// it was some milliseconds ago, the game's body is where this frame draws
/// it, and a lift goes several centimetres in that time, about as much as
/// the drone's centre is over it.
pub fn on_the_move(body: u32) -> bool {
    moves(&state().last, body)
}

fn moves(last: &[(u32, Vec3, Option<f64>)], body: u32) -> bool {
    let now = log::elapsed();
    mesh::moves(body)
        || last.iter().any(|(b, _, when)| *b == body && when.is_some_and(|t| now - t < CARRIES_FOR))
        || game::body_pose(body).is_some_and(|p| mesh::moves_with(world::to_fpv(p.pos)))
}

/// What the segment from `a` to `b` (libfpv coordinates) hits of the map's
/// collision.
fn between(a: Vec3, b: Vec3) -> Option<game::BodyHit> {
    let d = b - a;
    let l = d.length();
    if l < 1e-4 {
        return None;
    }
    let from = world::to_havok(a);
    game::cast_ray_body(from, d, game::RAY_FILTER_MAP).filter(|h| (h.point - from).dot(d / l) < l - 1e-3)
}

/// Whether the segment from `a` to `b` (libfpv coordinates) is clear of the
/// map's collision.
fn clear(a: Vec3, b: Vec3) -> bool {
    between(a, b).is_none()
}
/// libfpv's rays (fpv_world_set_raycast_callback_ex): libfpv coordinates
/// in, Havok rays against the map's collision, distance and normal out, and
/// the pose of what was hit when it moves.
///
/// # Safety
/// Called by libfpv, with three floats at each pointer and its hit at the last.
pub unsafe extern "C" fn raycast_cb(
    _user: *mut c_void,
    origin: *const f32,
    direction: *const f32,
    max_distance: f32,
    out_hit: *mut fpv::fpv_raycast_hit_ex,
) -> c_int {
    let r = std::panic::catch_unwind(|| {
        let o = unsafe { Vec3::new(*origin, *origin.add(1), *origin.add(2)) };
        let d = unsafe { Vec3::new(*direction, *direction.add(1), *direction.add(2)) };
        // (A ray from nowhere, or to nowhere, isn't the game's to answer.)
        let to = d.try_normalize().filter(|_| d.length_squared() >= 1e-12 && o.is_finite() && max_distance.is_finite() && max_distance > 0.0);
        let Some(d) = to else { return 0 };
        batch_centre(o, d);
        let oh = world::to_havok(o);
        let Some(hit) = game::cast_ray_body(oh, d * max_distance, game::RAY_FILTER_MAP) else { return 0 };
        if mesh::covers(hit.body, world::to_fpv(hit.point)) {
            state().counts.on_triangles += 1;
            return 0;
        }
        #[cfg(feature = "debug-tools")]
        if let_through(hit.body) {
            return 0;
        }
        if !guard_allows(o) {
            return 0;
        }
        let pose = hit_pose(hit.body, hit.point);
        // A second body of a lift that libfpv has: seen from the drone on
        // its plate only when it is a little under or over it, and new to
        // libfpv then, which would take it for one that stands still.
        if pose.is_some_and(|(p, _)| mesh::covers_with(world::to_fpv(p.pos), world::to_fpv(hit.point))) {
            state().counts.on_triangles += 1;
            return 0;
        }
        let (t, n) = game::normal_at(oh, d, max_distance, game::RAY_FILTER_MAP, hit.point);
        // (A hit at the ray's very end can be a rounding past it.)
        let t = t.min(max_distance);
        let mut h = fpv::fpv_raycast_hit_ex::default();
        h.hit.distance = t;
        h.hit.normal = [n.x, n.y, n.z];
        if let Some((p, carries)) = pose {
            h.hit.object_id = hit.body + 1;
            h.hit.material = if carries { mesh::CARRIES } else { 0 };
            h.flags = fpv::FPV_RAYCAST_HIT_POSE;
            h.object_position = world::to_fpv(p.pos).to_array();
            h.object_rotation = p.rot.to_array();
        }
        unsafe { write_hit(out_hit, &h) };
        1
    });
    r.unwrap_or(0)
}

/// Writes `h` into libfpv's hit, no field past the `struct_size` libfpv
/// set (an older libfpv's hit is shorter).
unsafe fn write_hit(out: *mut fpv::fpv_raycast_hit_ex, h: &fpv::fpv_raycast_hit_ex) {
    let size = (unsafe { (*out).struct_size } as usize).min(std::mem::size_of::<fpv::fpv_raycast_hit_ex>());
    if size <= 4 {
        return;
    }
    unsafe { std::ptr::copy_nonoverlapping((h as *const _ as *const u8).add(4), (out as *mut u8).add(4), size - 4) };
}

/// Takes the drone's centre from libfpv's first ray of a batch: from the
/// centre, along X.
fn batch_centre(o: Vec3, d: Vec3) {
    let mut s = state();
    if !std::mem::take(&mut s.batch_start) || d.x.abs() <= 0.99 {
        return;
    }
    s.centre = Some(o);
    match s.free_centre {
        Some(f) if (o - f).length() < 3.0 && between(f, o).is_some_and(|h| !moves(&s.last, h.body)) => {
            s.counts.centre_hidden += 1;
            let n = s.counts.centre_hidden;
            log_every!(1.0, "ray guard: the drone's centre {o:.2?} is behind a surface seen from {f:.2?} ({n} ticks)");
        }
        _ => s.free_centre = Some(o),
    }
}

/// False when a ray from `o` starts behind a surface seen from the drone's
/// centre.
fn guard_allows(o: Vec3) -> bool {
    let mut s = state();
    if !GUARD.load(Ordering::Relaxed) {
        return true;
    }
    let Some(c) = s.centre else { return true };
    let l = (o - c).length();
    if l < 1e-3 || l > 1.0 {
        return true;
    }
    let visible = match s.cache {
        Some((co, v)) if co == o => v,
        _ => {
            let v = clear(c, o);
            s.cache = Some((o, v));
            if !v {
                s.counts.hidden_origins += 1;
                if s.counts.hidden_origins <= 5 {
                    log!("ray guard: rays from {o:.2?} start behind a surface seen from the centre {c:.2?}; answered as misses");
                }
            }
            v
        }
    };
    if !visible {
        s.counts.hidden_rays += 1;
    }
    visible
}

/// One-time check at launch: does a ray from under the ground hit the
/// ground's back? (Havok's test is two-sided if it does.)
pub fn log_two_sided(ground_havok: Vec3) {
    let from = ground_havok - Vec3::Y * 0.3;
    let up = game::cast_ray(from, Vec3::Y * 1.0, game::RAY_FILTER_MAP);
    let down = game::cast_ray(ground_havok + Vec3::Y * 0.3, -Vec3::Y * 1.0, game::RAY_FILTER_MAP);
    log!(
        "ray test at the launch spot: from 0.3 m under the ground up {:?}, from 0.3 m above down {:?}",
        up.map(|h| h.y - from.y),
        down.map(|h| ground_havok.y + 0.3 - h.y)
    );
}

/// The last open spot of the drone's centre, when its centre is now behind
/// a surface seen from there (inside a rock) and not far from `here`.
pub fn free_centre_if_hidden(here: Vec3) -> Option<Vec3> {
    let s = state();
    // The free centre is set with the first centre.
    let (Some(c), Some(f)) = (s.centre, s.free_centre) else { return None };
    (c != f && (here - f).length() < 3.0).then_some(f)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{floor, globals, plane, set_body, set_world};
    use glam::Quat;

    fn hit_ex() -> fpv::fpv_raycast_hit_ex {
        fpv::fpv_raycast_hit_ex { struct_size: std::mem::size_of::<fpv::fpv_raycast_hit_ex>() as u32, ..Default::default() }
    }

    fn cast(o: [f32; 3], d: [f32; 3], max: f32, hit: &mut fpv::fpv_raycast_hit_ex) -> c_int {
        unsafe { raycast_cb(std::ptr::null_mut(), o.as_ptr(), d.as_ptr(), max, hit) }
    }

    /// The global ray state, fresh, for one test.
    fn fresh() -> crate::testing::Globals {
        let g = globals();
        reset();
        GUARD.store(true, Ordering::Relaxed);
        g
    }

    /// A batch whose centre ray (along X) starts at `c`.
    fn batch(c: Vec3) {
        new_batch();
        batch_centre(c, Vec3::X);
        assert!(guard_allows(c));
    }

    #[test]
    fn the_ray_state_outlives_a_panic_while_it_was_held() {
        let _g = fresh();
        let _ = std::thread::spawn(|| {
            let _s = STATE.lock().unwrap();
            panic!("poisons the ray state");
        })
        .join();
        assert!(STATE.is_poisoned());
        set_world(&[plane(Vec3::new(0.2, 0.0, 0.0), Vec3::X)]);
        batch(Vec3::ZERO);
        assert!(!guard_allows(Vec3::new(0.4, 0.0, 0.0)), "still guarded");
        assert_eq!(counts().hidden_rays, 1);
        STATE.clear_poison();
        reset();
    }

    #[test]
    fn reset_clears_the_counts() {
        let _g = fresh();
        let c = counts();
        assert_eq!((c.hidden_rays, c.hidden_origins, c.centre_hidden), (0, 0, 0));
    }

    #[test]
    fn rays_from_behind_a_surface_are_misses() {
        let _g = fresh();
        set_world(&[plane(Vec3::new(0.2, 0.0, 0.0), Vec3::X)]);
        batch(Vec3::ZERO);
        assert!(!guard_allows(Vec3::new(0.4, 0.0, 0.0)));
        assert!(!guard_allows(Vec3::new(0.4, 0.0, 0.0)), "the same origin, cached");
        let c = counts();
        assert_eq!((c.hidden_rays, c.hidden_origins), (2, 1));
    }

    #[test]
    fn rays_from_the_open_are_kept() {
        let _g = fresh();
        set_world(&[plane(Vec3::new(2.0, 0.0, 0.0), Vec3::X)]);
        batch(Vec3::ZERO);
        assert!(guard_allows(Vec3::new(0.4, 0.0, 0.0)));
        assert_eq!(counts().hidden_rays, 0);
    }

    #[test]
    fn the_guard_switch_and_far_origins_let_rays_through() {
        let _g = fresh();
        set_world(&[plane(Vec3::new(0.2, 0.0, 0.0), Vec3::X)]);
        batch(Vec3::ZERO);
        assert!(guard_allows(Vec3::new(1.5, 0.0, 0.0)), "more than 1 m from the centre");
        GUARD.store(false, Ordering::Relaxed);
        assert!(guard_allows(Vec3::new(0.4, 0.0, 0.0)));
        GUARD.store(true, Ordering::Relaxed);
    }

    #[test]
    fn a_centre_inside_rock_points_back_to_the_last_open_spot() {
        let _g = fresh();
        set_world(&[plane(Vec3::new(0.5, 0.0, 0.0), Vec3::X)]);
        batch(Vec3::ZERO);
        assert_eq!(free_centre_if_hidden(Vec3::ZERO), None);
        batch(Vec3::new(1.0, 0.0, 0.0));
        assert_eq!(counts().centre_hidden, 1);
        assert_eq!(free_centre_if_hidden(Vec3::new(1.0, 0.0, 0.0)), Some(Vec3::ZERO));
        assert_eq!(free_centre_if_hidden(Vec3::new(10.0, 0.0, 0.0)), None, "too far to go back");
    }

    #[test]
    fn the_callback_answers_with_distance_and_normal() {
        let _g = fresh();
        set_world(&[floor(0.0)]);
        let mut hit = hit_ex();
        assert_eq!(cast([0.0, 1.0, 0.0], [0.0, -2.0, 0.0], 5.0, &mut hit), 1);
        assert!((hit.hit.distance - 1.0).abs() < 1e-4);
        assert!(Vec3::from_array(hit.hit.normal).abs_diff_eq(Vec3::Y, 1e-3));
        assert_eq!((hit.flags, hit.hit.object_id), (0, 0), "a body with no pose known");
    }

    #[test]
    fn a_hit_at_the_very_end_of_a_ray_counts() {
        let _g = fresh();
        set_world(&[floor(0.0)]);
        let mut hits = 0;
        for i in 1..500 {
            let (o, to) = (Vec3::new(0.0, i as f32 * 0.013, 0.0), Vec3::new(0.7, 0.0, i as f32 * 0.003));
            let max = (to - o).length();
            let found = crate::testing::ray(o, (to - o).normalize() * max).is_some();
            let mut hit = hit_ex();
            assert_eq!(cast(o.to_array(), (to - o).to_array(), max, &mut hit), found as c_int, "ray {i}");
            assert!(hit.hit.distance <= max, "ray {i}: {} of {max}", hit.hit.distance);
            hits += found as u32;
        }
        assert!(hits > 100, "{hits}");
    }

    #[test]
    fn the_callback_misses_out_of_reach_or_without_a_direction() {
        let _g = fresh();
        set_world(&[floor(0.0)]);
        let o = [0.0f32, 1.0, 0.0];
        let mut hit = hit_ex();
        assert_eq!(cast(o, [0.0, -1.0, 0.0], 0.5, &mut hit), 0);
        assert_eq!(cast(o, [0.0, 0.0, 0.0], 5.0, &mut hit), 0);
        assert_eq!(cast(o, [0.0, -1.0, 0.0], 0.0, &mut hit), 0);
        assert_eq!(cast(o, [0.0, 1.0, 0.0], 5.0, &mut hit), 0);
    }

    #[test]
    fn a_ray_with_a_number_that_is_none_never_reaches_the_game() {
        let _g = fresh();
        set_world(&[floor(0.0)]);
        let (o, down) = ([0.0f32, 1.0, 0.0], [0.0f32, -1.0, 0.0]);
        let mut hit = hit_ex();
        let asked = crate::testing::RAYS.get();
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            for i in 0..3 {
                let (mut from, mut to) = (o, down);
                (from[i], to[i]) = (bad, bad);
                assert_eq!((cast(from, down, 5.0, &mut hit), cast(o, to, 5.0, &mut hit)), (0, 0), "{bad} in {i}");
            }
            assert_eq!(cast(o, down, bad, &mut hit), 0, "{bad} m");
        }
        assert_eq!(crate::testing::RAYS.get(), asked);
        assert_eq!(cast(o, down, 5.0, &mut hit), 1, "the next one is a ray again");
    }

    #[test]
    fn a_ray_on_triangles_libfpv_has_is_a_miss() {
        use crate::testing::{MeshShape, map_body, recording_api, set_havok};
        let _g = fresh();
        let api = recording_api();
        // The same floor for the rays and as a mesh, on body 1; a post of
        // another shape on body 2.
        set_world(&[floor(0.0).on_body(1)]);
        let (a, b) = (Vec3::new(-2.0, 0.0, -2.0), Vec3::new(2.0, 0.0, 2.0));
        let m = MeshShape::new(&[[a, Vec3::new(-2.0, 0.0, 2.0), b], [a, b, Vec3::new(2.0, 0.0, -2.0)]]);
        set_havok(&[None, Some(map_body(&m, Vec3::ZERO))]);
        let mut hit = hit_ex();
        let down = |hit: &mut _| cast([0.5, 1.0, 0.0], [0.0, -1.0, 0.0], 5.0, hit);
        assert_eq!(down(&mut hit), 1, "not loaded yet");
        mesh::tests::load(&api, Vec3::Y);
        assert_eq!(down(&mut hit), 0, "libfpv finds the floor itself");
        assert_eq!(counts().on_triangles, 1);
        assert_eq!(cast([5.0, 1.0, 0.0], [0.0, -1.0, 0.0], 5.0, &mut hit), 1, "past the mesh");
        set_world(&[floor(0.5).on_body(2)]);
        assert_eq!(down(&mut hit), 1, "in front of it");
        assert!((hit.hit.distance - 0.5).abs() < 1e-3);
    }

    #[test]
    fn a_moving_body_gives_its_pose_and_a_stable_id() {
        let _g = fresh();
        let lift = Vec3::new(1.0, -0.5, 2.0);
        let rot = Quat::from_rotation_y(0.3);
        set_world(&[floor(-0.5).on_body(7)]);
        set_body(7, BodyPose { pos: lift, rot, moving: true });
        new_batch();
        let mut hit = hit_ex();
        assert_eq!(cast([0.0, 1.0, 0.0], [0.0, -1.0, 0.0], 5.0, &mut hit), 1);
        assert_eq!(hit.flags, fpv::FPV_RAYCAST_HIT_POSE);
        assert_eq!(hit.hit.object_id, 8, "non-zero, from the body");
        assert!(Vec3::from_array(hit.object_position).abs_diff_eq(world::to_fpv(lift), 1e-5));
        assert!(Quat::from_array(hit.object_rotation).abs_diff_eq(rot, 1e-6));
        assert_eq!(hit.hit.material, mesh::CARRIES);
    }

    #[test]
    fn a_lift_that_passes_the_drones_centre_hides_nothing() {
        let _g = fresh();
        let plate = |y: f32| {
            log::set_clock(log::elapsed() + 0.02);
            set_world(&[floor(y).on_body(3)]);
            set_body(3, BodyPose { pos: Vec3::Y * y, rot: Quat::IDENTITY, moving: false });
            new_batch();
            let mut hit = hit_ex();
            cast([0.0, 0.0, 0.0], [1.0, 0.0, 0.0], 5.0, &mut hit);
            cast([0.0, 0.0, 0.0], [0.0, -1.0, 0.0], 5.0, &mut hit);
        };
        // Up, 5 cm under the centre each time libfpv asks...
        for y in [-0.45, -0.25, -0.05] {
            plate(y);
        }
        // ... but once it is over it already.
        plate(0.03);
        assert!(on_the_move(3) && !on_the_move(4));
        let mut hit = hit_ex();
        new_batch();
        cast([0.0, 0.1, 0.0], [1.0, 0.0, 0.0], 5.0, &mut hit);
        assert_eq!(counts().centre_hidden, 0);
        assert_eq!(free_centre_if_hidden(Vec3::ZERO), None, "R mends the drone on the lift, not under it");
    }

    #[test]
    fn a_body_with_no_motion_carries_while_it_moves() {
        let _g = fresh();
        set_world(&[floor(0.0).on_body(3)]);
        let material = |x: f32, dt: f64| {
            log::set_clock(log::elapsed() + dt);
            set_body(3, BodyPose { pos: Vec3::X * x, rot: Quat::IDENTITY, moving: false });
            new_batch();
            let mut hit = hit_ex();
            cast([0.0, 1.0, 0.0], [0.0, -1.0, 0.0], 5.0, &mut hit);
            hit.hit.material
        };
        assert_eq!([material(0.0, 0.0), material(0.0, 0.1), material(0.1, 0.1)], [0, 0, mesh::CARRIES]);
        assert_eq!([material(0.1, 0.4), material(0.1, 0.2)], [mesh::CARRIES, 0], "half a second after it stopped");
    }

    #[test]
    fn a_body_with_no_motion_gives_its_pose_too() {
        // The game moves some bodies it keeps without a motion (static):
        // their pose still says where they are.
        let _g = fresh();
        set_world(&[floor(0.0).on_body(3)]);
        set_body(3, BodyPose { pos: Vec3::new(0.0, 0.0, 4.0), rot: Quat::IDENTITY, moving: false });
        new_batch();
        let mut hit = hit_ex();
        assert_eq!(cast([0.0, 1.0, 0.0], [0.0, -1.0, 0.0], 5.0, &mut hit), 1);
        assert_eq!((hit.flags, hit.hit.object_id), (fpv::FPV_RAYCAST_HIT_POSE, 4));
        assert!(Vec3::from_array(hit.object_position).abs_diff_eq(world::to_fpv(Vec3::new(0.0, 0.0, 4.0)), 1e-5));
        // Seen to move at the next tick: the same id, the new pose.
        set_body(3, BodyPose { pos: Vec3::new(0.0, 0.5, 4.0), rot: Quat::IDENTITY, moving: false });
        new_batch();
        cast([0.0, 2.0, 0.0], [0.0, -1.0, 0.0], 5.0, &mut hit);
        assert_eq!(hit.hit.object_id, 4);
        assert!(Vec3::from_array(hit.object_position).abs_diff_eq(world::to_fpv(Vec3::new(0.0, 0.5, 4.0)), 1e-5));
    }

    #[test]
    fn every_ray_of_a_tick_gives_the_same_pose() {
        let _g = fresh();
        set_world(&[floor(0.0).on_body(5)]);
        set_body(5, BodyPose { pos: Vec3::ZERO, rot: Quat::IDENTITY, moving: true });
        new_batch();
        let mut a = hit_ex();
        cast([0.0, 1.0, 0.0], [0.0, -1.0, 0.0], 5.0, &mut a);
        // The body moves during the tick: the tick keeps the first pose.
        set_body(5, BodyPose { pos: Vec3::Y, rot: Quat::IDENTITY, moving: true });
        let mut b = hit_ex();
        cast([0.5, 1.0, 0.0], [0.0, -1.0, 0.0], 5.0, &mut b);
        assert_eq!(a.object_position, b.object_position);
        // The next tick reads it again.
        new_batch();
        let mut c = hit_ex();
        cast([0.0, 2.0, 0.0], [0.0, -1.0, 0.0], 5.0, &mut c);
        assert!(Vec3::from_array(c.object_position).abs_diff_eq(world::to_fpv(Vec3::Y), 1e-5));
    }

    #[test]
    fn a_body_moves_with_a_motion_or_once_seen_to_move() {
        let _g = fresh();
        set_world(&[floor(0.0).on_body(3)]);
        set_body(3, BodyPose { pos: Vec3::ZERO, rot: Quat::IDENTITY, moving: false });
        let mut hit = hit_ex();
        new_batch();
        cast([0.0, 1.0, 0.0], [0.0, -1.0, 0.0], 5.0, &mut hit);
        assert!(!seen_moving(3), "not seen to move yet");
        // Body 3, kept without a motion, moved between two ticks.
        set_body(3, BodyPose { pos: Vec3::X, rot: Quat::IDENTITY, moving: false });
        new_batch();
        cast([0.0, 1.0, 0.0], [0.0, -1.0, 0.0], 5.0, &mut hit);
        assert!(seen_moving(3));
        // A motion of its own: a mover at the first hit.
        set_world(&[floor(0.0).on_body(5)]);
        set_body(5, BodyPose { pos: Vec3::ZERO, rot: Quat::IDENTITY, moving: true });
        new_batch();
        cast([0.0, 1.0, 0.0], [0.0, -1.0, 0.0], 5.0, &mut hit);
        assert!(seen_moving(5));
    }

    /// Whether the rays took body `b` for a moving surface.
    fn seen_moving(b: u32) -> bool {
        STATE.lock().unwrap().movers.contains(&b)
    }

    #[test]
    fn the_games_re_basing_moves_no_body() {
        // A world shift moves every body in Havok's coordinates, the map's
        // too: in libfpv's frame they stay put.
        let _g = fresh();
        world::reset();
        set_world(&[floor(0.0).on_body(3)]);
        set_body(3, BodyPose { pos: Vec3::new(0.0, 0.0, 4.0), rot: Quat::IDENTITY, moving: false });
        let mut hit = hit_ex();
        new_batch();
        cast([0.0, 1.0, 0.0], [0.0, -1.0, 0.0], 5.0, &mut hit);
        let d = Vec3::new(-64.0, 8.0, 32.0);
        world::apply_shift(d);
        set_world(&[plane(Vec3::new(0.0, 8.0, 0.0), Vec3::Y).on_body(3)]);
        set_body(3, BodyPose { pos: Vec3::new(0.0, 0.0, 4.0) + d, rot: Quat::IDENTITY, moving: false });
        new_batch();
        let o = world::to_fpv(Vec3::new(0.0, 9.0, 0.0)).to_array();
        assert_eq!(cast(o, [0.0, -1.0, 0.0], 5.0, &mut hit), 1);
        assert!(!seen_moving(3), "still");
        world::reset();
    }

    #[test]
    fn nothing_is_written_past_libfpvs_struct_size() {
        let _g = fresh();
        set_world(&[floor(0.0).on_body(9)]);
        set_body(9, BodyPose { pos: Vec3::ONE, rot: Quat::IDENTITY, moving: true });
        new_batch();
        // An older libfpv's plain hit: struct_size 4 + 24, nothing after it.
        let mut hit = fpv::fpv_raycast_hit_ex { struct_size: 28, flags: 0xdead, ..Default::default() };
        assert_eq!(cast([0.0, 1.0, 0.0], [0.0, -1.0, 0.0], 5.0, &mut hit), 1);
        assert!((hit.hit.distance - 1.0).abs() < 1e-4);
        assert_eq!(hit.flags, 0xdead, "past struct_size");
        assert_eq!(hit.object_position, [0.0; 3]);
    }

    #[test]
    fn a_hit_struct_too_short_for_anything_gets_nothing_and_a_hidden_origin_misses() {
        let _g = fresh();
        set_world(&[floor(0.0)]);
        let mut hit = fpv::fpv_raycast_hit_ex { struct_size: 4, ..Default::default() };
        hit.hit.distance = 99.0;
        assert_eq!(cast([0.0, 1.0, 0.0], [0.0, -1.0, 0.0], 5.0, &mut hit), 1);
        assert_eq!(hit.hit.distance, 99.0, "only the size, which is libfpv's");
        // From behind a surface seen from the centre: a miss.
        set_world(&[plane(Vec3::new(0.2, 0.0, 0.0), Vec3::X), floor(-1.0)]);
        batch(Vec3::ZERO);
        let mut hit = hit_ex();
        assert_eq!(cast([0.4, 0.0, 0.0], [0.0, -1.0, 0.0], 5.0, &mut hit), 0);
        assert_eq!(cast([-0.4, 0.0, 0.0], [0.0, -1.0, 0.0], 5.0, &mut hit), 1, "the open side");
    }

    #[test]
    fn the_same_centre_again_is_in_the_open_and_hidden_origins_are_logged_five_times() {
        let _g = fresh();
        set_world(&[plane(Vec3::new(0.2, 0.0, 0.0), Vec3::X)]);
        batch(Vec3::ZERO);
        batch(Vec3::ZERO);
        assert_eq!(counts().centre_hidden, 0);
        crate::log::take_lines();
        for i in 0..8 {
            batch(Vec3::ZERO);
            assert!(!guard_allows(Vec3::new(0.3 + 0.01 * i as f32, 0.0, 0.0)));
        }
        assert_eq!(counts().hidden_origins, 8);
        assert_eq!(crate::log::take_lines().iter().filter(|l| l.contains("start behind a surface")).count(), 5);
    }

    #[test]
    fn the_last_positions_of_64_bodies_are_kept() {
        let _g = fresh();
        let mut hit = hit_ex();
        for b in 0..70u32 {
            set_world(&[floor(0.0).on_body(b)]);
            set_body(b, BodyPose { pos: Vec3::new(b as f32, 0.0, 0.0), rot: Quat::IDENTITY, moving: false });
            new_batch();
            cast([0.0, 1.0, 0.0], [0.0, -1.0, 0.0], 5.0, &mut hit);
        }
        let s = STATE.lock().unwrap();
        assert_eq!(s.last.len(), 64);
        assert_eq!(s.last.first().map(|l| l.0), Some(6), "the oldest went first");
    }
}
