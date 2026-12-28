//! Access to Elden Ring's runtime structures through fromsoftware-rs.
//!
//! Singletons exist before the game fills them in, and pointers typed
//! non-null in the bindings can still be null on the first frames. So every
//! pointer is read as an integer and tested before a reference is formed
//! from it.
//!
//! In unit tests there is no game: the singletons are a test's fake game
//! (zeroed objects it fills in) or not there yet, and rays hit the test's
//! fake world (`testing.rs`).

use eldenring::cs::{
    CSCamera, CSChrPhysicsModule, CSFeManImp, CSHavokMan, CSPersCam, CSWindowImp, ChrIns,
    GameDataMan, PlayerIns, WorldChrMan,
};
use eldenring::position::{HavokPosition, PositionDelta};
use fromsoftware_shared::{FromStatic, OwnedPtr};
use glam::{Mat3, Quat, Vec3};

/// Reads the raw address inside an OwnedPtr without forming a reference.
#[inline]
pub fn addr_of_owned<T>(p: &OwnedPtr<T>) -> usize {
    unsafe { *(p as *const OwnedPtr<T> as *const usize) }
}

#[inline]
pub(crate) fn valid(addr: usize) -> bool {
    (0x10000..0x7fff_ffff_ffff).contains(&addr)
}

/// `&mut T` for an OwnedPtr field, or None when the game left it null.
#[inline]
pub fn deref_owned<T>(p: &OwnedPtr<T>) -> Option<&'static mut T> {
    let a = addr_of_owned(p);
    if valid(a) { Some(unsafe { &mut *(a as *mut T) }) } else { None }
}

/// A game singleton, or None before the game made it. In unit tests there
/// is no game: the fake game's object (`testing::FakeGame`), or None.
pub fn instance<T: FromStatic + 'static>() -> Option<&'static mut T> {
    #[cfg(test)]
    return crate::testing::fake::<T>();
    #[cfg(not(test))]
    unsafe { T::instance_mut() }.ok()
}

pub fn world_chr_man() -> Option<&'static mut WorldChrMan> {
    instance::<WorldChrMan>()
}

pub fn main_player() -> Option<&'static mut PlayerIns> {
    let w = world_chr_man()?;
    // Option<OwnedPtr<T>> uses the null niche: read the raw address.
    let a = unsafe { *(&w.main_player as *const Option<OwnedPtr<PlayerIns>> as *const usize) };
    if valid(a) { Some(unsafe { &mut *(a as *mut PlayerIns) }) } else { None }
}

pub fn physics(chr: &ChrIns) -> Option<&'static mut CSChrPhysicsModule> {
    let modules = deref_owned(&chr.modules)?;
    deref_owned(&modules.physics)
}

/// The character's fall module (the game's fall timer).
pub fn fall(chr: &ChrIns) -> Option<&'static mut eldenring::cs::CSChrFallModule> {
    let modules = deref_owned(&chr.modules)?;
    deref_owned(&modules.fall)
}

pub fn camera() -> Option<&'static mut CSCamera> {
    instance::<CSCamera>()
}

/// The camera the game renders from (pers_cam_1).
pub fn render_cam() -> Option<&'static mut CSPersCam> {
    let c = camera()?;
    deref_owned(&c.pers_cam_1)
}

pub fn fe_man() -> Option<&'static mut CSFeManImp> {
    instance::<CSFeManImp>()
}

pub fn game_data_man() -> Option<&'static mut GameDataMan> {
    instance::<GameDataMan>()
}

/// The game's pads: the in-game one and the menus' (`allow_polling` of
/// each, which the game checks before it reads any input), as far as they
/// are there.
pub fn pads() -> [Option<&'static mut bool>; 2] {
    #[cfg(test)]
    return crate::testing::pads();
    #[cfg(not(test))]
    {
        use eldenring::fd4::{FD4BasePad, FD4PadManager};
        let polling = |p: *mut FD4BasePad| unsafe { &mut (*p).allow_polling };
        let Some(pm) = instance::<FD4PadManager>() else { return [None, None] };
        let in_game = pm.get_in_game_pad_mut().map(|p| polling(p as *mut _ as *mut FD4BasePad));
        let menu = pm.get_menu_viewer_pad_mut().map(|p| polling(p as *mut _ as *mut FD4BasePad));
        [in_game, menu]
    }
}

pub fn window_handle() -> Option<isize> {
    let w = instance::<CSWindowImp>()?;
    if w.window_handle != 0 { Some(w.window_handle) } else { None }
}

pub fn hv(p: &HavokPosition) -> Vec3 {
    Vec3::new(p.0, p.1, p.2)
}

pub fn to_hv(v: Vec3) -> HavokPosition {
    HavokPosition(v.x, v.y, v.z, 0.0)
}

/// Collision filter that hits map collision (CSPhysWorld::cast_ray).
pub const RAY_FILTER_MAP: u32 = 0x0200_0058;

/// The same, but of a floor or a building that has two collisions this hits
/// the coarse one, which characters stand on, instead of the detailed one,
/// which looks as it is drawn. The two can be metres apart where no player
/// gets to.
pub const RAY_FILTER_WALK: u32 = 0x0200_0057;

/// One Havok ray from `origin` along `delta` (its length is the reach), in
/// Havok coordinates. Returns the hit point.
pub fn cast_ray(origin: Vec3, delta: Vec3, filter: u32) -> Option<Vec3> {
    if cfg!(test) {
        #[cfg(test)]
        return if filter == RAY_FILTER_WALK { crate::testing::walk_ray(origin, delta) } else { crate::testing::ray(origin, delta) };
    }
    let havok = instance::<CSHavokMan>()?;
    let world = deref_owned(&havok.phys_world)?;
    let owner = main_player()?;
    world
        .cast_ray(filter, &to_hv(origin), PositionDelta(delta.x, delta.y, delta.z), owner)
        .map(|p| hv(&p))
}

