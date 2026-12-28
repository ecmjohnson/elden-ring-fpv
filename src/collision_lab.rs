//! How the real libfpv takes the same crashes with the world as triangles,
//! read and loaded as the mod does it (`mesh.rs`), and by the mod's rays for
//! everything (`mesh = 0`): how often the drone stays on a wall, with and
//! without the mod's help (`pinned.rs`), and what else is different.
//! Experiments, run by hand, to look at again after a libfpv update
//! (debug-tools, `bin\` fetched):
//!
//! ```powershell
//! $env:LAB_TRIALS = 30   # crashes per line
//! $env:LAB_ONLY = 'flat' # walls: only this rock or this quad (several can run at once)
//! cargo test --release --features debug-tools --lib -- collision_lab::walls --exact --ignored --nocapture
//! ```
//!
//! libfpv 1.11.0 (2026-12-23):
//! - `walls`, 720 crashes each (three quads, acro and angle, three kinds of
//!   rock): stuck 2.1 % on triangles and 4.0 % on rays, 14 % and 13 %
//!   without `pinned.rs`; through the wall 0 of 1440 on triangles, 1 on rays;
//! - `tunnel`, 10 to 50 m/s: through a surface 0 of 240 on triangles, 2 on
//!   rays;
//! - `obstacles`: an 8 cm post is missed by 1 of 40 flights on triangles, by
//!   8 on rays;
//! - `ledge`: with a low ledge within the props' reach (17 cm) 0 to 5 of 40
//!   drones take off on triangles, nearly all on rays, which mostly don't see
//!   it; from where the mod launches it or R puts it all fly;
//! - `lift`, 80 m at up to 13 m/s: with frames as even as the game's the
//!   plate jumped 0.22 m under the drone in 2 of 8 rides, with
//!   `mesh::uneven` in none: its centre stayed within -0.02 to +0.12 m;
//! - `depth`: the motors come as near the rock on either;
//! - `loading`: 400,000 triangles at once stop a tick for 100 ms, pieces of
//!   2000 for 1 ms, and with 400 of them there a tick takes no longer;
//! - `view`: a frame of libfpv's collision view takes 75 ms in the FPV view,
//!   91 ms with the drone lying on the ground and 28 ms in the chase view
//!   with 147,000 triangles there; 4, 9 and 3 ms as the mod has it (the near
//!   ones, `mesh::drawn`, on a smaller display, `input::overlay_display`), and
//!   up to 13 ms lying on finer rocks.

use std::ffi::{CString, c_char};

use glam::{Quat, Vec3};

use crate::fpv::{self, Api, fpv_frame, fpv_mesh};
use crate::testing::{Mesh, MeshShape, map_body, set_havok, set_mesh, set_world};
use crate::{game, mesh, pinned, rays, world};

type Step = unsafe extern "C" fn(f32) -> fpv::fpv_result;

/// `v` (x, y, z a corner, three corners a triangle) for libfpv.
fn triangles(v: &[f32]) -> fpv_mesh {
    fpv_mesh { positions: v.as_ptr(), vertex_count: v.len() as u32 / 3, vertex_stride: 0, indices: std::ptr::null(), triangle_count: v.len() as u32 / 9, materials: std::ptr::null(), material: 0 }
}

pub(crate) struct Lab {
    pub(crate) api: Api,
    step: Step,
    /// The game's mesh, for the mod's own way.
    game: Option<MeshShape>,
    load: unsafe extern "C" fn(*const fpv_mesh, u32) -> fpv::fpv_result,
    clear: unsafe extern "C" fn() -> fpv::fpv_result,
    _strings: Vec<CString>,
    pub(crate) drone: *mut fpv::fpv_drone,
    pub(crate) frame: Box<fpv_frame>,
    pin: pinned::Pin,
    now: f64,
    /// libfpv is told of frames as even as the game's.
    even: bool,
}

/// Where libfpv has the world from.
#[derive(Clone, Copy, Debug, PartialEq)]
enum World {
    /// The mod's rays for everything (`mesh = 0`).
    Rays,
    /// All of it loaded once, no rays.
    Loaded,
    /// The mod's own way (`mesh.rs`): read from the game's memory, in
    /// pieces around the drone; rays for the rest.
    Mod,
}

/// How a run answers the world.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Setup {
    name: &'static str,
    world: World,
    ray_guard: bool,
    unpin: bool,
}

/// A repeatable random number, -1 to 1.
fn noise(seed: u32) -> f32 {
    let mut x = seed.wrapping_mul(0x9E37_79B9) ^ 0x5bd1_e995;
    x ^= x >> 15;
    x = x.wrapping_mul(0x85eb_ca6b);
    x ^= x >> 13;
    x = x.wrapping_mul(0xc2b2_ae35);
    x ^= x >> 16;
    x as f32 / u32::MAX as f32 * 2.0 - 1.0
}

/// A rock wall facing -Z around z 0, 60 m wide and high, bumps of `rough` m
/// on a `cell` m grid, and the floor at y 0.
fn wall(cell: f32, rough: f32) -> Vec<[Vec3; 3]> {
    let n = (60.0 / cell) as i32;
    let at = |i: i32, j: i32| {
        let id = |i: i32, j: i32, k: u32| (i as u32).wrapping_mul(7919).wrapping_add((j as u32).wrapping_mul(104_729)).wrapping_add(k);
        Vec3::new(
            i as f32 * cell - 30.0 + noise(id(i, j, 1)) * cell * 0.3,
            j as f32 * cell - 0.5 + noise(id(i, j, 2)) * cell * 0.3,
            noise(id(i, j, 3)) * rough,
        )
    };
    let mut t = Vec::new();
    for i in 0..n {
        for j in 0..n {
            let (a, b, c, d) = (at(i, j), at(i + 1, j), at(i + 1, j + 1), at(i, j + 1));
            t.push([a, b, c]);
            t.push([a, c, d]);
        }
    }
    for i in -8..8 {
        for j in -8..8 {
            let v = |i: i32, j: i32| Vec3::new(i as f32 * 5.0, 0.0, j as f32 * 5.0);
            t.push([v(i, j), v(i, j + 1), v(i + 1, j + 1)]);
            t.push([v(i, j), v(i + 1, j + 1), v(i + 1, j)]);
        }
    }
    t
}

