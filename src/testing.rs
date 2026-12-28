//! Helpers for the unit tests (built only for `cargo test`).
//!
//! - The game is absent: `game.rs`'s singletons read as "not there yet"
//!   unless a test made a [`FakeGame`] (zeroed game objects, linked as the
//!   game links them), and its rays hit the fake world a test sets with
//!   [`set_world`].
//! - libfpv is absent: [`crate::fpv::Api::stub`] has a no-op for every
//!   function; a test swaps in its own to record calls, or takes
//!   [`sim_api`], whose drone is a frame the test moves ([`drone`]).
//! - A few modules keep global state (the world offset, the shared state,
//!   the ray guard, the input-block flags): tests that read or change it
//!   hold [`globals`], so `cargo test` can still run tests in parallel.

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::any::TypeId;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use glam::Vec3;

use crate::fpv::{Api, fpv_drone, fpv_frame, fpv_result};

pub mod faults;

static GLOBALS: Mutex<()> = Mutex::new(());

/// Held by every test that reads or changes the mod's global state.
pub fn globals() -> Globals {
    Globals(GLOBALS.lock().unwrap_or_else(|p| p.into_inner()))
}

/// [`globals`]' lock. Let go, it puts the mod's state back as it is before
/// any flight: a test that ends (or fails) in one leaves nothing of it to
/// the next.
pub struct Globals(#[allow(dead_code)] MutexGuard<'static, ()>);

impl Drop for Globals {
    fn drop(&mut self) {
        use crate::shared::*;
        for flag in [&REQ_TOGGLE_FLIGHT, &REQ_END_FLIGHT, &REQ_NEXT_VIEW, &REQ_PILOT_VIEW, &PILOT_VIEW, &OVERLAY_WANTS_INPUT, &HOLD_INPUT_BLOCK, &FLYING] {
            flag.store(false, std::sync::atomic::Ordering::Relaxed);
        }
        with(|s| (s.fpv_view, s.scene3d) = (false, None));
        crate::world::reset();
        crate::mesh::reset();
    }
}

/// Runs the ignored test `test` (its full name) in a process of its own,
/// with these environment variables: what changes the whole process (the
/// file detours, the DLL's own boot, a real libfpv) leaves the other tests
/// alone. Its output is this test's when it fails.
pub fn alone(test: &str, env: &[(&str, &std::path::Path)]) {
    let mut c = std::process::Command::new(std::env::current_exe().unwrap());
    c.args([test, "--exact", "--ignored", "--nocapture", "--test-threads=1"]);
    c.envs(env.iter().copied());
    let out = c.output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success() && text.contains("1 passed"), "{test}: {}\n{text}", out.status);
}

/// Runs `test` if `file`, one of libfpv's release files, is there; without it
/// that test is skipped (`tools\\fetch_libfpv.ps1` downloads them).
pub fn with_fetched(file: &std::path::Path, test: impl FnOnce()) {
    if file.exists() {
        test();
    } else {
        println!("{} isn't fetched (tools\\fetch_libfpv.ps1): skipped", file.display());
    }
}

/// A plane of the fake world: a point on it and its normal. Rays hit it
/// from either side (Havok's ray test is two-sided). `body` is the Havok
/// body it belongs to (0: the map's), whose pose [`set_body`] gives.
#[derive(Clone, Copy, Debug)]
pub struct Plane {
    pub point: Vec3,
    pub normal: Vec3,
    pub body: u32,
}

pub fn plane(point: Vec3, normal: Vec3) -> Plane {
    Plane { point, normal: normal.normalize(), body: 0 }
}

impl Plane {
    /// The plane as part of body `id`.
    pub fn on_body(self, id: u32) -> Plane {
        Plane { body: id, ..self }
    }
}

/// Flat ground at height `y`.
pub fn floor(y: f32) -> Plane {
    plane(Vec3::new(0.0, y, 0.0), Vec3::Y)
}

thread_local! {
    static WORLD: RefCell<Vec<Plane>> = const { RefCell::new(Vec::new()) };
    static WALK: RefCell<Vec<Plane>> = const { RefCell::new(Vec::new()) };
    static BODIES: RefCell<HashMap<u32, crate::game::BodyPose>> = RefCell::new(HashMap::new());
}

/// The fake world for this test's thread (Havok coordinates). Its bodies'
/// poses go with it.
pub fn set_world(planes: &[Plane]) {
    MESH.with(|m| *m.borrow_mut() = None);
    WORLD.with(|w| *w.borrow_mut() = planes.to_vec());
    set_walk(&[]);
    BODIES.with(|b| b.borrow_mut().clear());
}

/// The coarse collision, which characters stand on, where it isn't the same
/// as the world (empty: it is).
pub fn set_walk(planes: &[Plane]) {
    WALK.with(|w| *w.borrow_mut() = planes.to_vec());
}

/// A world of triangles instead of planes: two-sided for rays, as Havok's
/// meshes are.
pub struct Mesh {
    pub triangles: Vec<[Vec3; 3]>,
    /// The triangles in each 1 m cube.
    cells: HashMap<[i32; 3], Vec<u32>>,
}

impl Mesh {
    pub fn new(triangles: Vec<[Vec3; 3]>) -> Self {
        let mut cells: HashMap<[i32; 3], Vec<u32>> = HashMap::new();
        for (i, t) in triangles.iter().enumerate() {
            Self::over(t[0].min(t[1]).min(t[2]), t[0].max(t[1]).max(t[2]), |c| cells.entry(c).or_default().push(i as u32));
        }
        Mesh { triangles, cells }
    }

    fn over(lo: Vec3, hi: Vec3, mut f: impl FnMut([i32; 3])) {
        let (a, b) = (lo.floor().as_ivec3(), hi.floor().as_ivec3());
        for x in a.x..=b.x {
            for y in a.y..=b.y {
                for z in a.z..=b.z {
                    f([x, y, z]);
                }
            }
        }
    }

    /// The nearest hit along `delta`.
    pub fn ray(&self, o: Vec3, delta: Vec3) -> Option<Vec3> {
        // In pieces of 2 m: the first with a hit ends it.
        let n = (delta.length() / 2.0).ceil().max(1.0) as u32;
        (0..n).find_map(|k| {
            let (a, d) = (o + delta * (k as f32 / n as f32), delta / n as f32);
            let mut best: Option<f32> = None;
            Self::over(a.min(a + d), a.max(a + d), |c| {
                for i in self.cells.get(&c).into_iter().flatten() {
                    let [p, q, r] = self.triangles[*i as usize];
                    let (e1, e2) = (q - p, r - p);
                    let h = d.cross(e2);
                    let det = e1.dot(h);
                    if det.abs() < 1e-12 {
                        continue;
                    }
                    let s = a - p;
                    let u = s.dot(h) / det;
                    let w = s.cross(e1);
                    let v = d.dot(w) / det;
                    let t = e2.dot(w) / det;
                    if u >= 0.0 && v >= 0.0 && u + v <= 1.0 && (0.0..=1.0).contains(&t) && best.is_none_or(|b| t < b) {
                        best = Some(t);
                    }
                }
            });
            best.map(|t| a + d * t)
        })
    }
}

