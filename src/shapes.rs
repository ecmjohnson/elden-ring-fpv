//! The game's collision meshes, read from its Havok world in memory: what
//! `mesh.rs` hands to libfpv as triangles.
//!
//! What is where (eldenring.exe 2.7.2.0, checked against the game's own rays:
//! the same hits to 1 cm):
//! - a body (`game::Bodies`): its shape and its layer;
//! - a shape: hknpShape, its type at +0x1a. The map's are compressed meshes
//!   (type 9), their data at +0x48; the rest (boxes, capsules, cylinders,
//!   convex hulls, compounds) are left to the rays (`rays.rs`);
//! - the mesh data: a hkcdStaticMeshTree ([`Tree`]), its bounds at +0x30, its
//!   arrays from +0x60;
//! - the game's CSCollisionFilter: 16 bytes per layer from +0x20, a bit for
//!   each layer it collides with. A ray's filter has its layer (0x58 for
//!   the map's rays).
//!
//! The game frees shapes as maps unload, so they are copied on its thread
//! and decoded from the copy. Every read is a ReadProcessMemory of the game's
//! own process: an address that isn't there (any more) is nothing found, not
//! a crash, and it costs a microsecond (asking VirtualQuery first takes
//! milliseconds in the game).

#[cfg(feature = "debug-tools")]
pub mod debug;

use std::ffi::c_void;
use std::mem::{MaybeUninit, size_of};

use glam::Vec3;
use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows::Win32::System::Threading::GetCurrentProcess;

use crate::game;

/// Memory that is any value of itself whatever its bytes are.
///
/// # Safety
/// Only for types with no invalid bit pattern.
pub unsafe trait Plain: Copy {}
unsafe impl Plain for u8 {}
unsafe impl Plain for u16 {}
unsafe impl Plain for u32 {}
unsafe impl Plain for u64 {}
unsafe impl Plain for u128 {}
unsafe impl Plain for usize {}
unsafe impl Plain for i32 {}
unsafe impl Plain for i64 {}
unsafe impl Plain for f32 {}
unsafe impl<T: Plain, const N: usize> Plain for [T; N] {}

/// `len` bytes at `addr` of this process into `to`; false unless all of them
/// could be read.
pub(crate) fn read(addr: usize, to: *mut c_void, len: usize) -> bool {
    unsafe { ReadProcessMemory(GetCurrentProcess(), addr as *const c_void, to, len, None) }.is_ok()
}

/// What is at `addr`; None if that can't be read.
pub(crate) fn get<T: Plain>(addr: usize) -> Option<T> {
    let mut v = MaybeUninit::<T>::uninit();
    read(addr, v.as_mut_ptr() as *mut c_void, size_of::<T>()).then(|| unsafe { v.assume_init() })
}

/// An hkArray: where its elements are, how many, and its capacity (with
/// flags in the top two bits).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(C)]
pub(crate) struct HkArray {
    pub at: usize,
    pub len: i32,
    pub cap: u32,
}
unsafe impl Plain for HkArray {}

impl HkArray {
    /// Its elements (at most `max`: more is no array).
    fn copy<T: Plain>(&self, max: usize) -> Option<Vec<T>> {
        let n = usize::try_from(self.len).ok().filter(|n| *n <= max && *n <= (self.cap & 0x3fff_ffff) as usize)?;
        let mut v = Vec::with_capacity(n);
        if n > 0 {
            if !read(self.at, v.as_mut_ptr() as *mut c_void, n * size_of::<T>()) {
                return None;
            }
            unsafe { v.set_len(n) };
        }
        Some(v)
    }
}

/// hknpShapeType: a compressed mesh.
pub(crate) const COMPRESSED_MESH: u8 = 9;
pub(crate) const SHAPE_TYPE: usize = 0x1a;
pub(crate) const SHAPE_DATA: usize = 0x48;
pub(crate) const FILTER_LAYERS: usize = 0x20;

pub type Tri = [Vec3; 3];