impl Lab {
    fn new(data: &str) -> Lab {
        Lab::timed(data, 1)
    }

    /// `timing` 0: libfpv's own thread steps the simulation, as in the game.
    fn timed(data: &str, timing: i32) -> Lab {
        use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
        use windows::core::{s, w};
        let dll = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("bin/libfpv-{}/libfpv.dll", fpv::VERSION_STRING));
        let api = fpv::load_from(&dll).unwrap();
        let export = |n| unsafe { GetProcAddress(GetModuleHandleW(w!("libfpv.dll")).unwrap(), n) }.unwrap();
        let strings: Vec<CString> = [data, "lab", "0", "", "lab"].iter().map(|s| CString::new(*s).unwrap()).collect();
        let mut cfg: fpv::fpv_global_config = unsafe { std::mem::zeroed() };
        unsafe { (api.fpv_global_config_defaults)(&mut cfg) };
        cfg.data_dir = strings[0].as_ptr();
        cfg.coords = unsafe { (api.fpv_coords_preset)(1, 1.0) };
        cfg.timing = timing;
        cfg.flags = fpv::FPV_INIT_NO_DEVICE_INPUT | fpv::FPV_INIT_NO_CONFIGURATOR | fpv::FPV_INIT_NO_AUTO_PAUSE;
        (cfg.host_name, cfg.host_build, cfg.host_url, cfg.host_title) = (strings[1].as_ptr(), strings[2].as_ptr(), strings[3].as_ptr(), strings[4].as_ptr());
        assert_eq!(unsafe { (api.fpv_global_init)(&cfg) }, fpv::FPV_OK);
        unsafe {
            Lab {
                step: std::mem::transmute(export(s!("fpv_step"))),
                game: None,
                load: std::mem::transmute(export(s!("fpv_static_surfaces_load"))),
                clear: std::mem::transmute(export(s!("fpv_static_surfaces_clear"))),
                api,
                _strings: strings,
                drone: std::ptr::null_mut(),
                frame: fpv_frame::zeroed(),
                pin: pinned::Pin::default(),
                now: 9.0e7,
                even: false,
            }
        }
    }

    pub(crate) fn world(&mut self, tris: &[[Vec3; 3]], s: Setup) {
        rays::reset();
        rays::GUARD.store(s.ray_guard, std::sync::atomic::Ordering::Relaxed);
        mesh::clear();
        mesh::pump(&self.api);
        self.game = (s.world == World::Mod).then(|| MeshShape::new(tris));
        set_havok(&self.game.iter().map(|m| Some(map_body(m, Vec3::ZERO))).collect::<Vec<_>>());
        set_mesh(Mesh::new(tris.to_vec()));
        unsafe {
            if s.world == World::Loaded {
                (self.api.fpv_world_set_raycast_callback_ex)(None, std::ptr::null_mut());
                let v: Vec<f32> = tris.iter().flatten().flat_map(|v| v.to_array()).collect();
                assert_eq!((self.load)(&triangles(&v), 1), fpv::FPV_OK);
            } else {
                (self.clear)();
                (self.api.fpv_world_set_raycast_callback_ex)(Some(rays::raycast_cb), std::ptr::null_mut());
            }
        }
        self.pin = pinned::Pin::default();
    }

    /// One frame at 60 fps with these sticks (roll, pitch, throttle, yaw).
    pub(crate) fn frame(&mut self, sticks: [f32; 4], arm: bool, angle: bool, unpin: bool) {
        self.frame_of(1.0 / 60.0, sticks, arm, angle, unpin);
    }

    pub(crate) fn frame_of(&mut self, dt: f32, sticks: [f32; 4], arm: bool, angle: bool, unpin: bool) {
        self.now += dt as f64;
        crate::log::set_clock(self.now);
        let mut dt = dt;
        if self.game.is_some() {
            if !self.even {
                dt = mesh::uneven(dt);
            }
            mesh::frame(&self.api, true, self.pos(), Vec3::from_array(self.frame.velocity));
            mesh::pump(&self.api);
        }
        let c = [sticks[0], sticks[1], sticks[2], sticks[3], if arm { 1.0 } else { -1.0 }, if angle { 1.0 } else { -1.0 }, -1.0, -1.0, -1.0, -1.0f32];
        unsafe {
            (self.api.fpv_input_set_channels)(c.as_ptr(), c.len() as u32);
            (self.step)(dt);
            rays::new_batch();
            assert_eq!((self.api.fpv_drone_tick)(self.drone, dt, &mut *self.frame), fpv::FPV_OK);
        }
        let at = self.pos();
        let agl = game::cast_ray(at, -Vec3::Y * 300.0, game::RAY_FILTER_MAP).map(|g| at.y - g.y);
        self.pin.frame(&self.api, self.drone, &self.frame, at, agl, dt, unpin);
    }

    pub(crate) fn pos(&self) -> Vec3 {
        Vec3::from_array(self.frame.position)
    }

    pub(crate) fn create(&mut self, preset: Option<&str>) {
        if !self.drone.is_null() {
            unsafe { (self.api.fpv_drone_delete)(self.drone) };
        }
        let name = preset.map(|p| CString::new(p).unwrap());
        let mut d: fpv::fpv_drone_desc = unsafe { std::mem::zeroed() };
        unsafe { (self.api.fpv_drone_desc_defaults)(&mut d) };
        d.preset = name.as_ref().map_or(std::ptr::null(), |n| n.as_ptr() as *const c_char);
        d.position = [0.0, 0.1, -10.0];
        rays::new_batch();
        assert_eq!(unsafe { (self.api.fpv_drone_create)(&d, &mut self.drone) }, fpv::FPV_OK);
    }

    pub(crate) fn armed(&self) -> bool {
        self.frame.flags & fpv::FPV_DRONE_ARMED != 0
    }

    /// On the floor, away from the wall, armed.
    pub(crate) fn arm(&mut self) -> bool {
        self.put(Vec3::new(0.0, 0.1, -10.0), Quat::IDENTITY);
        for _ in 0..12 {
            for _ in 0..30 {
                self.frame([0.0, 0.0, -1.0, 0.0], false, false, false);
            }
            for _ in 0..30 {
                self.frame([0.0, 0.0, -1.0, 0.0], true, false, false);
            }
            if self.armed() {
                return true;
            }
        }
        false
    }

    pub(crate) fn put(&mut self, at: Vec3, rot: Quat) {
        self.pin.moved();
        if self.game.is_some() {
            mesh::tests::load(&self.api, at);
        }
        rays::new_batch();
        assert_eq!(unsafe { (self.api.fpv_drone_reset)(self.drone, at.to_array().as_ptr(), rot.to_array().as_ptr()) }, fpv::FPV_OK);
    }
}