thread_local! {
    static MESH: RefCell<Option<Mesh>> = const { RefCell::new(None) };
    /// How many rays the fake world of this test's thread was asked for.
    pub static RAYS: Cell<u32> = const { Cell::new(0) };
}

/// The fake world of this test's thread is these triangles, until the next
/// [`set_world`].
pub fn set_mesh(m: Mesh) {
    MESH.with(|w| *w.borrow_mut() = Some(m));
}

/// Numbers for the tests that try many cases: the same ones every run, so what
/// fails once fails again (xorshift64*).
pub struct Dice(u64);

impl Dice {
    pub fn new(seed: u64) -> Self {
        Dice(seed.wrapping_add(1).wrapping_mul(0x9e37_79b9_7f4a_7c15))
    }

    pub fn roll(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// One of `0..n`.
    pub fn below(&mut self, n: usize) -> usize {
        (self.roll() >> 33) as usize % n
    }

    /// True once in `n` times.
    pub fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    pub fn span(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * (self.below(1 << 20) as f32 / (1 << 20) as f32)
    }
}

/// A program as large as the game's in memory, with `parts` of it there (each
/// from its page's start on; the rest can't be read). Never freed.
pub fn program(parts: &[(usize, &[u8])]) -> usize {
    use windows::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc};
    let exe = unsafe { VirtualAlloc(None, 0x3c0_0000, MEM_RESERVE, PAGE_EXECUTE_READWRITE) } as usize;
    assert!(exe != 0);
    for (at, bytes) in parts {
        let there = unsafe { VirtualAlloc(Some((exe + at) as *const _), bytes.len(), MEM_COMMIT, PAGE_EXECUTE_READWRITE) };
        assert!(!there.is_null());
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), (exe + at) as *mut u8, bytes.len()) };
    }
    exe
}

/// The pose of body `id` of the fake world (`game::body_pose`).
pub fn set_body(id: u32, pose: crate::game::BodyPose) {
    BODIES.with(|b| b.borrow_mut().insert(id, pose));
}

pub fn body(id: u32) -> Option<crate::game::BodyPose> {
    BODIES.with(|b| b.borrow().get(&id).copied())
}

/// The nearest hit of a ray from `origin` along `delta` (its length is the
/// reach) in the fake world.
pub fn ray(origin: Vec3, delta: Vec3) -> Option<Vec3> {
    ray_body(origin, delta).map(|(p, _)| p)
}

/// The same for the coarse collision.
pub fn walk_ray(origin: Vec3, delta: Vec3) -> Option<Vec3> {
    let walk = WALK.with(|w| w.borrow().clone());
    if walk.is_empty() { ray(origin, delta) } else { first(&walk, origin, delta).map(|(p, _)| p) }
}

/// The same, with the body of the plane it hit. (The game's own is never to be
/// given a number that is none.)
pub fn ray_body(origin: Vec3, delta: Vec3) -> Option<(Vec3, u32)> {
    RAYS.set(RAYS.get() + 1);
    assert!(origin.is_finite() && delta.is_finite(), "a ray from {origin} along {delta}");
    if let Some(hit) = MESH.with(|m| m.borrow().as_ref().map(|m| m.ray(origin, delta))) {
        return hit.map(|p| (p, 0));
    }
    WORLD.with(|w| first(&w.borrow(), origin, delta))
}

fn first(planes: &[Plane], origin: Vec3, delta: Vec3) -> Option<(Vec3, u32)> {
    planes
        .iter()
        .filter_map(|p| {
            let denom = p.normal.dot(delta);
            if denom.abs() < 1e-9 {
                return None;
            }
            let s = p.normal.dot(p.point - origin) / denom;
            (0.0..=1.0).contains(&s).then_some((s, p.body))
        })
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(s, b)| (origin + delta * s, b))
}

/// A mesh shape in the game's memory layout (`shapes.rs`), as the game has
/// it: change its parts to break it. In sections of 60 primitives; two
/// triangles in a row that make a quad are one; every third corner is a
/// vertex shared by the sections, the others the section's own.
pub struct MeshShape {
    pub shape: Box<[u8; 0x50]>,
    pub data: Box<crate::shapes::Data>,
    pub sections: Vec<crate::shapes::Section>,
    pub primitives: Vec<[u8; 4]>,
    pub shared_index: Vec<u16>,
    _packed: Vec<u32>,
    pub shared: Vec<u64>,
}

impl MeshShape {
    pub fn new(tris: &[[Vec3; 3]]) -> Self {
        use crate::shapes::{COMPRESSED_MESH, Data, HkArray, SHAPE_DATA, SHAPE_TYPE, Section};
        let span = |t: &[Vec3]| (t.iter().fold(Vec3::MAX, |a, b| a.min(*b)), t.iter().fold(Vec3::MIN, |a, b| a.max(*b)));
        let part = |v: f32, lo: f32, hi: f32, max: f32| if hi > lo { ((v - lo) / (hi - lo) * max).round() } else { 0.0 };
        let (lo, hi) = span(tris.as_flattened());
        let mut quads: Vec<Vec<Vec3>> = Vec::new();
        for [a, b, c] in tris {
            match quads.last_mut() {
                Some(q) if q.len() == 3 && q[0] == *a && q[2] == *b => q.push(*c),
                _ => quads.push(vec![*a, *b, *c]),
            }
        }
        let bounds = |lo: Vec3, hi: Vec3| [lo.x, lo.y, lo.z, 0.0, hi.x, hi.y, hi.z, 0.0];
        let (mut sections, mut primitives) = (Vec::new(), Vec::new());
        let (mut shared_index, mut packed, mut shared) = (Vec::new(), Vec::new(), Vec::new());
        for part_of in quads.chunks(60) {
            let (slo, shi) = span(&part_of.concat());
            let scale = (shi - slo) / Vec3::new(2047.0, 2047.0, 1023.0);
            let own: usize = part_of.iter().map(|q| q.len() - 1).sum();
            sections.push(Section {
                nodes: [0; 2],
                bounds: bounds(slo, shi),
                codec: [slo.x, slo.y, slo.z, scale.x, scale.y, scale.z],
                first_packed: packed.len() as u32,
                first_shared: shared_index.len() as u32,
                first_primitive: primitives.len() as u32,
                first_run: 0,
                packed: own as u8,
                primitives: part_of.len() as u8,
                rest: [0; 6],
            });
            let (mut p, mut q) = (0u8, own as u8);
            for corners in part_of {
                let mut ids: Vec<u8> = Vec::new();
                for (i, v) in corners.iter().enumerate() {
                    if i == 2 {
                        let f = |ax: usize, max: f64| (((v[ax] - lo[ax]) as f64 / ((hi[ax] - lo[ax]) as f64).max(1e-9)) * max).round() as u64;
                        shared_index.push(shared.len() as u16);
                        shared.push(f(0, 2_097_151.0) | f(1, 2_097_151.0) << 21 | f(2, 4_194_303.0) << 42);
                        ids.push(q);
                        q += 1;
                    } else {
                        let f = |ax: usize, max: f32| part(v[ax], slo[ax], shi[ax], max) as u32;
                        packed.push(f(0, 2047.0) | f(1, 2047.0) << 11 | f(2, 1023.0) << 22);
                        ids.push(p);
                        p += 1;
                    }
                }
                primitives.push([ids[0], ids[1], ids[2], *ids.last().unwrap()]);
            }
        }
        fn array<T>(v: &[T]) -> HkArray {
            HkArray { at: v.as_ptr() as usize, len: v.len() as i32, cap: v.len() as u32 | 0x8000_0000 }
        }
        let data = Box::new(Data {
            head: [0; 6],
            bounds: bounds(lo, hi),
            more: [0; 2],
            sections: array(&sections),
            primitives: array(&primitives),
            shared_index: array(&shared_index),
            packed: array(&packed),
            shared: array(&shared),
        });
        let mut shape = Box::new([0u8; 0x50]);
        shape[SHAPE_TYPE] = COMPRESSED_MESH;
        shape[SHAPE_DATA..].copy_from_slice(&(&*data as *const Data as usize).to_le_bytes());
        MeshShape { shape, data, sections, primitives, shared_index, _packed: packed, shared }
    }