/// What a ray hit: the point, and the Havok body it belongs to (hknp body
/// id; `NO_BODY` when the game's ray function could only give the point).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BodyHit {
    pub point: Vec3,
    pub body: u32,
}

pub const NO_BODY: u32 = 0x00ff_ffff;

/// A Havok body's pose as the game has it this frame (Havok coordinates),
/// and whether it can move: the map's static collision has no motion of
/// its own; a lift or a walking mausoleum does.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BodyPose {
    pub pos: Vec3,
    pub rot: Quat,
    pub moving: bool,
}

/// `cast_ray`, also telling which body it hit.
pub fn cast_ray_body(origin: Vec3, delta: Vec3, filter: u32) -> Option<BodyHit> {
    #[cfg(test)]
    if crate::testing::GAME_IMAGE.get() == 0 {
        return crate::testing::ray_body(origin, delta).map(|(point, body)| BodyHit { point, body });
    }
    let havok = instance::<CSHavokMan>()?;
    let world = deref_owned(&havok.phys_world)?;
    let owner = main_player()?;
    match hknp::cast_ray(world as *const _ as usize, filter, origin, delta, owner as *const _ as usize) {
        Some(hit) => hit,
        // Not this game's build: the point alone.
        None => cast_ray(origin, delta, filter).map(|point| BodyHit { point, body: NO_BODY }),
    }
}

/// The pose of Havok body `body` this frame, or None (no such body, or
/// not this game's build).
pub fn body_pose(body: u32) -> Option<BodyPose> {
    if body == NO_BODY {
        return None;
    }
    #[cfg(test)]
    if crate::testing::GAME_IMAGE.get() == 0 {
        return crate::testing::body(body);
    }
    let havok = instance::<CSHavokMan>()?;
    let world = deref_owned(&havok.phys_world)?;
    hknp::body(world as *const _ as usize, body)
}

/// A body's pose from its hkTransform: three rotation columns, then the
/// position, each four floats. None when they are no rotation and place
/// (a body the game is making or clearing): a quaternion made of them
/// would turn the surface any way at all.
pub fn pose_of(transform: &[f32; 16], moving: bool) -> Option<BodyPose> {
    let col = |i: usize| Vec3::new(transform[i * 4], transform[i * 4 + 1], transform[i * 4 + 2]);
    let m = Mat3::from_cols(col(0), col(1), col(2));
    let rotation = (m.determinant() - 1.0).abs() < 0.01 && (0..3).all(|i| (col(i).length() - 1.0).abs() < 0.01);
    if !rotation || !col(3).is_finite() {
        return None;
    }
    // Cleaned of rounding.
    Some(BodyPose { pos: col(3), rot: Quat::from_mat3(&m).normalize(), moving })
}

/// Havok internals behind the game's `CSPhysWorld::cast_ray`, which keeps
/// only the hit point (eldenring.exe 2.7.2.0, found by disassembling it):
/// the same steps, keeping the closest-hit collector to read the body the
/// ray hit, and the body array of the hknpWorld for its pose. Every
/// function is checked by its first bytes before it is ever called; on any
/// other build of the game none is, and rays give no body.
mod hknp {
    use super::*;

    /// CSPhysWorld::cast_ray (fromsoftware-rs's `cs_phys_world_cast_ray`,
    /// checked only by its bytes: its RVA table is private).
    const CS_CAST_RAY: usize = 0xc7_22c0;
    /// The closest-hit collector: constructor, the body to leave out (the
    /// ray's owner), destructor.
    pub(super) const COLLECTOR_NEW: usize = 0xc5_aeb0;
    pub(super) const COLLECTOR_IGNORE: usize = 0xc5_b0a0;
    pub(super) const COLLECTOR_DROP: usize = 0xc5_af70;
    /// hknpWorld::castRay(world, query, collector).
    pub(super) const WORLD_CAST_RAY: usize = 0x188_0ec0;
    /// The object whose +0xc0 the query takes (the game's filter data).
    pub(super) const QUERY_GLOBAL: usize = 0x3d7_d0f0;
    /// Constants the game's function reads: the direction's w, and what
    /// stands in for 1/0 in the inverse direction.
    pub(super) const DIR_W: usize = 0x3bd_8000;
    pub(super) const INV_ZERO: usize = 0x2a3_e360;
    pub(super) const CHECKS: [(usize, &[u8]); 5] = [
        (CS_CAST_RAY, &[0x40, 0x55, 0x56, 0x57, 0x41, 0x54, 0x41, 0x55]),
        (COLLECTOR_NEW, &[0x48, 0x89, 0x4c, 0x24, 0x08, 0x53, 0x48, 0x83, 0xec, 0x30]),
        (COLLECTOR_IGNORE, &[0x48, 0x89, 0x91, 0xa0, 0x00, 0x00, 0x00, 0xc3]),
        (COLLECTOR_DROP, &[0x48, 0x89, 0x4c, 0x24, 0x08, 0x48, 0x83, 0xec, 0x38]),
        (WORLD_CAST_RAY, &[0x48, 0x89, 0x5c, 0x24, 0x08, 0x48, 0x89, 0x6c, 0x24, 0x10]),
    ];
    /// hknpWorld: its bodies (an array of hknpBody, 0xb0 bytes each) and
    /// their count. hknpBody: hkTransform at 0 (rotation columns, then the
    /// position), its motion's index at 0x40 (0: static).
    pub(super) const BODIES: usize = 0x28;
    pub(super) const BODY_COUNT: usize = 0x30;
    /// In the collector: the hit count, then the closest hit (point at
    /// 0x30, the hit body's id at 0x78).
    pub(super) const HITS: usize = 0x0c;
    pub(super) const HIT_POINT: usize = 0x30;
    pub(super) const HIT_BODY: usize = 0x78;