/// A box from `lo` to `hi`, each face in squares of at most 1 m.
pub(crate) fn boxed(lo: Vec3, hi: Vec3) -> Vec<[Vec3; 3]> {
    let mut t = Vec::new();
    for ax in 0..3 {
        let (u, v) = ((ax + 1) % 3, (ax + 2) % 3);
        let (nu, nv) = (((hi[u] - lo[u]).ceil().max(1.0)) as i32, ((hi[v] - lo[v]).ceil().max(1.0)) as i32);
        for side in [lo[ax], hi[ax]] {
            for i in 0..nu {
                for j in 0..nv {
                    let at = |i: i32, j: i32| {
                        let mut p = Vec3::ZERO;
                        p[ax] = side;
                        p[u] = lo[u] + (hi[u] - lo[u]) * i as f32 / nu as f32;
                        p[v] = lo[v] + (hi[v] - lo[v]) * j as f32 / nv as f32;
                        p
                    };
                    t.push([at(i, j), at(i + 1, j), at(i + 1, j + 1)]);
                    t.push([at(i, j), at(i + 1, j + 1), at(i, j + 1)]);
                }
            }
        }
    }
    t
}

/// The mod with `mesh = 0`: all it did up to 2026-12-21.
const RAYS: Setup = Setup { name: "rays, guard + unpin", world: World::Rays, ray_guard: true, unpin: true };
const BARE: Setup = Setup { name: "rays, nothing", world: World::Rays, ray_guard: false, unpin: false };
/// The mod as it is.
pub(crate) const MOD: Setup = Setup { name: "mod: mesh, guard + unpin", world: World::Mod, ray_guard: true, unpin: true };
const MOD_BARE: Setup = Setup { name: "mod: mesh, no unpin", world: World::Mod, ray_guard: true, unpin: false };
pub(crate) const LOADED: Setup = Setup { name: "loaded once, nothing", world: World::Loaded, ray_guard: false, unpin: false };
const LOADED_UNPIN: Setup = Setup { name: "loaded once, unpin", world: World::Loaded, ray_guard: false, unpin: true };

pub(crate) fn start() -> (Lab, u32) {
    world::reset();
    let data = crate::testing::temp_dir("lab-data");
    if let Ok(tilt) = std::env::var("LAB_UPTILT") {
        // (No simulated radio: it is lost behind walls.)
        std::fs::write(data.join("settings.json"), format!("{{\"version\": 1, \"cameraUptilt\": {tilt}, \"rcLink\": false}}")).unwrap();
    }
    let l = Lab::new(&data.to_string_lossy());
    (l, std::env::var("LAB_TRIALS").ok().and_then(|t| t.parse().ok()).unwrap_or(40))
}

/// Crashes into a rock wall at any attitude, then the throttle cut.
#[test]
#[ignore = "an experiment, run by hand"]
fn walls() {
    let _g = crate::testing::globals();
    let (mut l, trials) = start();
    for (rock, tris) in [("1 m facets", wall(1.0, 0.35)), ("0.3 m facets", wall(0.35, 0.12)), ("flat", wall(2.0, 0.0))] {
        for preset in [None, Some("BetaFPV Air65 II Freestyle"), Some("SkyDart350(3.5\")")] {
            let what = format!("{rock}, {}", preset.unwrap_or("default"));
            if std::env::var("LAB_ONLY").is_ok_and(|o| !what.contains(&o)) {
                continue;
            }
            for angle in [false, true] {
                for s in [RAYS, BARE, MOD, MOD_BARE] {
                    l.world(&tris, s);
                    l.create(preset);
                    if !l.arm() {
                        println!("{rock}, {preset:?}: not armed: {}", l.frame.arming_text());
                        continue;
                    }
                    let (mut stuck, mut through) = (0, 0);
                    for t in 0..trials {
                        let r = |k: u32| noise(t * 31 + k * 977 + 5);
                        let rot = Quat::from_euler(glam::EulerRot::YXZ, r(1) * 3.1, r(2) * 1.5, r(3) * 3.1);
                        l.put(Vec3::new(r(4) * 20.0, 40.0 + r(5) * 4.0, -1.2), rot);
                        l.frame([0.0; 4], true, angle, false);
                        if !l.armed() {
                            l.arm();
                            continue;
                        }
                        let v = Vec3::new(r(7) * 4.0, r(8) * 3.0, 4.0 + 8.0 * (r(6) + 1.0));
                        unsafe { (l.api.fpv_drone_push)(l.drone, v.to_array().as_ptr(), 1) };
                        for _ in 0..45 {
                            l.frame([0.0; 4], true, angle, s.unpin);
                        }
                        let mut from = l.pos();
                        for i in 0..90 {
                            l.frame([0.0, 0.0, -1.0, 0.0], true, angle, s.unpin);
                            if i == 45 {
                                from = l.pos();
                            }
                        }
                        // Stuck: on the wall, and hardly moved in the last
                        // 0.75 s with the throttle cut.
                        let p = l.pos();
                        if p.z > 0.5 && p.y > 1.0 {
                            through += 1;
                        } else if (p - from).length() < 0.3 && p.y > 5.0 && p.z > -0.8 {
                            stuck += 1;
                        }
                    }
                    println!("{rock:12} {:28} {:5} {:26} {stuck:3} stuck {through:3} through, of {trials}", preset.unwrap_or("default"), if angle { "angle" } else { "acro" }, s.name);
                }
            }
        }
    }
    set_world(&[]);
}