/// The layers the game lets the map's rays hit, a bit each.
pub fn map_layers() -> Option<u128> {
    get(game::collision_filter()? + FILTER_LAYERS + (game::RAY_FILTER_MAP & 0x7f) as usize * 16)
}

/// A mesh's data in memory (hkcdStaticMeshTree).
#[derive(Clone, Copy)]
#[repr(C)]
pub(crate) struct Data {
    pub head: [u64; 6],
    pub bounds: [f32; 8],
    pub more: [u64; 2],
    pub sections: HkArray,
    pub primitives: HkArray,
    pub shared_index: HkArray,
    pub packed: HkArray,
    pub shared: HkArray,
}
unsafe impl Plain for Data {}
const _: () = assert!(size_of::<Data>() == 0xb0);

/// Which mesh a shape is: another one at the same address, once the game
/// has freed the first, has other data or other bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Key {
    shape: usize,
    data: usize,
    primitives: HkArray,
    bounds: [u32; 8],
}

/// A mesh shape of the game's: which one, and its bounds (in its own
/// coordinates). Its triangles once it is copied.
#[derive(Clone, Copy)]
pub struct Mesh {
    pub key: Key,
    pub lo: Vec3,
    pub hi: Vec3,
    data: Data,
}

impl Mesh {
    /// The mesh `shape` is; None for any other kind of shape.
    pub fn of(shape: usize) -> Option<Mesh> {
        let s: [u8; SHAPE_DATA + 8] = get(shape)?;
        if s[SHAPE_TYPE] != COMPRESSED_MESH {
            return None;
        }
        let at = usize::from_le_bytes(s[SHAPE_DATA..].try_into().unwrap());
        let data: Data = get(at)?;
        let b = data.bounds;
        let (lo, hi) = (Vec3::new(b[0], b[1], b[2]), Vec3::new(b[4], b[5], b[6]));
        (lo.is_finite() && hi.is_finite() && lo.cmple(hi).all()).then_some(Mesh {
            key: Key { shape, data: at, primitives: data.primitives, bounds: b.map(f32::to_bits) },
            lo,
            hi,
            data,
        })
    }

    /// Everything its triangles are made of. None unless all of it fits.
    pub fn copy(&self) -> Option<Tree> {
        let d = &self.data;
        let t = Tree {
            bounds: d.bounds,
            sections: d.sections.copy(1 << 16)?,
            primitives: d.primitives.copy(1 << 22)?,
            shared_index: d.shared_index.copy(1 << 22)?,
            packed: d.packed.copy(1 << 22)?,
            shared: d.shared.copy(1 << 22)?,
        };
        let fits = t.sections.iter().all(|s| {
            s.first_packed as usize + s.packed as usize <= t.packed.len()
                && s.first_primitive as usize + s.primitives as usize <= t.primitives.len()
                && s.first_shared as usize <= t.shared_index.len()
        });
        // (Every primitive is some section's.)
        let all: usize = t.sections.iter().map(|s| s.primitives as usize).sum();
        (fits && all == t.primitives.len()).then_some(t)
    }
}

/// A part of a mesh, with vertices of its own quantised in its own bounds
/// (hkcdStaticMeshTree's section).
#[derive(Clone, Copy)]
#[repr(C)]
pub(crate) struct Section {
    pub nodes: [u64; 2],
    pub bounds: [f32; 8],
    /// Offset and scale of its packed vertices.
    pub codec: [f32; 6],
    /// Where its own begin in the tree's arrays.
    pub first_packed: u32,
    pub first_shared: u32,
    pub first_primitive: u32,
    pub first_run: u32,
    pub packed: u8,
    pub primitives: u8,
    pub rest: [u8; 6],
}
unsafe impl Plain for Section {}
const _: () = assert!(size_of::<Section>() == 0x60);

/// What the game leaves in the place of a primitive it took out of a mesh.
pub(crate) const TAKEN_OUT: [u8; 4] = [0xde, 0xad, 0xde, 0xad];