    /// The game's module base, once its functions are found as expected.
    fn base() -> Option<usize> {
        #[cfg(test)]
        return checked(crate::testing::GAME_IMAGE.get());
        #[cfg(not(test))]
        {
            static BASE: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
            *BASE.get_or_init(|| checked(unsafe { windows::Win32::System::LibraryLoader::GetModuleHandleW(None) }.ok()?.0 as usize))
        }
    }

    /// `base`, if each of the functions is there.
    fn checked(base: usize) -> Option<usize> {
        for (rva, bytes) in CHECKS {
            // (Another build may have nothing there at all.)
            let mut code = [0u8; 16];
            let code = &mut code[..bytes.len()];
            if !crate::shapes::read(base + rva, code.as_mut_ptr() as *mut _, code.len()) || code != bytes {
                crate::log!("hknp: the function at {rva:#x} isn't the expected one; rays give no body (no moving surfaces)");
                return None;
            }
        }
        crate::log!("hknp: the game's Havok ray steps found; rays tell the body they hit");
        Some(base)
    }

    #[repr(C, align(16))]
    struct Buf<const N: usize>([u8; N]);

    unsafe fn put<T>(b: &mut [u8], at: usize, v: T) {
        unsafe { std::ptr::write_unaligned(b.as_mut_ptr().add(at) as *mut T, v) };
    }

    unsafe fn get<T: Copy>(addr: usize) -> T {
        unsafe { std::ptr::read_unaligned(addr as *const T) }
    }

    /// CSPhysWorld::cast_ray's steps (see the module's doc). None: not
    /// this build, or the game's world isn't up; Some(None): no hit.
    pub fn cast_ray(phys_world: usize, filter: u32, origin: Vec3, delta: Vec3, owner: usize) -> Option<Option<BodyHit>> {
        let base = base()?;
        let world: usize = unsafe { get(phys_world + 8) };
        let global: usize = unsafe { get(base + QUERY_GLOBAL) };
        if !super::valid(world) || !super::valid(global) {
            return None;
        }
        let dir_w: f32 = unsafe { get(base + DIR_W + 12) };
        let inv_zero: [f32; 4] = unsafe { get(base + INV_ZERO) };
        let dir = [delta.x, delta.y, delta.z, dir_w];
        let mut inv = [0f32; 4];
        for i in 0..4 {
            inv[i] = if dir[i] == 0.0 { inv_zero[i] } else { 1.0 / dir[i] };
        }
        let mut q = Buf::<0x70>([0; 0x70]);
        unsafe {
            put::<u64>(&mut q.0, 0x00, get(world + 0xb00));
            put::<u64>(&mut q.0, 0x08, get(global + 0xc0));
            put::<u16>(&mut q.0, 0x10, 0xffff);
            put::<u32>(&mut q.0, 0x14, filter);
            put::<u64>(&mut q.0, 0x18, owner as u64);
            put::<u32>(&mut q.0, 0x20, 2);
            put::<u8>(&mut q.0, 0x24, 0xfb);
            put::<[f32; 4]>(&mut q.0, 0x30, [origin.x, origin.y, origin.z, 0.0]);
            put::<[f32; 4]>(&mut q.0, 0x40, dir);
            put::<[f32; 4]>(&mut q.0, 0x50, inv);
            put::<u32>(&mut q.0, 0x60, 0);
        }
        let mut c = Buf::<0x100>([0; 0x100]);
        let cp = c.0.as_mut_ptr() as usize;
        type New = unsafe extern "C" fn(usize) -> usize;
        type Ignore = unsafe extern "C" fn(usize, usize);
        type Cast = unsafe extern "C" fn(usize, usize, usize);
        let hit = unsafe {
            std::mem::transmute::<usize, New>(base + COLLECTOR_NEW)(cp);
            std::mem::transmute::<usize, Ignore>(base + COLLECTOR_IGNORE)(cp, owner);
            std::mem::transmute::<usize, Cast>(base + WORLD_CAST_RAY)(world, q.0.as_ptr() as usize, cp);
            let n: u32 = get(cp + HITS);
            let hit = (n > 0).then(|| {
                let p: [f32; 4] = get(cp + HIT_POINT);
                BodyHit { point: Vec3::new(p[0], p[1], p[2]), body: get::<u32>(cp + HIT_BODY) & NO_BODY }
            });
            std::mem::transmute::<usize, New>(base + COLLECTOR_DROP)(cp);
            hit
        };
        Some(hit)
    }

    /// Body `id`'s pose, from the world's body array.
    pub fn body(phys_world: usize, id: u32) -> Option<BodyPose> {
        base()?;
        let world: usize = unsafe { get(phys_world + 8) };
        if !super::valid(world) {
            return None;
        }
        let bodies: usize = unsafe { get(world + BODIES) };
        let count: i32 = unsafe { get(world + BODY_COUNT) };
        // An id past the bodies (Havok's "no body" is all ones) is none.
        if !super::valid(bodies) || count < 0 || id >= count as u32 {
            return None;
        }
        let b = bodies + id as usize * BODY_SIZE;
        let t: [f32; 16] = unsafe { get(b) };
        let motion: i32 = unsafe { get(b + BODY_MOTION) };
        pose_of(&t, motion != 0)
    }

    /// Where the world's bodies are, and how many slots there are.
    pub fn bodies(phys_world: usize) -> Option<(usize, u32)> {
        base()?;
        let world: usize = unsafe { get(phys_world + 8) };
        if !super::valid(world) {
            return None;
        }
        let bodies: usize = unsafe { get(world + BODIES) };
        let count: i32 = unsafe { get(world + BODY_COUNT) };
        (super::valid(bodies) && (1..1_000_000).contains(&count)).then_some((bodies, count as u32))
    }