/// Flying at a thin post, or just past a corner, at speed.
#[test]
#[ignore = "an experiment, run by hand"]
fn obstacles() {
    let _g = crate::testing::globals();
    let (mut l, trials) = start();
    let floor = || boxed(Vec3::new(-40.0, -1.0, -40.0), Vec3::new(40.0, 0.0, 40.0));
    // Posts 8, 20 and 50 cm wide ahead: the drone's frame hits them, by the
    // geometry, whenever it comes within its arms of them.
    for width in [0.08f32, 0.2, 0.5] {
        let mut tris = floor();
        tris.extend(boxed(Vec3::new(-width / 2.0, 0.0, 0.0), Vec3::new(width / 2.0, 30.0, width)));
        for s in [RAYS, MOD, LOADED] {
            l.world(&tris, s);
            l.create(None);
            assert!(l.arm());
            let mut hit = 0;
            for t in 0..trials {
                let r = |k: u32| noise(t * 53 + k * 977 + 11);
                // Its middle within 8 cm of the post's side: the arms hit it.
                let x = r(1) * (width / 2.0 + 0.08);
                let speed = 14.0 + 11.0 * r(2);
                l.put(Vec3::new(x, 15.0, -2.0 - speed * 0.05), Quat::from_rotation_y(r(3) * 3.1));
                l.frame([0.0, 0.0, -0.3, 0.0], true, true, false);
                unsafe { (l.api.fpv_drone_push)(l.drone, [0.0, 1.0, speed].as_ptr(), 1) };
                let mut touched = false;
                for _ in 0..30 {
                    l.frame([0.0, 0.0, -0.3, 0.0], true, true, false);
                    touched |= l.frame.impact_count > 0;
                }
                hit += touched as u32;
            }
            println!("post {:3.0} cm: {:26} hit {hit} of {trials}", width * 100.0, s.name);
        }
    }
    // Past the corner of a building with 30 cm of free air from the frame's
    // middle to the corner: no contact, by the geometry (the frame reaches
    // 17 cm with its props).
    for (what, gap) in [("30 cm", 0.30f32), ("22 cm", 0.22)] {
        let mut tris = floor();
        tris.extend(boxed(Vec3::new(-10.0, 0.0, 0.0), Vec3::new(-gap, 30.0, 10.0)));
        for s in [RAYS, MOD, LOADED] {
            l.world(&tris, s);
            l.create(None);
            assert!(l.arm());
            let (mut hit, mut off) = (0, 0.0f32);
            for t in 0..trials {
                let r = |k: u32| noise(t * 53 + k * 977 + 11);
                let speed = 8.0 + 5.0 * r(2);
                l.put(Vec3::new(0.0, 15.0, -2.0), Quat::from_rotation_y(r(3) * 3.1));
                l.frame([0.0, 0.0, -0.3, 0.0], true, true, false);
                // Straight past it (drag slows it, nothing pushes it aside).
                unsafe { (l.api.fpv_drone_push)(l.drone, [0.0, 1.0, speed].as_ptr(), 1) };
                let mut touched = false;
                let x0 = l.pos().x;
                for _ in 0..25 {
                    l.frame([0.0, 0.0, -0.3, 0.0], true, true, false);
                    touched |= l.frame.impact_count > 0;
                }
                hit += touched as u32;
                off += (l.pos().x - x0).abs();
            }
            println!("corner {what} away: {:26} false hits {hit} of {trials}, pushed {:.2} m aside on average", s.name, off / trials as f32);
        }
    }
    // Along a bumpy wall, scraping it: what a frame of it costs.
    let tris = wall(1.0, 0.35);
    for s in [RAYS, MOD, LOADED] {
        l.world(&tris, s);
        l.create(None);
        assert!(l.arm());
        l.put(Vec3::new(-15.0, 20.0, -0.6), Quat::IDENTITY);
        l.frame([0.0; 4], true, true, false);
        let t = std::time::Instant::now();
        for i in 0..240 {
            if i % 20 == 0 {
                unsafe { (l.api.fpv_drone_push)(l.drone, [6.0, 0.5, 2.0].as_ptr(), 1) };
            }
            l.frame([0.0; 4], true, true, false);
        }
        println!("scraping a wall: {:26} {:.2} ms a frame", s.name, t.elapsed().as_secs_f32() * 1000.0 / 240.0);
    }
    // How long a mesh takes to load.
    for cell in [1.0f32, 0.35, 0.15] {
        let tris = wall(cell, 0.3);
        let t = std::time::Instant::now();
        l.world(&tris, LOADED);
        println!("mesh of {} triangles: loaded in {:.0} ms", tris.len(), t.elapsed().as_secs_f32() * 1000.0);
    }
    set_world(&[]);
}

/// The distance from `p` to the nearest of `tris`.
fn distance(tris: &[[Vec3; 3]], p: Vec3) -> f32 {
    let mut best = f32::MAX;
    for [a, b, c] in tris {
        let near = a.min(*b).min(*c) - 0.5;
        let far = a.max(*b).max(*c) + 0.5;
        if p.cmplt(near).any() || p.cmpgt(far).any() {
            continue;
        }
        // The closest point by walking the barycentric grid finely enough
        // for a centimetre, then the plane when it falls inside.
        let n = (*b - *a).cross(*c - *a).normalize_or_zero();
        let q = p - n * (p - *a).dot(n);
        let inside = [(a, b), (b, c), (c, a)].iter().all(|(u, v)| (**v - **u).cross(q - **u).dot(n) >= 0.0);
        let d = if inside {
            (p - q).length()
        } else {
            [(a, b), (b, c), (c, a)]
                .iter()
                .map(|(u, v)| {
                    let e = **v - **u;
                    (**u + e * ((p - **u).dot(e) / e.length_squared().max(1e-9)).clamp(0.0, 1.0) - p).length()
                })
                .fold(f32::MAX, f32::min)
        };
        best = best.min(d);
    }
    best
}