/// The copy of a mesh.
pub struct Tree {
    bounds: [f32; 8],
    sections: Vec<Section>,
    /// Four vertices each: a quad, or a triangle with the last one twice.
    /// A section's packed ones first, then shared ones.
    primitives: Vec<[u8; 4]>,
    shared_index: Vec<u16>,
    /// 11, 11 and 10 bits, in the section's codec.
    packed: Vec<u32>,
    /// 21, 21 and 22 bits, over the mesh's bounds.
    shared: Vec<u64>,
}

impl Tree {
    fn shared(&self, i: usize) -> Option<Vec3> {
        let v = *self.shared.get(*self.shared_index.get(i)? as usize)?;
        let b = &self.bounds;
        let f = |bits: u64, max: u64, ax: usize| b[ax] + (bits & max) as f32 / max as f32 * (b[ax + 4] - b[ax]);
        Some(Vec3::new(f(v, 0x1f_ffff, 0), f(v >> 21, 0x1f_ffff, 1), f(v >> 42, 0x3f_ffff, 2)))
    }

    /// Its triangles, in the shape's own coordinates. None when a primitive
    /// has a vertex that isn't there: this is no mesh as known here, and
    /// one with holes in it would let the drone through.
    pub fn triangles(&self) -> Option<Vec<Tri>> {
        let mut out = Vec::with_capacity(self.primitives.len() * 2);
        for s in &self.sections {
            let vertex = |i: u8| -> Option<Vec3> {
                if i >= s.packed {
                    return self.shared(s.first_shared as usize + (i - s.packed) as usize);
                }
                let (v, c) = (self.packed[s.first_packed as usize + i as usize], &s.codec);
                let f = |bits: u32, ax: usize| bits as f32 * c[ax + 3] + c[ax];
                Some(Vec3::new(f(v & 0x7ff, 0), f(v >> 11 & 0x7ff, 1), f(v >> 22, 2)))
            };
            let first = s.first_primitive as usize;
            for p in &self.primitives[first..first + s.primitives as usize] {
                if *p == TAKEN_OUT {
                    continue;
                }
                let (a, b, c) = (vertex(p[0])?, vertex(p[1])?, vertex(p[2])?);
                out.push([a, b, c]);
                if p[2] != p[3] {
                    out.push([a, c, vertex(p[3])?]);
                }
            }
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{MeshShape, set_layers};

    /// A quad and a triangle, their corners on the packed vertices' grid.
    fn corner() -> Vec<Tri> {
        let (a, b, c, d) = (Vec3::ZERO, Vec3::X * 2.0, Vec3::new(2.0, 0.0, 2.0), Vec3::Z * 2.0);
        vec![[a, b, c], [a, c, d], [a, b, Vec3::Y * 2.0]]
    }

    /// The same triangles, to what the vertices' few bits hold.
    fn same(got: &[Tri], want: &[Tri]) {
        assert_eq!(got.len(), want.len());
        for (g, w) in got.iter().zip(want) {
            for (p, q) in g.iter().zip(w) {
                assert!(p.abs_diff_eq(*q, 0.01), "{g:?} is not {w:?}");
            }
        }
    }

    #[test]
    fn a_mesh_in_the_games_layout_gives_its_triangles_back() {
        let m = MeshShape::new(&corner());
        let mesh = Mesh::of(m.address()).unwrap();
        assert_eq!((mesh.lo, mesh.hi), (Vec3::ZERO, Vec3::splat(2.0)));
        same(&mesh.copy().unwrap().triangles().unwrap(), &corner());
    }

    #[test]
    fn a_mesh_damaged_anywhere_is_none_or_another_but_no_panic() {
        let tris: Vec<Tri> = (0..300).map(|i| [Vec3::X * i as f32, Vec3::X * (i as f32 + 1.0), Vec3::new(i as f32, 0.0, (i % 5) as f32 + 1.0)]).collect();
        let mut dice = crate::testing::Dice::new(2);
        let mut seen = [0u32; 3];
        for _ in 0..4000 {
            let mut m = MeshShape::new(&tris);
            for _ in 0..=dice.below(3) {
                let bits = 1u8 << dice.below(8);
                // Its arrays' numbers, a section, a primitive, or an index: as
                // if the game were freeing it, or this were no mesh at all.
                // SAFETY: plain numbers, all their bytes ours.
                let bytes = |at: *mut u8, len: usize| unsafe { std::slice::from_raw_parts_mut(at, len) };
                let part = match dice.below(4) {
                    0 => bytes(&raw mut m.data.sections as *mut u8, size_of::<Data>() - std::mem::offset_of!(Data, sections)),
                    1 => bytes(m.sections.as_mut_ptr() as *mut u8, m.sections.len() * size_of::<Section>()),
                    2 => bytes(m.primitives.as_mut_ptr() as *mut u8, m.primitives.len() * 4),
                    _ => bytes(m.shared_index.as_mut_ptr() as *mut u8, m.shared_index.len() * 2),
                };
                let at = dice.below(part.len());
                part[at] ^= bits;
            }
            // Read as the mod does it: which mesh, its copy, its triangles.
            let kind = match Mesh::of(m.address()).map(|k| k.copy().map(|t| t.triangles())) {
                Some(Some(Some(_))) => 0,
                Some(Some(None)) => 1,
                _ => 2,
            };
            seen[kind] += 1;
        }
        assert!(seen.iter().all(|n| *n > 50), "each came up: {seen:?}");
    }

    #[test]
    fn a_mesh_of_many_sections_keeps_every_triangle() {
        // More than a section's 255 primitives; some vertices are the
        // section's own, some shared between sections.
        let tris: Vec<Tri> = (0..700)
            .map(|i| {
                let p = Vec3::new((i % 30) as f32, (i % 7) as f32 * 0.5, (i / 30) as f32);
                [p, p + Vec3::X, p + Vec3::Z]
            })
            .collect();
        let m = MeshShape::new(&tris);
        assert!(m.sections.len() > 2 && !m.shared.is_empty());
        same(&Mesh::of(m.address()).unwrap().copy().unwrap().triangles().unwrap(), &tris);
    }

    #[test]
    fn a_mesh_with_no_shared_vertices_is_one_too() {
        // Every corner the section's own: the arrays of shared ones empty,
        // and where they would be is nowhere.
        let mut m = MeshShape::new(&corner()[2..]);
        m.primitives[0] = [0, 1, 0, 0];
        for a in [&mut m.data.shared_index, &mut m.data.shared] {
            *a = HkArray { at: 0, len: 0, cap: 0x8000_0000 };
        }
        m.sections[0].first_shared = 0;
        assert_eq!(Mesh::of(m.address()).unwrap().copy().unwrap().triangles().unwrap().len(), 1);
    }

    #[test]
    fn a_primitive_the_game_took_out_is_no_triangle() {
        let mut m = MeshShape::new(&corner());
        m.primitives[0] = TAKEN_OUT;
        // (The first one is a quad: two triangles.)
        same(&Mesh::of(m.address()).unwrap().copy().unwrap().triangles().unwrap(), &corner()[2..]);
    }

    #[test]
    fn a_primitive_with_a_vertex_that_isnt_there_makes_it_no_mesh() {
        for at in 0..4 {
            let mut m = MeshShape::new(&corner());
            m.primitives[1] = [0, 1, 2, 2];
            m.primitives[1][at] = 250;
            assert!(Mesh::of(m.address()).unwrap().copy().unwrap().triangles().is_none(), "corner {at}");
        }
        // A shared vertex whose index points past them.
        let mut m = MeshShape::new(&corner());
        assert!(!m.shared_index.is_empty());
        m.shared_index.iter_mut().for_each(|i| *i = 9999);
        assert!(Mesh::of(m.address()).unwrap().copy().unwrap().triangles().is_none());
    }

    #[test]
    fn other_shapes_and_shapes_that_are_gone_are_no_meshes() {
        let mut m = MeshShape::new(&corner());
        m.shape[SHAPE_TYPE] = 6;
        assert!(Mesh::of(m.address()).is_none(), "a box");
        m.shape[SHAPE_TYPE] = COMPRESSED_MESH;
        m.shape[SHAPE_DATA..SHAPE_DATA + 8].copy_from_slice(&0x10_0000_0000usize.to_le_bytes());
        assert!(Mesh::of(m.address()).is_none(), "its data freed");
        assert!(Mesh::of(0).is_none() && Mesh::of(0x10_0000_0000).is_none());
    }

    #[test]
    fn bounds_that_are_none_make_no_mesh() {
        for (at, v) in [(0, f32::NAN), (0, 5.0), (5, f32::INFINITY)] {
            let mut m = MeshShape::new(&corner());
            m.data.bounds[at] = v;
            assert!(Mesh::of(m.address()).is_none(), "bounds[{at}] = {v}");
        }
    }

    #[test]
    fn arrays_that_dont_fit_are_not_copied() {
        fn broken(f: impl Fn(&mut MeshShape)) -> bool {
            let mut m = MeshShape::new(&corner());
            f(&mut m);
            Mesh::of(m.address()).unwrap().copy().is_none()
        }
        assert!(!broken(|_| {}));
        assert!(broken(|m| m.data.primitives.len = -1), "a negative count");
        assert!(broken(|m| m.data.primitives.cap = 1), "more than its capacity");
        assert!(broken(|m| (m.data.sections.len, m.data.sections.cap) = (1 << 20, 1 << 20)), "more than there can be");
        let freed = 0x10_0000_0000;
        assert!(broken(move |m| m.data.packed.at = freed), "freed");
        assert!(broken(move |m| m.data.shared_index.at = freed) && broken(move |m| m.data.shared.at = freed));
        assert!(broken(|m| m.sections[0].first_packed = 1000), "vertices past the end");
        assert!(broken(|m| m.sections[0].first_primitive = 1000), "primitives past the end");
        assert!(broken(|m| m.sections[0].first_shared = 1000), "shared vertices past the end");
        assert!(broken(|m| m.sections[0].primitives -= 1), "a primitive of no section");
    }

    #[test]
    fn an_array_of_the_games_is_copied_or_not_at_all() {
        let v = [1u32, 2, 3];
        let copied = |at: usize, len: i32, max: usize| HkArray { at, len, cap: 3 | 0x8000_0000 }.copy::<u32>(max);
        let at = v.as_ptr() as usize;
        assert_eq!((copied(at, 3, 3), copied(at, 1, 3), copied(0, 0, 3)), (Some(v.to_vec()), Some(vec![1]), Some(vec![])));
        assert!([copied(at, 3, 2), copied(at, 4, 9), copied(at, -1, 9), copied(0, 3, 9), copied(0x10_0000_0000, 3, 9)].iter().all(|c| c.is_none()));
    }

    #[test]
    fn another_mesh_at_the_same_address_is_another_one() {
        let (a, b) = (MeshShape::new(&corner()), MeshShape::new(&corner()[..1]));
        let mut m = MeshShape::new(&corner());
        let first = Mesh::of(m.address()).unwrap().key;
        assert_eq!(first, Mesh::of(m.address()).unwrap().key);
        assert_ne!(Mesh::of(a.address()).unwrap().key, Mesh::of(b.address()).unwrap().key);
        // The game put other data where the first mesh was.
        m.data.primitives = b.data.primitives;
        assert_ne!(first, Mesh::of(m.address()).unwrap().key);
        // Even with every array where and as long as the first's.
        let mut m = MeshShape::new(&corner());
        let first = Mesh::of(m.address()).unwrap().key;
        m.data.bounds[4] = 2.5;
        assert_ne!(first, Mesh::of(m.address()).unwrap().key);
    }

    #[test]
    fn the_layers_come_from_the_games_filter() {
        assert_eq!(map_layers(), None, "no game");
        set_layers(Some(1 << 3 | 1 << 77));
        assert_eq!(map_layers(), Some(1 << 3 | 1 << 77));
        set_layers(None);
    }
}