    pub fn address(&self) -> usize {
        self.shape.as_ptr() as usize
    }
}

/// A Havok body of the fake game (`game::bodies`).
#[derive(Clone, Copy)]
pub struct HavokBody {
    pub shape: usize,
    pub layer: u32,
    pub pos: Vec3,
    pub rot: glam::Quat,
    /// It has a motion of its own.
    pub moving: bool,
    /// The handle of the map collision or asset it is (0: nothing's).
    pub floor: u64,
}

/// The layer the fake game's map is on.
pub const MAP_LAYER: u32 = 4;

/// A body of the map's: `m`, at `pos`.
pub fn map_body(m: &MeshShape, pos: Vec3) -> HavokBody {
    HavokBody { shape: m.address(), layer: MAP_LAYER, pos, rot: glam::Quat::IDENTITY, moving: false, floor: 0 }
}

/// A map's own floors stand one after the other, by their numbers.
const OWNER: usize = crate::rooms::HIT_SIZE / 8;
const MAP_FLOORS: usize = 16;

thread_local! {
    /// The game's program for this test's thread, as `game::hknp` reads it
    /// (its address; 0: none, the fake world answers rays and has the bodies).
    pub static GAME_IMAGE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static HAVOK: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
    /// What the bodies belong to: for each a pointer to its CSPhysSysIns, that
    /// (its owner at +0x10), and the owner (its handle at +8).
    static OWNERS: RefCell<Vec<[u64; OWNER]>> = const { RefCell::new(Vec::new()) };
    static FILTER: RefCell<Option<Box<[u128; 0x80]>>> = const { RefCell::new(None) };
}

/// The fake game's Havok bodies for this test's thread, by id (None: a free
/// slot); no body at all: no Havok world. The map's rays hit [`MAP_LAYER`].
pub fn set_havok(bodies: &[Option<HavokBody>]) {
    set_layers((!bodies.is_empty()).then_some(1 << MAP_LAYER));
    let mut mem = vec![0u64; bodies.len() * crate::game::BODY_SIZE / 8];
    for (id, (b, m)) in bodies.iter().zip(mem.chunks_exact_mut(crate::game::BODY_SIZE / 8)).enumerate() {
        let Some(b) = b else {
            m[0x70 / 8] = u64::MAX;
            continue;
        };
        let r = glam::Mat3::from_quat(b.rot);
        let mut t = [0f32; 16];
        for (i, c) in [r.x_axis, r.y_axis, r.z_axis, b.pos].iter().enumerate() {
            t[i * 4..i * 4 + 3].copy_from_slice(&c.to_array());
        }
        for (w, f) in m.iter_mut().zip(t.chunks_exact(2)) {
            *w = f[0].to_bits() as u64 | (f[1].to_bits() as u64) << 32;
        }
        m[0x40 / 8] = b.moving as u64;
        m[0x60 / 8] = b.shape as u64;
        // +0x6c, with a flag over the layer's bits; +0x70.
        m[0x68 / 8] = (b.layer as u64 | 0x0200_0000) << 32;
        m[0x70 / 8] = id as u64;
    }
    let mut owners = vec![[0u64; OWNER]; MAP_FLOORS + bodies.len()];
    for (id, (b, m)) in bodies.iter().zip(mem.chunks_exact_mut(crate::game::BODY_SIZE / 8)).enumerate() {
        let Some(b) = b.filter(|b| b.floor != 0) else { continue };
        let own = b.floor as u32 as usize;
        let o = &mut owners[if own < MAP_FLOORS && is_free(&bodies[..id], b.floor) { own } else { MAP_FLOORS + id }];
        let at = o.as_ptr() as u64;
        // [0]: to the system at [1]; its +0x10 is [3]: to the owner at [5].
        (o[0], o[3], o[6]) = (at + 8, at + 40, b.floor);
        m[0xa0 / 8] = at;
    }
    OWNERS.with(|o| *o.borrow_mut() = owners);
    HAVOK.with(|h| *h.borrow_mut() = mem);
}

/// The place of the map floor `floor` isn't another map's.
fn is_free(before: &[Option<HavokBody>], floor: u64) -> bool {
    !before.iter().flatten().any(|b| b.floor as u32 == floor as u32)
}

pub fn bodies() -> Option<(usize, u32)> {
    HAVOK.with(|h| {
        let h = h.borrow();
        (!h.is_empty()).then(|| (h.as_ptr() as usize, (h.len() * 8 / crate::game::BODY_SIZE) as u32))
    })
}

/// The layers the fake game's collision filter lets the map's rays hit
/// (None: no filter).
pub fn set_layers(layers: Option<u128>) {
    let filter = layers.map(|l| {
        // A bit mask per layer from +0x20, so two in: the rays' own is 0x58.
        let mut f = Box::new([0u128; 0x80]);
        f[crate::shapes::FILTER_LAYERS / 16 + 0x58] = l;
        f
    });
    FILTER.with(|x| *x.borrow_mut() = filter);
}

pub fn collision_filter() -> Option<usize> {
    FILTER.with(|f| f.borrow().as_ref().map(|f| f.as_ptr() as usize))
}

/// A surface object the stub libfpv has: its triangles (in its own frame),
/// their material, where it is, how often it was moved.
#[derive(Clone)]
pub struct Object {
    pub triangles: Vec<[Vec3; 3]>,
    pub material: u8,
    pub at: Vec3,
    pub rot: glam::Quat,
    pub moves: u32,
}

impl Object {
    /// Its triangles where they are.
    pub fn world(&self) -> Vec<[Vec3; 3]> {
        self.triangles.iter().map(|t| t.map(|v| self.at + self.rot * v)).collect()
    }
}