/// How near the true surface the drone's middle and motors come in a crash:
/// the frame can't really get closer than its own size.
#[test]
#[ignore = "an experiment, run by hand"]
fn depth() {
    let _g = crate::testing::globals();
    let (mut l, trials) = start();
    let arm = 0.08; // a 5" quad's motor, each way from its middle
    for (rock, tris) in [("1 m facets", wall(1.0, 0.35)), ("0.3 m facets", wall(0.35, 0.12)), ("flat", wall(2.0, 0.0))] {
        for s in [RAYS, MOD, LOADED_UNPIN] {
            l.world(&tris, s);
            l.create(None);
            assert!(l.arm());
            let (mut body, mut motor, mut behind, mut frames) = (Vec::new(), Vec::new(), 0, 0);
            for t in 0..trials {
                let r = |k: u32| noise(t * 31 + k * 977 + 5);
                let rot = Quat::from_euler(glam::EulerRot::YXZ, r(1) * 3.1, r(2) * 1.5, r(3) * 3.1);
                l.put(Vec3::new(r(4) * 20.0, 40.0 + r(5) * 4.0, -1.2), rot);
                l.frame([0.0; 4], true, false, false);
                if !l.armed() {
                    l.arm();
                    continue;
                }
                let v = Vec3::new(r(7) * 4.0, r(8) * 3.0, 4.0 + 8.0 * (r(6) + 1.0));
                unsafe { (l.api.fpv_drone_push)(l.drone, v.to_array().as_ptr(), 1) };
                let (mut b, mut m) = (f32::MAX, f32::MAX);
                for _ in 0..60 {
                    l.frame([0.0; 4], true, false, s.unpin);
                    let (p, q) = (l.pos(), Quat::from_array(l.frame.rotation));
                    if p.z < -1.0 {
                        continue;
                    }
                    frames += 1;
                    b = b.min(distance(&tris, p));
                    for (x, z) in [(1.0, 1.0), (1.0, -1.0), (-1.0, 1.0), (-1.0, -1.0)] {
                        let at = p + q * Vec3::new(x * arm, 0.0, z * arm);
                        m = m.min(distance(&tris, at));
                        // Behind the surface as seen from the open side.
                        if game::cast_ray(Vec3::new(at.x, at.y, -3.0), Vec3::Z * (at.z + 3.0 - 0.003), game::RAY_FILTER_MAP).is_some() {
                            behind += 1;
                        }
                    }
                }
                if b < 1.0 {
                    body.push(b);
                    motor.push(m);
                }
            }
            let mid = |v: &mut Vec<f32>, q: f32| { v.sort_by(f32::total_cmp); v[((v.len() - 1) as f32 * q) as usize] * 100.0 };
            println!(
                "{rock:12} {:26} closest to the rock, cm (median, worst 10 %): middle {:.1} {:.1}, motors {:.1} {:.1}; a motor inside the rock in {:.2} % of its frames",
                s.name, mid(&mut body, 0.5), mid(&mut body, 0.1), mid(&mut motor, 0.5), mid(&mut motor, 0.1), 100.0 * behind as f32 / (frames.max(1) * 4) as f32
            );
        }
    }
    set_world(&[]);
}

/// What a tick waits while the world loads, with libfpv's own thread
/// stepping (as in the game): the whole world at once from a worker thread
/// (`fpv_static_surfaces_load`), or in pieces, each a surface object.
#[test]
#[ignore = "an experiment, run by hand"]
fn loading() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let _g = crate::testing::globals();
    world::reset();
    let mut l = Lab::timed(&crate::testing::temp_dir("lab-loading").to_string_lossy(), 0);
    let (load, create, delete) = (l.load, l.api.fpv_surface_object_create, l.api.fpv_surface_object_delete);
    set_world(&[crate::testing::floor(0.0)]);
    unsafe { (l.api.fpv_world_set_raycast_callback_ex)(Some(rays::raycast_cb), std::ptr::null_mut()) };
    l.create(None);
    // 60 ticks a second for a second or as long as `work` runs: each tick's ms.
    let watch = |l: &mut Lab, work: &(dyn Fn() + Sync)| -> (Vec<f32>, f32, f64) {
        let done = AtomicBool::new(false);
        let mut ms = Vec::new();
        let mut took = 0.0;
        let from = l.frame.sim_time;
        let all = std::time::Instant::now();
        std::thread::scope(|s| {
            let h = s.spawn(|| {
                let t = std::time::Instant::now();
                work();
                done.store(true, Ordering::Relaxed);
                t.elapsed().as_secs_f32() * 1e3
            });
            while !done.load(Ordering::Relaxed) || ms.len() < 60 {
                rays::new_batch();
                let t = std::time::Instant::now();
                unsafe { (l.api.fpv_drone_tick)(l.drone, 1.0 / 60.0, &mut *l.frame) };
                ms.push(t.elapsed().as_secs_f32() * 1e3);
                std::thread::sleep(std::time::Duration::from_micros(14_000));
            }
            took = h.join().unwrap();
        });
        ms.sort_by(f32::total_cmp);
        (ms, took, (l.frame.sim_time - from) / all.elapsed().as_secs_f64())
    };
    let say = |what: String, (ms, took, real): (Vec<f32>, f32, f64)| {
        println!("{what:44} took {took:6.0} ms; a tick: median {:.2} ms, worst {:.1} ms; simulated {:.0} % of real time", ms[ms.len() / 2], ms[ms.len() - 1], real * 100.0);
    };
    for _ in 0..60 {
        unsafe { (l.api.fpv_drone_tick)(l.drone, 1.0 / 60.0, &mut *l.frame) };
        std::thread::sleep(std::time::Duration::from_millis(16));
    }
    say("nothing loading".into(), watch(&mut l, &|| {}));
    for n in [10_000usize, 50_000, 200_000, 400_000] {
        let v: Vec<f32> = wall(0.13, 0.3).iter().take(n).flatten().flat_map(|v| v.to_array()).collect();
        assert_eq!(v.len(), n * 9);
        say(format!("{n} triangles at once, on a worker"), watch(&mut l, &|| assert_eq!(unsafe { load(&triangles(&v), 1) }, fpv::FPV_OK)));
    }
    unsafe { (l.clear)() };
    let v: Vec<f32> = wall(0.09, 0.3).iter().flatten().flat_map(|v| v.to_array()).collect();
    for (count, size) in [(200, 1000usize), (100, 2000), (50, 4000), (400, 2000)] {
        let ids = std::sync::Mutex::new(Vec::new());
        say(
            format!("{count} objects of {size}, one each 4 ms"),
            watch(&mut l, &|| {
                for c in v.chunks_exact(size * 9).take(count) {
                    let mut id = 0;
                    // At its middle, so its bounds are its own.
                    let mid = c.chunks_exact(3).map(|p| Vec3::new(p[0], p[1], p[2])).sum::<Vec3>() / (c.len() / 3) as f32;
                    let local: Vec<f32> = c.chunks_exact(3).flat_map(|p| [p[0] - mid.x, p[1] - mid.y, p[2] - mid.z]).collect();
                    let at = fpv::fpv_transform { position: mid.to_array(), rotation: [0.0, 0.0, 0.0, 1.0], scale: [1.0; 3] };
                    assert_eq!(unsafe { create(&triangles(&local), &at, &mut id) }, fpv::FPV_OK);
                    ids.lock().unwrap().push(id);
                    std::thread::sleep(std::time::Duration::from_millis(4));
                }
            }),
        );
        say(format!("{count} objects of {size} there"), watch(&mut l, &|| {}));
        for id in ids.into_inner().unwrap() {
            unsafe { delete(id) };
        }
    }
    set_world(&[]);
}