    /// Debug-tools: every body with a motion within `r` of `at`.
    #[cfg(all(feature = "debug-tools", not(test)))]
    pub fn moving_near(phys_world: usize, at: Vec3, r: f32) -> Vec<(u32, i32, BodyPose)> {
        let mut out = Vec::new();
        if base().is_none() {
            return out;
        }
        let world: usize = unsafe { get(phys_world + 8) };
        let bodies: usize = unsafe { get(world + BODIES) };
        let count: i32 = unsafe { get(world + BODY_COUNT) };
        if !super::valid(bodies) || !(0..1_000_000).contains(&count) {
            return out;
        }
        for id in 0..count as u32 {
            let b = bodies + id as usize * BODY_SIZE;
            let motion: i32 = unsafe { get(b + BODY_MOTION) };
            if motion == 0 {
                continue;
            }
            let t: [f32; 16] = unsafe { get(b) };
            let Some(p) = pose_of(&t, true) else { continue };
            if (p.pos - at).length() <= r {
                out.push((id, motion, p));
            }
        }
        out
    }

    /// The game's collision filter (what the ray query's +0x08 takes).
    pub fn filter() -> Option<usize> {
        let global: usize = unsafe { get(base()? + QUERY_GLOBAL) };
        super::valid(global).then(|| unsafe { get::<usize>(global + 0xc0) }).filter(|f| super::valid(*f))
    }

    /// The raw bytes of body `id` (debug-tools dumps).
    #[cfg(all(feature = "debug-tools", not(test)))]
    pub fn body_bytes(phys_world: usize, id: u32) -> Option<(usize, i32, [u8; BODY_SIZE])> {
        base()?;
        let world: usize = unsafe { get(phys_world + 8) };
        let bodies: usize = unsafe { get(world + BODIES) };
        let count: i32 = unsafe { get(world + BODY_COUNT) };
        if !super::valid(bodies) || id as i32 >= count {
            return None;
        }
        Some((world, count, unsafe { get(bodies + id as usize * BODY_SIZE) }))
    }
}

/// Debug-tools: the bodies with a motion within `r` of `at` (Havok): id,
/// motion index, pose.
#[cfg(all(feature = "debug-tools", not(test)))]
pub fn moving_bodies_near(at: Vec3, r: f32) -> Vec<(u32, i32, BodyPose)> {
    let Some(havok) = instance::<CSHavokMan>() else { return Vec::new() };
    let Some(world) = deref_owned(&havok.phys_world) else { return Vec::new() };
    hknp::moving_near(world as *const _ as usize, at, r)
}

/// Where the game's collision filter is (CSCollisionFilter).
pub fn collision_filter() -> Option<usize> {
    #[cfg(test)]
    if crate::testing::GAME_IMAGE.get() == 0 {
        return crate::testing::collision_filter();
    }
    hknp::filter()
}

/// hknpBody: its size, its motion's index (0: static), its shape, its
/// collision filter (the layer in the low 7 bits), its id (another id there:
/// a free slot).
pub const BODY_SIZE: usize = 0xb0;
const BODY_MOTION: usize = 0x40;
const BODY_SHAPE: usize = 0x60;
const BODY_FILTER: usize = 0x6c;
const BODY_ID: usize = 0x70;
/// What the game keeps with it: a pointer to a pointer to its CSPhysSysIns,
/// which has the object whose collision it is (HitIns for the map's, an
/// asset), and that has its handle (FieldInsHandle).
const BODY_USER: usize = 0xa0;
const SYSTEM_OWNER: usize = 0x10;
const OWNER_HANDLE: usize = 0x08;

/// The game's Havok bodies as they are in memory this frame: read on the
/// game's thread, in the frame that asked for them.
#[derive(Clone, Copy)]
pub struct Bodies {
    first: usize,
    count: u32,
}

/// The shape of a Havok body (its address) and the body's collision layer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BodyShape {
    pub shape: usize,
    pub layer: u32,
}

/// The bodies, or None (no Havok world, or not this game's build).
pub fn bodies() -> Option<Bodies> {
    let some = |(first, count)| Bodies { first, count };
    #[cfg(test)]
    if crate::testing::GAME_IMAGE.get() == 0 {
        return crate::testing::bodies().map(some);
    }
    let havok = instance::<CSHavokMan>()?;
    let world = deref_owned(&havok.phys_world)?;
    hknp::bodies(world as *const _ as usize).map(some)
}

impl Bodies {
    /// How many slots there are, the free ones too.
    pub fn count(&self) -> u32 {
        self.count
    }

    fn get<T: Copy>(&self, id: u32, at: usize) -> T {
        unsafe { std::ptr::read_unaligned((self.first + id as usize * BODY_SIZE + at) as *const T) }
    }

    /// Body `id`'s shape and layer. None: no such body, or a free slot.
    pub fn shape(&self, id: u32) -> Option<BodyShape> {
        if id >= self.count || self.get::<u32>(id, BODY_ID) & NO_BODY != id {
            return None;
        }
        let shape: usize = self.get(id, BODY_SHAPE);
        valid(shape).then(|| BodyShape { shape, layer: self.get::<u32>(id, BODY_FILTER) & 0x7f })
    }

    /// The handle of the map collision or the asset body `id` is, as the game
    /// has it for the floor the character stands on (`maps::current_hit`).
    /// None: something else's, or not to be found.
    pub fn floor(&self, id: u32) -> Option<u64> {
        crate::msb::rd::<u64>(self.object(id)?.wrapping_add(OWNER_HANDLE)).filter(|h| matches!(*h as u32 >> 28, 0 | 8))
    }

    /// Debug-tools: where the first body is.
    #[cfg(feature = "debug-tools")]
    pub fn place(&self) -> usize {
        self.first
    }