thread_local! {
    static OBJECTS: RefCell<std::collections::BTreeMap<u32, Object>> = const { RefCell::new(std::collections::BTreeMap::new()) };
    static OBJECT_IDS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static NO_OBJECTS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The surface objects libfpv ([`recording_api`]) has now, by id.
pub fn objects() -> std::collections::BTreeMap<u32, Object> {
    OBJECTS.with(|o| o.borrow().clone())
}

/// libfpv refuses new surface objects from now on, or takes them again.
pub fn refuse_objects(refuse: bool) {
    NO_OBJECTS.set(refuse);
}

unsafe extern "C" fn record_object(m: *const crate::fpv::fpv_mesh, t: *const crate::fpv::fpv_transform, id: *mut u32) -> fpv_result {
    if NO_OBJECTS.get() {
        return 1;
    }
    let (m, t) = unsafe { (&*m, &*t) };
    assert_eq!((m.vertex_count, m.vertex_stride, m.indices.is_null()), (m.triangle_count * 3, 0, true));
    let v = unsafe { std::slice::from_raw_parts(m.positions as *const [[f32; 3]; 3], m.triangle_count as usize) };
    let o = Object {
        triangles: v.iter().map(|t| t.map(Vec3::from_array)).collect(),
        material: m.material,
        at: Vec3::from_array(t.position),
        rot: glam::Quat::from_array(t.rotation),
        moves: 0,
    };
    OBJECT_IDS.set(OBJECT_IDS.get() + 1);
    unsafe { *id = OBJECT_IDS.get() };
    OBJECTS.with(|x| x.borrow_mut().insert(OBJECT_IDS.get(), o));
    0
}

unsafe extern "C" fn move_object(id: u32, t: *const crate::fpv::fpv_transform) -> fpv_result {
    let t = unsafe { &*t };
    OBJECTS.with(|x| {
        let mut x = x.borrow_mut();
        let o = x.get_mut(&id).expect("no such object");
        (o.at, o.rot, o.moves) = (Vec3::from_array(t.position), glam::Quat::from_array(t.rotation), o.moves + 1);
    });
    0
}

unsafe extern "C" fn delete_object(id: u32) -> fpv_result {
    OBJECTS.with(|x| x.borrow_mut().remove(&id).expect("no such object"));
    0
}

thread_local! {
    /// The fake game's singletons for this test's thread: type, address.
    static FAKES: RefCell<HashMap<TypeId, usize>> = RefCell::new(HashMap::new());
}

thread_local! {
    /// The fake game's pads' `allow_polling` (in game, menus).
    static PADS: std::cell::UnsafeCell<[Option<bool>; 2]> = const { std::cell::UnsafeCell::new([None, None]) };
}

/// The fake game's pads (None: not there), as `game::pads` gives them.
pub fn set_pads(in_game: Option<bool>, menu: Option<bool>) {
    PADS.with(|p| unsafe { *p.get() = [in_game, menu] });
}

pub fn pads() -> [Option<&'static mut bool>; 2] {
    PADS.with(|p| unsafe { &mut *p.get() }.each_mut().map(|b| b.as_mut()))
}

/// The fake game's object of type `T` (`game::instance` in tests).
pub fn fake<T: 'static>() -> Option<&'static mut T> {
    FAKES.with(|f| f.borrow().get(&TypeId::of::<T>()).map(|a| unsafe { &mut *(*a as *mut T) }))
}

/// Points a game pointer field (OwnedPtr, NonNull, Option of either: one
/// address) at `to`.
pub fn link<P, T>(field: &mut P, to: &mut T) {
    assert_eq!(std::mem::size_of::<P>(), 8, "not a pointer field");
    unsafe { *(field as *mut P as *mut usize) = to as *mut T as usize };
}

/// The game for one test: zeroed game objects (null pointers read as "not
/// there", as in the game's own first frames), made with [`Self::zeroed`],
/// or as singletons with [`Self::singleton`] (what `game::instance` finds
/// on this thread). Dropping it frees them and takes the singletons away.
pub struct FakeGame {
    allocs: Vec<(*mut u8, Layout)>,
}

impl FakeGame {
    pub fn new() -> Self {
        FAKES.with(|f| f.borrow_mut().clear());
        FakeGame { allocs: Vec::new() }
    }

    /// A zeroed `T`, alive as long as the fake game.
    pub fn zeroed<T>(&mut self) -> &'static mut T {
        let layout = Layout::new::<T>();
        let p = unsafe { alloc_zeroed(layout) };
        assert!(!p.is_null());
        self.allocs.push((p, layout));
        unsafe { &mut *(p as *mut T) }
    }

    /// A zeroed `T` that `game::instance::<T>()` finds.
    pub fn singleton<T: 'static>(&mut self) -> &'static mut T {
        let t = self.zeroed::<T>();
        FAKES.with(|f| f.borrow_mut().insert(TypeId::of::<T>(), t as *mut T as usize));
        t
    }

    /// The game without its object of type `T` (`game::instance` finds none).
    pub fn without<T: 'static>(&mut self) {
        FAKES.with(|f| f.borrow_mut().remove(&TypeId::of::<T>()));
    }

    /// The game in a save: the main player (with its physics, fall, ride,
    /// data, action request and control modules, and its game data), the
    /// camera, the HUD option, the debug flags and GameMan. The character
    /// stands at `feet` (Havok) with `hp`; the camera looks along +Z.
    pub fn in_game(feet: Vec3, hp: i32) -> Self {
        use eldenring::cs::*;
        let mut g = FakeGame::new();
        let w = g.singleton::<WorldChrMan>();
        let p = g.zeroed::<PlayerIns>();
        link(&mut w.main_player, p);
        link(&mut p.player_game_data, g.zeroed::<PlayerGameData>());
        let m = g.zeroed::<ChrInsModuleContainer>();
        link(&mut p.chr_ins.modules, m);
        let ph = g.zeroed::<CSChrPhysicsModule>();
        ph.position = crate::game::to_hv(feet);
        ph.gravity_multiplier = 1.0;
        link(&mut m.physics, ph);
        link(&mut m.fall, g.zeroed::<CSChrFallModule>());
        link(&mut m.ride, g.zeroed::<CSChrRideModule>());
        let data = g.zeroed::<CSChrDataModule>();
        data.hp = hp;
        link(&mut m.data, data);
        link(&mut m.action_request, g.zeroed::<CSChrActionRequestModule>());
        link(&mut p.chr_ins.chr_ctrl, g.zeroed::<ChrCtrl>());
        p.chr_ins.chr_flags1c5.set_enable_render(true);
        p.current_block_id = BlockId(-1);
        let cam = g.singleton::<CSCamera>();
        let pc = g.zeroed::<CSPersCam>();
        crate::game::set_cam(pc, Vec3::X, Vec3::Y, Vec3::Z, feet + Vec3::new(0.0, 2.0, -4.0));
        pc.aspect_ratio = 16.0 / 9.0;
        link(&mut cam.pers_cam_1, pc);
        let gdm = g.singleton::<GameDataMan>();
        link(&mut gdm.game_settings, g.zeroed::<GameSettings>());
        g.singleton::<CSFeManImp>();
        g.singleton::<WorldChrManDbgFlags>();
        g.singleton::<GameMan>();
        g
    }
}

impl Drop for FakeGame {
    fn drop(&mut self) {
        FAKES.with(|f| f.borrow_mut().clear());
        for (p, l) in self.allocs.drain(..) {
            unsafe { dealloc(p, l) };
        }
    }
}