/// Whether the drone's middle goes through a surface between two frames, as
/// the mod's tunnel guard looks for it (`flight.rs`): at speed into a thin
/// plate and into rock, at 60 and at 20 frames a second, full throttle
/// against it after the hit.
#[test]
#[ignore = "an experiment, run by hand"]
fn tunnel() {
    let _g = crate::testing::globals();
    let (mut l, trials) = start();
    let mut plate = boxed(Vec3::new(-40.0, -1.0, -40.0), Vec3::new(40.0, 0.0, 40.0));
    plate.extend(boxed(Vec3::new(-30.0, 0.0, 0.0), Vec3::new(30.0, 60.0, 0.02)));
    for (what, tris) in [("2 cm plate", plate), ("1 m facets", wall(1.0, 0.35)), ("0.3 m facets", wall(0.35, 0.12))] {
        for fps in [60.0f32, 20.0] {
            for s in [RAYS, MOD] {
                l.world(&tris, s);
                l.create(None);
                assert!(l.arm());
                let (mut through, mut behind) = (0, 0);
                for t in 0..trials {
                    let r = |k: u32| noise(t * 37 + k * 977 + 3);
                    let speed = 30.0 + 20.0 * r(1);
                    let rot = Quat::from_euler(glam::EulerRot::YXZ, r(2) * 3.1, r(3) * 3.1, r(4) * 3.1);
                    l.put(Vec3::new(r(5) * 15.0, 30.0 + r(6) * 8.0, -1.5 - speed * 0.1), rot);
                    l.frame([0.0; 4], true, false, false);
                    unsafe { (l.api.fpv_drone_push)(l.drone, [r(7) * 4.0, r(8) * 4.0, speed].as_ptr(), 1) };
                    let (mut crossed, mut prev) = (false, l.pos());
                    for _ in 0..(1.5 * fps) as u32 {
                        l.frame_of(1.0 / fps, [0.0, 0.0, 1.0, 0.0], true, false, s.unpin);
                        let p = l.pos();
                        crossed |= (p - prev).length() > 0.002 && game::cast_ray(prev, p - prev, game::RAY_FILTER_MAP).is_some_and(|h| (h - prev).length() < (p - prev).length() - 0.002);
                        prev = p;
                    }
                    through += crossed as u32;
                    behind += (prev.z > 0.5 && prev.y < 59.0) as u32;
                }
                println!("{what:12} {fps:2.0} fps {:26} through a surface in {through} of {trials} flights, behind it at the end in {behind}", s.name);
            }
        }
    }
    set_world(&[]);
}

/// The game's frame (s).
const DT: f32 = 1.0 / 60.0;

/// How far the lift is after `t` s of its ride of `way` m, as Shadow Keep's
/// storehouse lift goes: 80 m in 9.5 s, at up to 13.5 m/s.
fn ridden(t: f32, way: f32) -> f32 {
    let x = (t / 9.5).clamp(0.0, 1.0);
    way * x * x * (3.0 - 2.0 * x)
}

/// Rides on a lift, disarmed on its plate, down and up in turn, with frames
/// as even as the game's and as `mesh::uneven` makes them: libfpv steps on
/// its own thread, the game's frames are 1/60 s to the game, on the clock up
/// to LAB_JITTER ms longer or shorter, and one in 61 LAB_HITCH ms longer.
#[test]
#[ignore = "an experiment, run by hand"]
fn lift() {
    let _g = crate::testing::globals();
    world::reset();
    let mut l = Lab::timed(&crate::testing::temp_dir("lab-lift").to_string_lossy(), 0);
    let env = |n: &str, d: f32| std::env::var(n).ok().and_then(|t| t.parse().ok()).unwrap_or(d);
    let (trials, hitch, jitter) = (env("LAB_TRIALS", 8.0) as u32, env("LAB_HITCH", 0.0) / 1e3, env("LAB_JITTER", 1.0) / 1e3);
    rays::reset();
    mesh::clear();
    mesh::pump(&l.api);
    set_world(&[]);
    let plate = MeshShape::new(&boxed(Vec3::new(-6.7, -1.0, -6.7), Vec3::new(6.7, 0.0, 6.7)));
    let put = |y: f32| set_havok(&[Some(crate::testing::HavokBody { moving: true, ..map_body(&plate, Vec3::Y * y) })]);
    put(0.0);
    l.game = Some(MeshShape::new(&boxed(Vec3::splat(-0.1), Vec3::splat(0.1)))); // (Only so that frames load meshes.)
    set_mesh(Mesh::new(Vec::new()));
    unsafe { (l.api.fpv_world_set_raycast_callback_ex)(Some(rays::raycast_cb), std::ptr::null_mut()) };
    mesh::set_materials(&l.api);
    l.create(None);
    let mut base = 0.0;
    for t in 0..trials * 2 {
        l.even = t < trials;
        let way = if t % 2 == 0 { -80.0 } else { 80.0 };
        l.put(Vec3::new(0.0, base + 0.1, 0.0), Quat::IDENTITY);
        let mut last = std::time::Instant::now();
        let (mut n, mut worst, mut under, mut hops) = (0u32, 0.0f32, 0.0f32, 0u32);
        let mut plate_y;
        let mut trail: Vec<f32> = Vec::new();
        loop {
            n += 1;
            let mut wait = DT + noise(n * 7 + t) * jitter;
            if hitch > 0.0 && n % 61 == 0 {
                wait += hitch;
            }
            while last.elapsed().as_secs_f32() < wait {
                std::hint::spin_loop();
            }
            last = std::time::Instant::now();
            let at = n as f32 * DT - 1.5;
            // (The game's plate goes a millimetre more or less in a frame.)
            plate_y = base + ridden(at, way) + if at > 0.0 && at < 9.5 { noise(n * 11 + t) * 0.001 } else { 0.0 };
            put(plate_y);
            l.frame_of(DT, [0.0, 0.0, -1.0, 0.0], false, false, false);
            let off = l.pos().y - plate_y;
            if at > 0.0 {
                (worst, under) = (worst.max(off), under.min(off));
                hops += l.frame.impact_count;
                trail.push(off);
            }
            if at > 11.0 || off < -3.0 {
                break;
            }
        }
        println!(
            "lift {way:+.0} m, {} frames, jitter {:.1} ms, hitch {:.0} ms: the drone's centre {under:+.2} to {worst:+.2} m over the plate, {hops} impacts, at the end {:+.2} m",
            if l.even { "even" } else { "uneven" },
            jitter * 1e3,
            hitch * 1e3,
            l.pos().y - plate_y
        );
        if std::env::var("LAB_TRAIL").is_ok() {
            println!("  every 0.1 s: {}", trail.iter().step_by(6).map(|o| format!("{o:+.2}")).collect::<Vec<_>>().join(" "));
        }
        base += way;
    }
    set_world(&[]);
}