    /// Debug-tools: the bodies of the floor `handle` (its low half): id,
    /// shape and layer, where the body is, its object.
    #[cfg(feature = "debug-tools")]
    pub fn of_floor(&self, handle: u32) -> Vec<(u32, BodyShape, usize, usize)> {
        let of = |id| self.floor(id).is_some_and(|h| h as u32 == handle);
        (0..self.count).filter(|id| of(*id)).filter_map(|id| Some((id, self.shape(id)?, self.first + id as usize * BODY_SIZE, self.object(id)?))).collect()
    }

    /// The game's object body `id` belongs to (its address).
    pub fn object(&self, id: u32) -> Option<usize> {
        use crate::msb::rd;
        self.shape(id)?;
        let system: usize = rd(self.get(id, BODY_USER))?;
        rd(system.wrapping_add(SYSTEM_OWNER))
    }

    /// Body `id`'s pose this frame.
    pub fn pose(&self, id: u32) -> Option<BodyPose> {
        if id >= self.count {
            return None;
        }
        pose_of(&self.get(id, 0), self.get::<i32>(id, BODY_MOTION) != 0)
    }
}

/// No game in unit tests: no bodies to list.
#[cfg(all(feature = "debug-tools", test))]
pub fn moving_bodies_near(_at: Vec3, _r: f32) -> Vec<(u32, i32, BodyPose)> {
    Vec::new()
}

#[cfg(all(feature = "debug-tools", test))]
pub fn body_bytes(_id: u32) -> Option<(usize, i32, [u8; 0xb0])> {
    None
}

/// Debug-tools: body `id`'s raw bytes, with the world and the body count.
#[cfg(all(feature = "debug-tools", not(test)))]
pub fn body_bytes(id: u32) -> Option<(usize, i32, [u8; 0xb0])> {
    let havok = instance::<CSHavokMan>()?;
    let world = deref_owned(&havok.phys_world)?;
    hknp::body_bytes(world as *const _ as usize, id)
}

/// A ray with the surface normal: two more rays a little to the side give
/// the plane through the three hits. `dir` must be a unit vector.
/// Returns (distance, normal facing the ray's origin).
pub fn cast_ray_with_normal(origin: Vec3, dir: Vec3, max: f32, filter: u32) -> Option<(f32, Vec3)> {
    let hit = cast_ray(origin, dir * max, filter)?;
    Some(normal_at(origin, dir, max, filter, hit))
}

/// The distance to `hit` along the ray and the surface's normal there.
pub fn normal_at(origin: Vec3, dir: Vec3, max: f32, filter: u32, hit: Vec3) -> (f32, Vec3) {
    let t = (hit - origin).dot(dir).max(0.0);
    let (u, v) = dir.any_orthonormal_pair();
    let s = (0.03 + 0.01 * t).min(0.2);
    let reach = (t + 8.0 * s + 0.5).min(max * 2.0 + 1.0);
    let probe = |off: Vec3| cast_ray(origin + off, dir * reach, filter);
    let mut normal = None;
    for (a, b) in [(u, v), (-u, -v), (u, -v), (-u, v)] {
        if let (Some(h1), Some(h2)) = (probe(a * s), probe(b * s)) {
            let mut n = (h1 - hit).cross(h2 - hit).normalize_or_zero();
            if n.dot(dir) > 0.0 {
                n = -n;
            }
            // reject planes nearly parallel to the ray (edge hits)
            if n.dot(-dir) > 0.08 {
                normal = Some(n);
                break;
            }
        }
    }
    (t, normal.unwrap_or(-dir))
}

/// Camera matrix rows as vectors: right, up, forward, position.
pub fn cam_axes(cam: &CSPersCam) -> (Vec3, Vec3, Vec3, Vec3) {
    let m = &cam.matrix;
    (
        Vec3::new(m.0.0, m.0.1, m.0.2),
        Vec3::new(m.1.0, m.1.1, m.1.2),
        Vec3::new(m.2.0, m.2.1, m.2.2),
        Vec3::new(m.3.0, m.3.1, m.3.2),
    )
}