unsafe extern "C" fn dl_allocate(_this: *const u8, size: usize, align: usize) -> *const u8 {
    unsafe { alloc_zeroed(Layout::from_size_align(size.max(1), align.max(1)).unwrap()) }
}

unsafe extern "C" fn dl_deallocate(_this: *const u8, _p: *const u8) {}

/// A DLAllocator for the game's containers (DLMap, DLVector) in a fake
/// game: its vtable has `allocate_aligned` (slot 10) and `deallocate`
/// (slot 13), on Rust's heap; nothing is freed. Its other slots are null:
/// a call to one crashes the test.
pub fn dl_allocator() -> &'static eldenring::dlkr::DLAllocator {
    static ALLOCATOR: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let a = *ALLOCATOR.get_or_init(|| {
        let mut vtable = [0usize; 26];
        vtable[10] = dl_allocate as *const () as usize;
        vtable[13] = dl_deallocate as *const () as usize;
        let vtable: &'static [usize; 26] = Box::leak(Box::new(vtable));
        Box::leak(Box::new(vtable.as_ptr() as usize)) as *const usize as usize
    });
    unsafe { &*(a as *const eldenring::dlkr::DLAllocator) }
}

impl FakeGame {
    /// The maps whose geometry is loaded (CSWorldGeomMan's blocks).
    pub fn set_loaded(&mut self, blocks: &[eldenring::cs::BlockId]) {
        use eldenring::cs::{CSWorldGeomMan, CSWorldGeomManBlockData};
        let man = match fake::<CSWorldGeomMan>() {
            Some(m) => m,
            None => self.singleton::<CSWorldGeomMan>(),
        };
        let mut map = eldenring::DLMap::new_in(dl_allocator());
        for b in blocks {
            let data = self.zeroed::<CSWorldGeomManBlockData>();
            map.insert(*b, unsafe { std::mem::transmute::<&mut CSWorldGeomManBlockData, fromsoftware_shared::OwnedPtr<CSWorldGeomManBlockData>>(data) });
        }
        // The zeroed map before it is not a map: written over, never dropped.
        unsafe { std::ptr::write(&mut man.blocks, map) };
    }

    /// These event flags set (lit graces...), all others clear
    /// (CSEventFlagMan: a flag block per thousand, found through a DLMap of
    /// descriptors; mode 2 points at the block).
    pub fn set_lit(&mut self, flags: &[u32]) {
        use eldenring::cs::{CSEventFlagMan, FlagBlock, FlagBlockDescriptor};
        let man = match fake::<CSEventFlagMan>() {
            Some(m) => m,
            None => self.singleton::<CSEventFlagMan>(),
        };
        let mut map = eldenring::DLMap::new_in(dl_allocator());
        for f in flags {
            let group = f / 1000;
            if map.find(&group).is_none() {
                let block = self.zeroed::<FlagBlock>();
                // location_mode 2, then the block's address.
                let d: FlagBlockDescriptor = unsafe { std::mem::transmute([2u64, block as *mut FlagBlock as u64]) };
                map.insert(group, d);
            }
        }
        for f in flags {
            let d: &FlagBlockDescriptor = map.find(&(f / 1000)).unwrap();
            let block = unsafe { &mut *((d as *const FlagBlockDescriptor as *const u64).add(1).read() as *mut FlagBlock) };
            block.set((*f).into(), true);
        }
        unsafe { std::ptr::write(&mut man.virtual_memory_flag.flag_block_descriptors, map) };
    }

    /// The rows of the game's param `P` (SoloParamRepository), zeroed for
    /// the test to fill in, with these ids (ascending, as the game's lookup
    /// table is). The param file is laid out as the game has it in memory:
    /// its metadata 16 bytes before it, the header (its struct name by
    /// offset, 32-bit row descriptors), the descriptors, the struct name,
    /// the lookup table (id, row index) and the rows.
    pub fn set_param<P: eldenring::cs::SoloParam>(&mut self, ids: &[u32]) -> Vec<&'static mut P::StructType>
    where
        P::StructType: 'static,
    {
        use eldenring::cs::{ParamResCap, SoloParamRepository};
        use eldenring::fd4::{FD4ParamResCap, ParamFile};
        use eldenring::param::ParamDef;
        assert!(ids.windows(2).all(|w| w[0] < w[1]), "row ids must ascend");
        assert_eq!(std::mem::size_of::<ParamFile>(), 0x30);
        let n = ids.len();
        let struct_name = <P::StructType as ParamDef>::NAME;
        let name_at = 0x30 + 12 * n;
        let after_name = name_at + struct_name.len() + 1;
        let lookup_at = after_name.next_multiple_of(16);
        let row_size = std::mem::size_of::<P::StructType>();
        let rows_at = (lookup_at + 8 * n).next_multiple_of(std::mem::align_of::<P::StructType>().max(16));
        let layout = Layout::from_size_align(16 + rows_at + row_size * n, 16).unwrap();
        let base = unsafe { alloc_zeroed(layout) };
        assert!(!base.is_null());
        self.allocs.push((base, layout));
        let file = unsafe { base.add(16) };
        let put = |at: usize, v: u32| unsafe { (file.add(at) as *mut u32).write_unaligned(v) };
        // ParamFileMetadata at -0x10: the end of the name, the row count.
        unsafe { (base as *mut u32).write(after_name as u32) };
        unsafe { (base.add(4) as *mut u32).write(n as u32) };
        // The header: row count at 0xA, the name's offset at 0x10, format
        // flags at 0x2D (0x80: the name by offset; 32-bit offsets).
        unsafe { (file.add(0xA) as *mut u16).write_unaligned(n as u16) };
        put(0x10, name_at as u32);
        unsafe { *file.add(0x2D) = 0x80 };
        for (i, id) in ids.iter().enumerate() {
            put(0x30 + 12 * i, *id);
            put(0x30 + 12 * i + 4, (rows_at + row_size * i) as u32);
            put(0x30 + 12 * i + 8, name_at as u32);
            put(lookup_at + 8 * i, *id);
            put(lookup_at + 8 * i + 4, i as u32);
        }
        unsafe { std::ptr::copy_nonoverlapping(struct_name.as_ptr(), file.add(name_at), struct_name.len()) };
        let fd = self.zeroed::<FD4ParamResCap>();
        link(&mut fd.data, unsafe { &mut *(file as *mut ParamFile) });
        let rc = self.zeroed::<ParamResCap>();
        // The param's name, which debug builds of fromsoftware-rs check.
        let name = eldenring::dltx::DLString::from_str(P::NAME, dl_allocator()).unwrap();
        unsafe { std::ptr::write(&mut rc.res_cap.name.inner, name) };
        link(&mut rc.param_res_cap, fd);
        let repo = match fake::<SoloParamRepository>() {
            Some(r) => r,
            None => self.singleton::<SoloParamRepository>(),
        };
        // SoloParamHolder: the count, then its res caps from offset 8.
        let holder = &mut repo.solo_param_holders[P::INDEX as usize];
        holder.res_cap_count = 1;
        unsafe { *((holder as *mut _ as *mut u8).add(8) as *mut usize) = rc as *mut ParamResCap as usize };
        (0..n).map(|i| unsafe { &mut *(file.add(rows_at + row_size * i) as *mut P::StructType) }).collect()
    }