/// A take-off with a low ledge behind the drone, as at The First Step: 24 cm
/// high, its face leaning over it. How far off must it be for the drone to
/// fly, and does it from where the mod launches it and from where R puts it?
#[test]
#[ignore = "an experiment, run by hand"]
fn ledge() {
    let _g = crate::testing::globals();
    let (mut l, trials) = start();
    let only = std::env::var("LAB_ONLY").unwrap_or_default();
    // The face is `far` behind a drone at z -10, at the props' height (0.12 m).
    let edge = |far: f32, y: f32| -10.0 - far + (y - 0.12) * 0.19;
    let world = |far: f32, top: f32| {
        let mut tris = boxed(Vec3::new(-5.0, -1.0, -15.0), Vec3::new(5.0, 0.0, -5.0));
        let face = |x: f32, y: f32| Vec3::new(x, y, edge(far, y));
        let back = |x: f32| Vec3::new(x, top, -14.0);
        for i in -5..5 {
            let (a, b) = (i as f32, i as f32 + 1.0);
            tris.push([face(a, 0.0), face(b, 0.0), face(b, top)]);
            tris.push([face(a, 0.0), face(b, top), face(a, top)]);
            tris.push([face(a, top), face(b, top), back(b)]);
            tris.push([face(a, top), back(b), back(a)]);
        }
        tris
    };
    let mut fly = |s: Setup, tris: &[[Vec3; 3]], spot: &dyn Fn(f32) -> Vec3, what: String| {
        if !what.contains(&only) {
            return;
        }
        l.world(tris, s);
        l.create(None);
        let (mut flew, mut flipped, mut touched) = (0, 0, 0);
        for t in 0..trials {
            l.put(spot(noise(t * 7 + 1)), Quat::from_rotation_y(noise(t * 7 + 2) * 0.1));
            let mut hit = false;
            for (throttle, arm, frames) in [(-1.0, false, 60), (-1.0, true, 60), (-0.2, true, 120)] {
                for _ in 0..frames {
                    l.frame([0.0, 0.0, throttle, 0.0], arm, true, s.unpin);
                    hit |= arm && l.frame.impact_count > 0;
                }
            }
            flew += (l.pos().y > 2.0) as u32;
            flipped += ((Quat::from_array(l.frame.rotation) * Vec3::Y).y < 0.0) as u32;
            touched += hit as u32;
        }
        println!("{what}: {:26} flew {flew:2}, upside down {flipped:2}, touched something {touched:2}, of {trials}; from {:.2?}", s.name, spot(0.0));
    };
    let up = Vec3::Y * 0.05;
    for far in [0.10f32, 0.12, 0.14, 0.16, 0.18, 0.20, 0.30] {
        for s in [RAYS, MOD, LOADED] {
            fly(s, &world(far, 0.24), &|x| Vec3::new(x, 0.0, -10.0) + up, format!("ledge {:2.0} cm behind", far * 100.0));
        }
    }
    // The character on the ledge, 2 m behind that spot.
    let launch = |x: f32| crate::flight::launch_spot(Vec3::new(x, 0.24, -12.0), Vec3::Z).1 + up;
    for far in [0.10f32, 0.14, 0.16] {
        for s in [RAYS, MOD] {
            fly(s, &world(far, 0.24), &launch, format!("ledge {:2.0} cm, the mod's spot", far * 100.0));
        }
    }
    // R, for a drone that lies in front of the ledge, or on it by the edge.
    let repair = |at: Vec3| crate::flight::repair_spot(at, Some(at.y), at, false);
    for top in [0.12f32, 0.18, 0.24, 0.40] {
        for far in [0.10f32, 0.14, 0.16] {
            for s in [RAYS, MOD] {
                let what = format!("R {:2.0} cm before a {:2.0} cm ledge", far * 100.0, top * 100.0);
                fly(s, &world(far, top), &|x| repair(Vec3::new(x, 0.04, -10.0)), what);
            }
        }
    }
    for on in [0.02f32, 0.06, 0.12] {
        for s in [RAYS, MOD] {
            let at = |x: f32| repair(Vec3::new(x, 0.28, edge(0.16, 0.24) - on));
            fly(s, &world(0.16, 0.24), &at, format!("R on the ledge, {:2.0} cm from its edge", on * 100.0));
        }
    }
    set_world(&[]);
}