pub fn set_cam(cam: &mut CSPersCam, right: Vec3, up: Vec3, forward: Vec3, pos: Vec3) {
    let m = &mut cam.matrix;
    m.0.0 = right.x;
    m.0.1 = right.y;
    m.0.2 = right.z;
    m.0.3 = 0.0;
    m.1.0 = up.x;
    m.1.1 = up.y;
    m.1.2 = up.z;
    m.1.3 = 0.0;
    m.2.0 = forward.x;
    m.2.1 = forward.y;
    m.2.2 = forward.z;
    m.2.3 = 0.0;
    m.3.0 = pos.x;
    m.3.1 = pos.y;
    m.3.2 = pos.z;
    m.3.3 = 1.0;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bodys_pose_is_its_transforms_rotation_and_position() {
        // A quarter turn about Y, at (1, 2, 3): columns X -> -Z, Y, Z -> X.
        let t = [0.0, 0.0, -1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 2.0, 3.0, 1.0];
        let p = pose_of(&t, true).unwrap();
        assert_eq!((p.pos, p.moving), (Vec3::new(1.0, 2.0, 3.0), true));
        assert!(p.rot.abs_diff_eq(Quat::from_rotation_y(std::f32::consts::FRAC_PI_2), 1e-6), "{:?}", p.rot);
        assert!(!pose_of(&t, false).unwrap().moving);
        // No rotation: all zero (a body being made), scaled, mirrored; or
        // no place.
        assert!(pose_of(&[0.0; 16], false).is_none());
        let scaled = t.map(|v| if v.abs() == 1.0 && v != t[15] { v * 2.0 } else { v });
        assert!(pose_of(&scaled, false).is_none());
        let mut mirrored = t;
        mirrored[2] = 1.0;
        assert!(pose_of(&mirrored, false).is_none());
        let mut lost = t;
        lost[12] = f32::NAN;
        assert!(pose_of(&lost, false).is_none());
    }
    use crate::testing::{floor, plane, set_world};
    use std::mem::ManuallyDrop;

    #[test]
    fn only_user_space_addresses_are_valid() {
        assert!(!valid(0));
        assert!(!valid(0xffff));
        assert!(valid(0x10000));
        assert!(valid(0x7ff6_1234_5678));
        assert!(!valid(0x7fff_ffff_ffff));
    }

    #[test]
    fn owned_pointers_deref_only_when_valid() {
        let mut x = 42u32;
        let good: ManuallyDrop<OwnedPtr<u32>> = ManuallyDrop::new(unsafe { std::mem::transmute(&mut x as *mut u32) });
        assert_eq!(addr_of_owned(&good), &x as *const u32 as usize);
        assert_eq!(deref_owned(&good).map(|v| *v), Some(42));
        let low: ManuallyDrop<OwnedPtr<u32>> = ManuallyDrop::new(unsafe { std::mem::transmute(0x100usize) });
        assert!(deref_owned(&low).is_none());
    }

    #[test]
    fn without_the_game_there_are_no_singletons() {
        assert!(world_chr_man().is_none());
        assert!(main_player().is_none());
        assert!(camera().is_none() && render_cam().is_none());
        assert!(fe_man().is_none() && game_data_man().is_none());
        assert!(window_handle().is_none());
    }

    #[test]
    fn havok_positions_round_trip() {
        let v = Vec3::new(1.5, -2.0, 300.25);
        assert_eq!(hv(&to_hv(v)), v);
        assert_eq!(to_hv(v).3, 0.0);
    }

    #[test]
    fn camera_axes_round_trip() {
        let mut cam: CSPersCam = unsafe { std::mem::zeroed() };
        let (r, u, f, p) = (Vec3::X, Vec3::Y, Vec3::Z, Vec3::new(4.0, 5.0, 6.0));
        set_cam(&mut cam, r, u, f, p);
        assert_eq!(cam_axes(&cam), (r, u, f, p));
        assert_eq!((cam.matrix.0.3, cam.matrix.3.3), (0.0, 1.0));
    }

    #[test]
    fn rays_hit_the_test_world() {
        set_world(&[floor(2.0)]);
        let hit = cast_ray(Vec3::new(0.0, 10.0, 0.0), Vec3::new(0.0, -20.0, 0.0), RAY_FILTER_MAP).unwrap();
        assert!(hit.abs_diff_eq(Vec3::new(0.0, 2.0, 0.0), 1e-5));
        assert!(cast_ray(Vec3::new(0.0, 10.0, 0.0), Vec3::new(0.0, 5.0, 0.0), RAY_FILTER_MAP).is_none());
    }

    #[test]
    fn normals_come_from_three_hits_and_face_the_ray() {
        let n = Vec3::new(1.0, 1.0, 0.0).normalize();
        set_world(&[plane(Vec3::ZERO, n)]);
        // The plane x + y = 0, from above it: 2 m down to it.
        let (t, got) = cast_ray_with_normal(Vec3::new(-1.0, 3.0, 0.0), -Vec3::Y, 20.0, RAY_FILTER_MAP).unwrap();
        assert!((t - 2.0).abs() < 1e-3, "{t}");
        assert!(got.abs_diff_eq(n, 1e-3), "{got:?}");
        // From the other side the normal turns round.
        let (_, back) = cast_ray_with_normal(Vec3::new(1.0, -3.0, 0.0), Vec3::Y, 20.0, RAY_FILTER_MAP).unwrap();
        assert!(back.abs_diff_eq(-n, 1e-3), "{back:?}");
    }

    #[test]
    fn a_surface_nearly_along_the_ray_gives_no_normal_of_its_own() {
        // A wall leaning 3 degrees off vertical, the ray straight down: the
        // three hits make a plane nearly parallel to the ray (an edge), which
        // isn't taken: the normal is the ray's own, reversed.
        let n = Vec3::new(1.0, 0.05, 0.0).normalize();
        set_world(&[plane(Vec3::ZERO, n)]);
        let (t, got) = cast_ray_with_normal(Vec3::new(0.0, 1.0, 0.0), -Vec3::Y, 20.0, RAY_FILTER_MAP).unwrap();
        assert!((t - 1.0).abs() < 1e-3, "{t}");
        assert_eq!(got, Vec3::Y);
    }

    #[test]
    fn the_window_and_bodies_are_there_only_when_the_game_has_them() {
        let mut g = crate::testing::FakeGame::new();
        assert_eq!(window_handle(), None, "no window object");
        let w = g.singleton::<eldenring::cs::CSWindowImp>();
        assert_eq!(window_handle(), None, "no window yet");
        w.window_handle = 0x1234;
        assert_eq!(window_handle(), Some(0x1234));
        assert!(body_pose(NO_BODY).is_none());
    }

    #[test]
    fn a_character_without_its_modules_has_no_physics_and_no_fall() {
        let _g = crate::testing::FakeGame::in_game(Vec3::ZERO, 500);
        let chr = &mut main_player().unwrap().chr_ins;
        assert!(physics(chr).is_some() && fall(chr).is_some());
        unsafe { *(&mut chr.modules as *mut _ as *mut usize) = 0 };
        assert!(physics(chr).is_none() && fall(chr).is_none());
    }

    #[test]
    fn a_body_past_the_games_list_has_no_shape_and_no_pose() {
        use crate::testing::{HavokBody, MAP_LAYER, set_havok};
        assert!(bodies().is_none(), "no Havok world");
        let shape = [0u8; 0x50];
        set_havok(&[Some(HavokBody { shape: shape.as_ptr() as usize, layer: MAP_LAYER, pos: Vec3::X, rot: Quat::IDENTITY, moving: false, floor: 0 }), None]);
        let b = bodies().unwrap();
        assert_eq!((b.count(), b.pose(0).unwrap().pos, b.shape(0).unwrap().layer), (2, Vec3::X, MAP_LAYER));
        assert!(b.shape(1).is_none(), "a free slot");
        assert!(b.shape(2).is_none() && b.pose(2).is_none() && b.pose(u32::MAX).is_none());
        set_havok(&[]);
    }

    #[test]
    fn a_floors_body_tells_the_handle_the_game_stands_the_character_on() {
        use crate::testing::{HavokBody, MAP_LAYER, set_havok};
        let shape = [0u8; 0x50];
        let of = |floor: u64| Some(HavokBody { shape: shape.as_ptr() as usize, layer: MAP_LAYER, pos: Vec3::ZERO, rot: Quat::IDENTITY, moving: false, floor });
        // Hit 27 of m14_00, HitGeom 4423 of it, a character (another kind of
        // handle), nothing's, a free slot.
        let (hit, asset) = (0x0e00_0000_0120_001b, 0x0e00_0000_8ff0_1147);
        set_havok(&[of(hit), of(asset), of(0x0e00_0000_1000_0001), of(0), None]);
        let b = bodies().unwrap();
        assert_eq!([0, 1, 2, 3, 4, 5].map(|i| b.floor(i)), [Some(hit), Some(asset), None, None, None, None]);
        set_havok(&[]);
    }

    /// The last query the fake game's ray function got (its bytes, as
    /// words), the world it was for and the body left out of it; the
    /// collectors made and not dropped yet.
    #[derive(Clone, Copy, Default)]
    struct Asked {
        world: usize,
        query: [u32; 0x70 / 4],
        ignored: usize,
        collectors: i32,
    }
    thread_local! {
        static ASKED: std::cell::Cell<Asked> = std::cell::Cell::new(Asked::default());
    }

    extern "C" fn collector_new(c: usize) -> usize {
        ASKED.set(Asked { collectors: ASKED.get().collectors + 1, ..ASKED.get() });
        c
    }

    extern "C" fn collector_drop(c: usize) -> usize {
        ASKED.set(Asked { collectors: ASKED.get().collectors - 1, ..ASKED.get() });
        c
    }

    /// The game's ray function: into the fake world.
    extern "C" fn world_cast_ray(world: usize, query: usize, c: usize) {
        unsafe {
            let q = *(query as *const [u32; 0x70 / 4]);
            ASKED.set(Asked { world, query: q, ignored: *((c + 0xa0) as *const usize), ..ASKED.get() });
            let v = |at: usize| Vec3::from_array([0, 1, 2].map(|i| f32::from_bits(q[at / 4 + i])));
            if let Some((p, body)) = crate::testing::ray_body(v(0x30), v(0x40)) {
                *((c + hknp::HITS) as *mut u32) = 1;
                *((c + hknp::HIT_POINT) as *mut [f32; 3]) = p.to_array();
                // (Havok keeps a serial number over the id.)
                *((c + hknp::HIT_BODY) as *mut u32) = body | 0x0500_0000;
            }
        }
    }

    /// The game's program in memory as far as `hknp` goes: its functions'
    /// first bytes, then a jump to the ones above; its constants. Never
    /// freed.
    fn game_image() -> usize {
        use windows::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, PAGE_NOACCESS, VirtualAlloc};
        let base = unsafe { VirtualAlloc(None, 0x3d8_0000, MEM_RESERVE, PAGE_NOACCESS) } as usize;
        assert!(base != 0);
        let put = |rva: usize, bytes: &[u8]| unsafe {
            assert!(!VirtualAlloc(Some((base + rva) as *const _), bytes.len(), MEM_COMMIT, PAGE_EXECUTE_READWRITE).is_null());
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), (base + rva) as *mut u8, bytes.len());
        };
        for (rva, bytes) in hknp::CHECKS {
            put(rva, bytes);
        }
        // What the first bytes did to the stack undone (add rsp, 0x30; pop
        // rbx; or add rsp, 0x38), then mov rax, the function; jmp rax.
        let on: [(usize, usize, &[u8], usize); 3] = [
            (hknp::COLLECTOR_NEW, 10, &[0x48, 0x83, 0xc4, 0x30, 0x5b], collector_new as *const () as usize),
            (hknp::COLLECTOR_DROP, 9, &[0x48, 0x83, 0xc4, 0x38], collector_drop as *const () as usize),
            (hknp::WORLD_CAST_RAY, 10, &[], world_cast_ray as *const () as usize),
        ];
        for (rva, first, undo, to) in on {
            put(rva + first, &[undo, &[0x48, 0xb8], &to.to_le_bytes(), &[0xff, 0xe0]].concat());
        }
        put(hknp::DIR_W, &[0.0f32, 0.0, 0.0, 0.25].map(f32::to_le_bytes).concat());
        put(hknp::INV_ZERO, &[1.0e30f32, 2.0e30, 3.0e30, 4.0e30].map(f32::to_le_bytes).concat());
        put(hknp::QUERY_GLOBAL, &[0; 8]);
        base
    }

    /// The word at `at` (an address) is `to` while `f` runs.
    fn with_word(at: usize, to: usize, f: impl FnOnce()) {
        let word = at as *mut usize;
        let was = unsafe { word.replace(to) };
        f();
        unsafe { word.write(was) };
    }

    #[test]
    fn the_games_own_ray_steps_tell_the_body_and_its_pose() {
        use crate::testing::{GAME_IMAGE, HavokBody, MAP_LAYER, set_havok};
        let mut g = crate::testing::FakeGame::in_game(Vec3::ZERO, 500);
        let havok = g.singleton::<CSHavokMan>();
        // CSPhysWorld (its hknpWorld at +8), the hknpWorld, and the object the
        // query's filter data is from.
        let (phys, world, global) = (g.zeroed::<[usize; 4]>(), g.zeroed::<[usize; 0x180]>(), g.zeroed::<[usize; 0x20]>());
        crate::testing::link(&mut havok.phys_world, phys);
        let (phys, world, global) = (phys.as_ptr() as usize, world.as_ptr() as usize, global.as_ptr() as usize);
        let turn = Quat::from_rotation_y(0.5);
        let shape = [0u8; 0x50];
        let a_body = |x: f32| Some(HavokBody { shape: shape.as_ptr() as usize, layer: MAP_LAYER, pos: Vec3::X * x, rot: turn, moving: false, floor: 0 });
        set_havok(&[a_body(0.0), a_body(1.0), a_body(2.0)]);
        let (first, count) = crate::testing::bodies().unwrap();
        let filter = crate::testing::collision_filter().unwrap();
        let base = game_image();
        let set = |at: usize, v: usize| unsafe { *(at as *mut usize) = v };
        set(phys + 8, world);
        set(world + hknp::BODIES, first);
        set(world + hknp::BODY_COUNT, count as usize);
        set(world + 0xb00, 0x1111_2222_3333);
        set(global + 0xc0, filter);
        set(base + hknp::QUERY_GLOBAL, global);
        GAME_IMAGE.set(base);

        // A hit: its point and body, by the query the game makes.
        set_world(&[floor(0.0).on_body(2)]);
        let (o, d) = (Vec3::new(1.0, 5.0, 2.0), Vec3::new(0.0, -10.0, 4.0));
        let hit = cast_ray_body(o, d, 0x1234).unwrap();
        assert!(hit.point.abs_diff_eq(Vec3::new(1.0, 0.0, 4.0), 1e-5) && hit.body == 2, "{hit:?}");
        let owner = main_player().unwrap() as *const _ as usize;
        let asked = ASKED.get();
        assert_eq!((asked.world, asked.ignored, asked.collectors), (world, owner, 0));
        let q = |at: usize| asked.query[at / 4];
        let q2 = |at: usize| q(at) as usize | (q(at + 4) as usize) << 32;
        let q4 = |at: usize| [0, 4, 8, 12].map(|i| f32::from_bits(q(at + i)));
        assert_eq!((q2(0), q2(8), q(0x10) & 0xffff, q(0x14), q2(0x18)), (0x1111_2222_3333, filter, 0xffff, 0x1234, owner));
        assert_eq!((q4(0x30), q4(0x40)), ([1.0, 5.0, 2.0, 0.0], [0.0, -10.0, 4.0, 0.25]));
        assert_eq!(q4(0x50), [1.0e30, -0.1, 0.25, 4.0], "1/0 as the game has it");
        // Nothing there.
        assert!(cast_ray_body(o, -d, RAY_FILTER_MAP).is_none() && ASKED.get().collectors == 0);

        // The bodies and the filter.
        assert_eq!((bodies().unwrap().count(), collision_filter()), (3, Some(filter)));
        let p = body_pose(1).unwrap();
        assert!(p.pos == Vec3::X && p.rot.abs_diff_eq(turn, 1e-5) && !p.moving);
        assert!(body_pose(3).is_none() && body_pose(NO_BODY).is_none());

        // The pieces that aren't there while the game loads: the point alone
        // for a ray, no bodies.
        let alone = Some(BodyHit { point: hit.point, body: NO_BODY });
        with_word(phys + 8, 0, || {
            assert_eq!(cast_ray_body(o, d, RAY_FILTER_MAP), alone);
            assert!(bodies().is_none() && body_pose(1).is_none());
        });
        with_word(base + hknp::QUERY_GLOBAL, 0, || {
            assert_eq!(cast_ray_body(o, d, RAY_FILTER_MAP), alone);
            assert!(collision_filter().is_none());
        });
        with_word(global + 0xc0, 0, || assert!(collision_filter().is_none()));
        with_word(world + hknp::BODIES, 0, || assert!(bodies().is_none() && body_pose(1).is_none()));
        for count in [0, u32::MAX as usize, 5_000_000] {
            with_word(world + hknp::BODY_COUNT, count, || assert!(bodies().is_none(), "{count} bodies"));
        }
        with_word(world + hknp::BODY_COUNT, u32::MAX as usize, || assert!(body_pose(1).is_none()));
        let none = || assert!(cast_ray_body(o, d, RAY_FILTER_MAP).is_none() && bodies().is_none() && body_pose(1).is_none());
        with_word(&havok.phys_world as *const _ as usize, 0, none);
        let player = &world_chr_man().unwrap().main_player as *const _ as usize;
        with_word(player, 0, || assert!(cast_ray_body(o, d, RAY_FILTER_MAP).is_none()));
        // Another build of the game: one function isn't what it was.
        crate::log::take_lines();
        with_word(base + hknp::COLLECTOR_IGNORE, 0x90, || {
            assert_eq!(cast_ray_body(o, d, RAY_FILTER_MAP), alone);
            assert!(bodies().is_none() && body_pose(1).is_none() && collision_filter().is_none());
        });
        assert!(crate::log::take_lines()[0].starts_with("hknp: the function at 0xc5b0a0 isn't the expected one"));
        g.without::<CSHavokMan>();
        none();
        GAME_IMAGE.set(0);
        set_havok(&[]);
    }

    #[test]
    fn no_hit_no_normal() {
        set_world(&[]);
        assert!(cast_ray_with_normal(Vec3::ZERO, Vec3::Y, 10.0, RAY_FILTER_MAP).is_none());
    }
}