    /// The game's loaded MSBs (MsbRepository): a file cap per map, named
    /// as the game names them ("m60_42_36_00"), with the address of the
    /// MSB's bytes at +0x78 (0: none). One bucket per cap.
    pub fn set_msbs(&mut self, msbs: &[(&str, usize)]) {
        use eldenring::cs::{MsbFileCap, MsbRepository};
        let repo = match fake::<MsbRepository>() {
            Some(r) => r,
            None => self.singleton::<MsbRepository>(),
        };
        let layout = Layout::from_size_align(8 * msbs.len().max(1), 8).unwrap();
        let buckets = unsafe { alloc_zeroed(layout) } as *mut usize;
        self.allocs.push((buckets as *mut u8, layout));
        for (i, (name, base)) in msbs.iter().enumerate() {
            // The cap, with room for the game's fields past it up to 0x100.
            let layout = Layout::from_size_align(std::mem::size_of::<MsbFileCap>().max(0x100), 16).unwrap();
            let cap = unsafe { alloc_zeroed(layout) };
            self.allocs.push((cap, layout));
            let c = unsafe { &mut *(cap as *mut MsbFileCap) };
            let name = eldenring::dltx::DLString::from_str(name, dl_allocator()).unwrap();
            unsafe { std::ptr::write(&mut c.file_cap.res_cap.name.inner, name) };
            unsafe { *(cap.add(0x78) as *mut usize) = *base };
            unsafe { *buckets.add(i) = cap as usize };
        }
        repo.res_cap_holder.bucket_count = msbs.len() as u32;
        unsafe { *(&mut repo.res_cap_holder.buckets as *mut _ as *mut usize) = buckets as usize };
    }

    /// The collision the character stands on (the game's handle at ChrIns
    /// + 0x2C8: the map in the high 32 bits).
    pub fn set_hit(&mut self, hit: u64) {
        let p = crate::game::main_player().expect("no player");
        unsafe { *((&mut p.chr_ins as *mut _ as *mut u8).add(0x2C8) as *mut u64) = hit };
    }
}

/// An empty folder for one test (the mod's folder next to the DLL), in this
/// process's own under `elden-ring-fpv-tests` in the temporary folder. The
/// first call clears those of runs more than an hour ago.
pub fn temp_dir(test: &str) -> std::path::PathBuf {
    static CLEARED: std::sync::Once = std::sync::Once::new();
    let all = std::env::temp_dir().join("elden-ring-fpv-tests");
    CLEARED.call_once(|| clear_older(&all, std::time::Duration::from_secs(3600)));
    let d = all.join(std::process::id().to_string()).join(test);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Deletes the folders in `all` that nothing was made in for `age`.
fn clear_older(all: &std::path::Path, age: std::time::Duration) {
    for d in std::fs::read_dir(all).into_iter().flatten().flatten() {
        let old = d.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|e| e >= age));
        if old {
            let _ = std::fs::remove_dir_all(d.path());
        }
    }
}

/// A drone frame at rest: zeroed, upright, at `position` (libfpv's frame).
pub fn frame_at(position: Vec3) -> Box<fpv_frame> {
    let mut f = fpv_frame::zeroed();
    f.position = position.to_array();
    f.rotation = [0.0, 0.0, 0.0, 1.0];
    f
}

thread_local! {
    static PUSHES: RefCell<Vec<Vec3>> = const { RefCell::new(Vec::new()) };
    static DAMAGE: RefCell<Vec<(i32, f32)>> = const { RefCell::new(Vec::new()) };
    static VIEWS: RefCell<Vec<i32>> = const { RefCell::new(Vec::new()) };
    static LISTENERS: RefCell<Vec<Option<([f32; 3], [f32; 4])>>> = const { RefCell::new(Vec::new()) };
    static BLASTS: RefCell<Vec<(Vec3, f32)>> = const { RefCell::new(Vec::new()) };
    static WINDS: RefCell<Vec<Vec<Vec3>>> = const { RefCell::new(Vec::new()) };
    static GPS_HOME: RefCell<Vec<Option<Vec3>>> = const { RefCell::new(Vec::new()) };
    /// F8 > Fly > Pilot as the stub libfpv answers it: (features, stand-in
    /// distance, return distance). By default the stand-in from the start
    /// (distances 0), as the tests written before the distances expect.
    static PILOT: std::cell::Cell<(u32, f32, f32)> =
        const { std::cell::Cell::new((crate::fpv::FPV_PILOT_STAND_IN | crate::fpv::FPV_PILOT_POSE, 0.0, 0.0)) };
}

/// F8 > Fly > Pilot for the stub libfpv: the features on and the stand-in's
/// distances.
pub fn set_pilot(features: u32, distance: f32, back: f32) {
    PILOT.with(|p| p.set((features, distance, back)));
}

unsafe extern "C" fn stub_pilot_config(c: *mut crate::fpv::fpv_pilot_config) -> fpv_result {
    let (features, d, back) = PILOT.with(|p| p.get());
    unsafe {
        (*c).features = features;
        (*c).stand_in_distance = d;
        (*c).stand_in_return_distance = back;
    }
    0
}

unsafe extern "C" fn record_blast(p: *const f32, radius: f32) -> fpv_result {
    let v = unsafe { Vec3::new(*p, *p.add(1), *p.add(2)) };
    BLASTS.with(|b| b.borrow_mut().push((v, radius)));
    0
}

unsafe extern "C" fn record_gps_home(p: *const f32) -> fpv_result {
    let v = (!p.is_null()).then(|| unsafe { Vec3::new(*p, *p.add(1), *p.add(2)) });
    GPS_HOME.with(|b| b.borrow_mut().push(v));
    0
}

unsafe extern "C" fn record_winds(s: *const crate::fpv::fpv_wind_source, n: u32) -> fpv_result {
    let v = (0..n as usize).map(|i| Vec3::from_array(unsafe { (*s.add(i)).position })).collect();
    WINDS.with(|w| w.borrow_mut().push(v));
    0
}

/// The `fpv_wind_set_sources` calls since the last call: the sources'
/// positions.
pub fn winds() -> Vec<Vec<Vec3>> {
    WINDS.with(|p| std::mem::take(&mut *p.borrow_mut()))
}

/// The `fpv_wind_add_blast` calls since the last call: (position, radius).
pub fn blasts() -> Vec<(Vec3, f32)> {
    BLASTS.with(|p| std::mem::take(&mut *p.borrow_mut()))
}

/// The `fpv_gps_set_home` calls since the last call (None: Betaflight's).
pub fn gps_homes() -> Vec<Option<Vec3>> {
    GPS_HOME.with(|p| std::mem::take(&mut *p.borrow_mut()))
}

unsafe extern "C" fn record_view(view: crate::fpv::fpv_view) {
    VIEWS.with(|v| v.borrow_mut().push(view));
}