/// R for a drone that lies between two walls, 3 cm from one: is it still
/// between them after the repair and a take-off straight up (F05,
/// 2026-12-26: R put it behind one)?
#[test]
#[ignore = "an experiment, run by hand"]
fn gap() {
    let _g = crate::testing::globals();
    let (mut l, trials) = start();
    let only = std::env::var("LAB_ONLY").unwrap_or_default();
    for cm in [20, 30, 40, 50, 70, 90, 110].into_iter().filter(|cm| only.split(' ').any(|o| o.is_empty() || o == cm.to_string())) {
        let w = cm as f32 / 200.0;
        let mut tris = boxed(Vec3::new(-5.0, -1.0, -15.0), Vec3::new(5.0, 0.0, -5.0));
        tris.extend(boxed(Vec3::new(-5.0, 0.0, -10.0 - w - 0.1), Vec3::new(5.0, 6.0, -10.0 - w)));
        tris.extend(boxed(Vec3::new(-5.0, 0.0, -10.0 + w), Vec3::new(5.0, 6.0, -10.0 + w + 0.1)));
        for s in [RAYS, MOD, LOADED] {
            l.world(&tris, s);
            l.create(None);
            let (mut out, mut off, mut spot) = (0, 0.0f32, Vec3::ZERO);
            for t in 0..trials {
                let side = if t % 2 == 0 { 1.0 } else { -1.0 };
                let lies = Vec3::new(noise(t * 7 + 1), 0.06, -10.0 + side * (w - 0.03));
                spot = crate::flight::repair_spot(lies, Some(0.06), lies, false);
                l.put(spot, Quat::from_rotation_y(noise(t * 7 + 2) * 3.0));
                let mut gone = false;
                for (throttle, arm, frames) in [(-1.0, false, 60), (-1.0, true, 60), (-0.2, true, 60)] {
                    for _ in 0..frames {
                        l.frame([0.0, 0.0, throttle, 0.0], arm, true, s.unpin);
                        let p = l.pos();
                        gone |= p.y < 5.5 && ((p.z + 10.0).abs() > w || p.y < -0.05);
                    }
                }
                out += gone as u32;
                off = off.max((spot.z + 10.0).abs());
            }
            println!("a gap of {cm:3} cm: {:26} outside {out:2} of {trials}; the spots {off:.2} m from its middle at most, {:.2} m up", s.name, spot.y);
        }
    }
    set_world(&[]);
}

/// What a frame of libfpv's collision view (F8 > Camera & sound) takes of
/// the game's frame, over rough ground at 2560x1440: with all triangles
/// within 40 m on the whole display, and as the mod has it. A drone lying
/// on the ground, the triangles right at its camera, is the worst.
/// `LAB_VIEW`: xray or solid.
#[test]
#[ignore = "an experiment, run by hand"]
fn view() {
    let _g = crate::testing::globals();
    unsafe { std::env::set_var("LIBFPV_COLLISION_VIEW", std::env::var("LAB_VIEW").as_deref().unwrap_or("xray")) };
    let (mut l, _) = start();
    for cell in [1.0f32, 0.3, 0.2, 0.15] {
        let n = (50.0 / cell) as i32;
        let at = |i: i32, j: i32| {
            let id = (i as u32).wrapping_mul(7919).wrapping_add((j as u32).wrapping_mul(104_729));
            let (x, z) = (i as f32 * cell, j as f32 * cell);
            Vec3::new(x, (x * 0.2).sin() * (z * 0.17).cos() * 4.0 + noise(id) * cell * 0.3, z)
        };
        // In meshes of about 12 m, as the game's map is.
        let mut tiles: std::collections::BTreeMap<(i32, i32), Vec<[Vec3; 3]>> = Default::default();
        let side = (12.0 / cell).ceil() as i32;
        for i in -n..n {
            for j in -n..n {
                let (a, b, c, d) = (at(i, j), at(i + 1, j), at(i + 1, j + 1), at(i, j + 1));
                tiles.entry((i.div_euclid(side), j.div_euclid(side))).or_default().extend([[a, c, b], [a, d, c]]);
            }
        }
        let shapes: Vec<MeshShape> = tiles.values().map(|t| MeshShape::new(t)).collect();
        for (name, v, up) in [("FPV, 6 m up", fpv::FPV_VIEW_FPV, 6.0f32), ("FPV, lying", fpv::FPV_VIEW_FPV, 0.05), ("chase, 6 m up", fpv::FPV_VIEW_CHASE, 6.0)] {
            for told in [false, true] {
                l.world(tiles.values().next().unwrap(), MOD);
                set_havok(&shapes.iter().map(|m| Some(map_body(m, Vec3::ZERO))).collect::<Vec<_>>());
                l.create(None);
                unsafe { (l.api.fpv_set_view)(v) };
                mesh::drawn(0);
                let spot = at(1, 1) + Vec3::Y * up;
                l.put(spot, Quat::IDENTITY);
                let (mut ms, mut vertices) = (Vec::new(), 0);
                for i in 0..if told { 300 } else { 20 } {
                    if up > 1.0 || i == 0 {
                        unsafe { (l.api.fpv_drone_reset)(l.drone, spot.to_array().as_ptr(), Quat::IDENTITY.to_array().as_ptr()) };
                    }
                    l.frame([0.0, 0.0, -1.0, 0.0], false, true, false);
                    let (w, h, scale) = crate::input::overlay_display(2560.0, 1440.0, 1.0, mesh::many_drawn());
                    unsafe { (l.api.fpv_overlay_set_display)(w, h, scale) };
                    let t = std::time::Instant::now();
                    vertices = unsafe { (l.api.fpv_overlay_render)(1.0 / 60.0).as_ref() }.map_or(0, |d| d.total_vertex_count);
                    ms.push(t.elapsed().as_secs_f32() * 1e3);
                    if told {
                        mesh::drawn(vertices);
                    }
                }
                let slow = ms.iter().filter(|m| **m > 20.0).count();
                let mut end = ms.split_off(ms.len() - 15);
                end.sort_by(f32::total_cmp);
                println!(
                    "{cell:4} m facets, {name:13} {}: {:5.1} ms, {vertices:7} vertices, {}; {slow} of {} frames over 20 ms",
                    if told { "as the mod has it" } else { "all within 40 m  " },
                    end[7],
                    mesh::summary().split(" step").next().unwrap(),
                    ms.len() + end.len(),
                );
            }
        }
        mesh::drawn(0);
    }
    unsafe { std::env::remove_var("LIBFPV_COLLISION_VIEW") };
    set_world(&[]);
}