unsafe extern "C" fn record_listener(p: *const f32, r: *const f32) {
    let l = (!p.is_null() && !r.is_null()).then(|| unsafe { (*(p as *const [f32; 3]), *(r as *const [f32; 4])) });
    LISTENERS.with(|v| v.borrow_mut().push(l));
}

unsafe extern "C" fn record_push(_d: *mut fpv_drone, v: *const f32, _replace: std::ffi::c_int) -> fpv_result {
    let v = unsafe { Vec3::new(*v, *v.add(1), *v.add(2)) };
    PUSHES.with(|p| p.borrow_mut().push(v));
    0
}

unsafe extern "C" fn record_damage(_d: *mut fpv_drone, motor: i32, amount: f32) -> fpv_result {
    DAMAGE.with(|p| p.borrow_mut().push((motor, amount)));
    0
}

/// The stub libfpv, recording `fpv_drone_push` and
/// `fpv_drone_damage_props` calls for [`pushes`] and [`damage`].
pub fn recording_api() -> Api {
    PUSHES.with(|p| p.borrow_mut().clear());
    DAMAGE.with(|p| p.borrow_mut().clear());
    VIEWS.with(|p| p.borrow_mut().clear());
    LISTENERS.with(|p| p.borrow_mut().clear());
    BLASTS.with(|p| p.borrow_mut().clear());
    WINDS.with(|p| p.borrow_mut().clear());
    GPS_HOME.with(|p| p.borrow_mut().clear());
    OBJECTS.with(|p| p.borrow_mut().clear());
    refuse_objects(false);
    set_pilot(crate::fpv::FPV_PILOT_STAND_IN | crate::fpv::FPV_PILOT_POSE, 0.0, 0.0);
    let mut api = Api::stub();
    api.fpv_pilot_get_config = stub_pilot_config;
    api.fpv_wind_add_blast = record_blast;
    api.fpv_wind_set_sources = record_winds;
    api.fpv_gps_set_home = record_gps_home;
    api.fpv_surface_object_create = record_object;
    api.fpv_surface_object_move = move_object;
    api.fpv_surface_object_delete = delete_object;
    api.fpv_drone_push = record_push;
    api.fpv_drone_damage_props = record_damage;
    api.fpv_set_view = record_view;
    api.fpv_audio_set_listener = record_listener;
    api
}

/// The `fpv_set_view` calls since the last call.
pub fn views() -> Vec<i32> {
    VIEWS.with(|p| std::mem::take(&mut *p.borrow_mut()))
}

/// The `fpv_audio_set_listener` calls since the last call: (position,
/// rotation), None for a cleared listener.
pub fn listeners() -> Vec<Option<([f32; 3], [f32; 4])>> {
    LISTENERS.with(|p| std::mem::take(&mut *p.borrow_mut()))
}

/// The velocity pushes since the last call (and clears them).
pub fn pushes() -> Vec<Vec3> {
    PUSHES.with(|p| std::mem::take(&mut *p.borrow_mut()))
}

/// The prop damage calls since the last call: (motor, amount).
pub fn damage() -> Vec<(i32, f32)> {
    DAMAGE.with(|p| std::mem::take(&mut *p.borrow_mut()))
}

thread_local! {
    /// The fake drone's frame: what its next tick reports (`sim_api`).
    static DRONE: RefCell<Box<fpv_frame>> = RefCell::new(frame_at(Vec3::ZERO));
}

/// Changes the fake drone (`sim_api`): its next ticks report this frame,
/// moved by its velocity.
pub fn drone<R>(f: impl FnOnce(&mut fpv_frame) -> R) -> R {
    DRONE.with(|d| f(&mut d.borrow_mut()))
}

unsafe extern "C" fn sim_create(desc: *const crate::fpv::fpv_drone_desc, out: *mut *mut fpv_drone) -> fpv_result {
    let desc = unsafe { &*desc };
    drone(|f| {
        // At rest on its frame, a little over the ground it was put on.
        *f = *frame_at(Vec3::from_array(desc.position) + Vec3::Y * 0.05);
        f.rotation = desc.rotation;
    });
    unsafe { *out = std::ptr::NonNull::<fpv_drone>::dangling().as_ptr() };
    0
}

unsafe extern "C" fn sim_tick(_d: *mut fpv_drone, dt: f32, out: *mut fpv_frame) -> fpv_result {
    // A replay's frame instead, the live drone held.
    let played = replay(|r| {
        let Some(f) = &mut r.frame else { return false };
        if !r.paused {
            f.sim_time += dt as f64;
            for i in 0..3 {
                f.position[i] += f.velocity[i] * dt;
            }
        }
        f.flags |= crate::fpv::FPV_DRONE_REPLAY;
        if f.camera_kind != crate::fpv::FPV_CAMERA_FREE {
            f.camera.position = f.position;
        }
        unsafe { *out = **f };
        true
    });
    if played {
        return 0;
    }
    drone(|f| {
        if replay(|r| r.sim_paused) {
            unsafe { *out = *f };
            return;
        }
        f.sim_time += dt as f64;
        for i in 0..3 {
            f.position[i] += f.velocity[i] * dt;
        }
        // The FPV camera rides on the drone.
        f.camera.position = f.position;
        unsafe { *out = *f };
    });
    0
}

unsafe extern "C" fn sim_reset(_d: *mut fpv_drone, position: *const f32, rotation: *const f32) -> fpv_result {
    drone(|f| unsafe {
        f.position = *(position as *const [f32; 3]);
        f.rotation = *(rotation as *const [f32; 4]);
        f.velocity = [0.0; 3];
    });
    0
}

/// F8 > Replay as the fake libfpv has it ([`replay`]).
#[derive(Default)]
pub struct Replay {
    /// The recording's frame now: what a tick reports while it plays, moved
    /// by its velocity.
    pub frame: Option<Box<fpv_frame>>,
    pub place: Option<crate::replay::Place>,
    pub paused: bool,
    /// The live drone's simulation: held by the mod (or the player).
    pub sim_paused: bool,
    /// What the mod gave the recorder: the place at the last frame, and the
    /// level.
    pub recorded: Option<crate::replay::Place>,
    pub level: String,
    /// How often the mod stopped a replay.
    pub stops: u32,
}

thread_local! {
    static REPLAY: RefCell<Replay> = RefCell::default();
}

/// Looks at or changes the fake libfpv's replay.
pub fn replay<R>(f: impl FnOnce(&mut Replay) -> R) -> R {
    REPLAY.with(|r| f(&mut r.borrow_mut()))
}

unsafe extern "C" fn sim_set_paused(on: std::ffi::c_int) {
    replay(|r| r.sim_paused = on != 0);
}

unsafe extern "C" fn sim_is_paused() -> std::ffi::c_int {
    replay(|r| r.sim_paused as _)
}

unsafe extern "C" fn sim_replay_state(s: *mut crate::fpv::fpv_replay_state) -> fpv_result {
    replay(|r| unsafe { ((*s).playing, (*s).paused, (*s).duration) = (r.frame.is_some() as i32, r.paused as i32, 60.0) });
    0
}

unsafe extern "C" fn sim_replay_pause(on: std::ffi::c_int) {
    replay(|r| r.paused = on != 0);
}

unsafe extern "C" fn sim_replay_stop() {
    replay(|r| {
        (r.frame, r.paused) = (None, false);
        r.stops += 1;
    });
}

unsafe extern "C" fn sim_replay_data(_r: *mut std::ffi::c_void, _t: f64, _tag: u32, to: *mut std::ffi::c_void, size: u32) -> u32 {
    let Some(p) = replay(|r| r.place) else { return 0 };
    assert_eq!(size as usize, size_of_val(&p));
    unsafe { *(to as *mut crate::replay::Place) = p };
    size
}

unsafe extern "C" fn sim_record_data(_tag: u32, data: *const std::ffi::c_void, size: u32) -> fpv_result {
    let p = unsafe { *(data as *const crate::replay::Place) };
    assert_eq!(size as usize, size_of_val(&p));
    replay(|r| r.recorded = Some(p));
    0
}

unsafe extern "C" fn sim_record_level(level: *const std::ffi::c_char) {
    replay(|r| r.level = crate::fpv::cstr(level));
}

thread_local! {
    /// Presses of the mod's controls and overlay actions not read yet.
    static PRESSED: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
    static ACTIONS: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
}

/// A press of the mod's control `id` (R: repair), read at the next frame.
pub fn press(id: u32) {
    PRESSED.with(|p| p.borrow_mut().push(id));
}

/// The overlay's action `id` (its F9 button), read at the next frame.
pub fn overlay_action(id: u32) {
    ACTIONS.with(|a| a.borrow_mut().push(id));
}

unsafe extern "C" fn sim_control_poll(id: u32, presses: *mut u32) -> std::ffi::c_int {
    let n = PRESSED.with(|p| {
        let mut p = p.borrow_mut();
        let n = p.iter().filter(|x| **x == id).count();
        p.retain(|x| *x != id);
        n
    });
    unsafe { *presses = n as u32 };
    0
}

unsafe extern "C" fn sim_poll_action() -> u32 {
    ACTIONS.with(|a| a.borrow_mut().pop().unwrap_or(0))
}

/// The recording libfpv ([`recording_api`]) with a drone: created where
/// the mod asks, then wherever the test puts it ([`drone`]); and the
/// presses of [`press`] and [`overlay_action`].
pub fn sim_api() -> &'static Api {
    sim_api_with(|_| {})
}

/// [`sim_api`] with some of its functions changed by `f` (a libfpv that
/// fails, or answers late).
pub fn sim_api_with(f: impl FnOnce(&mut Api)) -> &'static Api {
    PRESSED.with(|p| p.borrow_mut().clear());
    ACTIONS.with(|a| a.borrow_mut().clear());
    replay(|r| *r = Replay::default());
    let mut api = recording_api();
    api.fpv_set_paused = sim_set_paused;
    api.fpv_is_paused = sim_is_paused;
    api.fpv_replay_get_state = sim_replay_state;
    api.fpv_replay_set_paused = sim_replay_pause;
    api.fpv_replay_stop = sim_replay_stop;
    api.fpv_replay_host_data = sim_replay_data;
    api.fpv_record_host_data = sim_record_data;
    api.fpv_record_set_level = sim_record_level;
    api.fpv_drone_create = sim_create;
    api.fpv_drone_tick = sim_tick;
    api.fpv_drone_reset = sim_reset;
    api.fpv_control_poll = sim_control_poll;
    api.fpv_overlay_poll_action = sim_poll_action;
    f(&mut api);
    Box::leak(Box::new(api))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_test_that_fails_holding_the_globals_lets_the_others_go_on() {
        let _ = std::thread::spawn(|| {
            let _g = globals();
            panic!("a failing test");
        })
        .join();
        drop(globals());
        // The fake allocator frees nothing.
        unsafe { dl_deallocate(std::ptr::null(), std::ptr::null()) };
    }

    #[test]
    fn tests_that_need_a_file_run_only_with_it() {
        let ran = std::cell::Cell::new(0);
        let test = || ran.set(ran.get() + 1);
        with_fetched(std::path::Path::new("no such folder/libfpv.dll"), test);
        assert_eq!(ran.get(), 0);
        with_fetched(&std::env::current_exe().unwrap(), test);
        assert_eq!(ran.get(), 1);
    }

    #[test]
    fn folders_of_old_test_runs_are_deleted_and_others_stay() {
        let all = temp_dir("clear-older");
        std::fs::create_dir_all(all.join("run").join("test")).unwrap();
        clear_older(&all, std::time::Duration::from_secs(3600));
        assert!(all.join("run").exists(), "a run going on");
        clear_older(&all, std::time::Duration::ZERO);
        assert!(!all.join("run").exists() && all.exists());
        clear_older(&all.join("none"), std::time::Duration::ZERO);
    }

    #[test]
    fn fake_world_hits_the_nearest_plane() {
        set_world(&[floor(0.0), floor(-5.0)]);
        let hit = ray(Vec3::new(1.0, 2.0, 3.0), Vec3::new(0.0, -10.0, 0.0)).unwrap();
        assert!(hit.abs_diff_eq(Vec3::new(1.0, 0.0, 3.0), 1e-5));
    }

    #[test]
    fn fake_world_rays_stop_at_their_reach() {
        set_world(&[floor(0.0)]);
        assert!(ray(Vec3::new(0.0, 2.0, 0.0), Vec3::new(0.0, -1.0, 0.0)).is_none());
    }

    #[test]
    fn fake_world_is_two_sided_and_ignores_parallel_rays() {
        set_world(&[floor(0.0)]);
        assert!(ray(Vec3::new(0.0, -1.0, 0.0), Vec3::new(0.0, 2.0, 0.0)).is_some());
        assert!(ray(Vec3::new(0.0, 1.0, 0.0), Vec3::new(5.0, 0.0, 0.0)).is_none());
    }

    #[test]
    fn worlds_are_per_thread() {
        set_world(&[floor(0.0)]);
        let other = std::thread::spawn(|| ray(Vec3::Y, -Vec3::Y * 2.0)).join().unwrap();
        assert!(other.is_none());
    }

    #[test]
    fn the_recording_api_keeps_pushes_and_damage() {
        let api = recording_api();
        let v = [1.0f32, 2.0, 3.0];
        unsafe { (api.fpv_drone_push)(std::ptr::null_mut(), v.as_ptr(), 0) };
        unsafe { (api.fpv_drone_damage_props)(std::ptr::null_mut(), 2, 0.5) };
        assert_eq!(pushes(), vec![Vec3::new(1.0, 2.0, 3.0)]);
        assert_eq!(damage(), vec![(2, 0.5)]);
        assert!(pushes().is_empty());
    }

    #[test]
    fn frames_start_upright_at_rest() {
        let f = frame_at(Vec3::new(1.0, 2.0, 3.0));
        assert_eq!(f.position, [1.0, 2.0, 3.0]);
        assert_eq!(f.rotation, [0.0, 0.0, 0.0, 1.0]);
        assert_eq!(f.velocity, [0.0; 3]);
    }
}
