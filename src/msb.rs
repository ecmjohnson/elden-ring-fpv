//! The game's map files (MSB) as it keeps them in memory, read for what the
//! mod needs from them: the spirit springs (MountJump regions), and in
//! debug-tools builds the floors that make the game load a legacy dungeon
//! (connect collisions, connection regions: how the built-in doors were
//! found) and the dumps.
//!
//! The MsbRepository holds one MsbFileCap per loaded map. Each points at
//! the file's bytes ("MSB " magic) somewhere after its FD4FileCap; the
//! layout of the parts and regions is the MSBE one documented by
//! SoulsFormats. The game turns some offsets into pointers when it loads a
//! file, so every offset read here is taken as either.
//!
//! Every read goes through `rd` (ReadProcessMemory of the game's own
//! process): a wrong guess at a layout must not take the game down.

use eldenring::cs::{BlockId, MsbRepository};
#[cfg(feature = "debug-tools")]
use eldenring::cs::CSWorldGeomMan;
use glam::Vec3;

use crate::shapes::Plain;

#[cfg(feature = "debug-tools")]
use crate::log;

/// Windows' pages, bytes.
const PAGE: usize = 0x1000;

/// The range `addr..addr + len` can be read: a byte of each of its pages can.
pub fn readable(addr: usize, len: usize) -> bool {
    if !(0x10000..=0x7fff_ffff_0000).contains(&addr) || len == 0 {
        return false;
    }
    let pages = (addr / PAGE + 1..=(addr + len - 1) / PAGE).map(|p| p * PAGE);
    std::iter::once(addr).chain(pages).all(|a| rd::<u8>(a).is_some())
}

/// What is at `addr`; None if that can't be read. Windows copies it, in about
/// a microsecond: asking it first what can be read there (VirtualQuery) takes
/// it 4 to 9 ms in the game, as it measures the whole region around it.
pub fn rd<T: Plain>(addr: usize) -> Option<T> {
    crate::shapes::get(addr)
}

/// The `n` numbers from `addr` on; None if not all can be read.
fn rds(addr: usize, n: usize) -> Option<Vec<i64>> {
    let mut v = vec![0i64; n];
    crate::shapes::read(addr, v.as_mut_ptr() as *mut _, n * 8).then_some(v)
}

/// A UTF-16 string, at most 96 characters.
pub fn wstr(addr: usize) -> Option<String> {
    let mut s = Vec::new();
    // All at once, unless what can be read ends before that.
    let all = rd::<[u16; 96]>(addr);
    for i in 0..96 {
        let c = match &all {
            Some(all) => all[i],
            None => rd(addr + i * 2)?,
        };
        if c == 0 {
            return Some(String::from_utf16_lossy(&s));
        }
        s.push(c);
    }
    Some(String::from_utf16_lossy(&s))
}

/// An offset from `base` as the file has it, or the pointer the game made
/// of it.
fn resolve(base: usize, v: i64) -> Option<usize> {
    if v <= 0 {
        None
    } else if (v as u64) < 0x1000_0000 {
        Some(base + v as usize)
    } else {
        Some(v as usize)
    }
}

/// One list of an MSB ("PARTS_PARAM_ST"...): its entries' addresses.
pub struct Param {
    pub name: String,
    pub entries: Vec<usize>,
}

/// The lists of the MSB at `base` (MODEL, EVENT, POINT, ROUTE, LAYER,
/// PARTS).
pub fn params(base: usize) -> Vec<Param> {
    let mut out = Vec::new();
    let mut p = base + 0x10;
    for _ in 0..12 {
        let Some(count) = rd::<i32>(p + 4) else { break };
        if !(1..=100_000).contains(&count) {
            break;
        }
        let name = rd::<i64>(p + 8).and_then(|v| resolve(base, v)).and_then(wstr).unwrap_or_default();
        // Its entries, then the next list.
        let Some(mut at) = rds(p + 16, count as usize) else { break };
        let next = at.pop().unwrap();
        out.push(Param { name, entries: at.into_iter().filter_map(|v| resolve(base, v)).collect() });
        match resolve(base, next) {
            Some(next) if next != p => p = next,
            _ => break,
        }
    }
    out
}

/// A part entry (MSBE layout).
#[cfg(feature = "debug-tools")]
pub struct Part {
    pub name: String,
    pub kind: u32,
    pub model: i32,
    /// Map-local.
    pub pos: Vec3,
    pub type_data: Option<usize>,
}

#[cfg(feature = "debug-tools")]
pub fn part(e: usize) -> Option<Part> {
    let name = rd::<i64>(e).and_then(|v| resolve(e, v)).and_then(wstr)?;
    let p: [f32; 3] = rd(e + 0x20)?;
    Some(Part {
        name,
        kind: rd(e + 0x0C)?,
        model: rd(e + 0x14)?,
        pos: Vec3::from_array(p),
        type_data: rd::<i64>(e + 0x68).and_then(|v| resolve(e, v)),
    })
}

/// A region entry (MSBE layout).
pub struct Region {
    #[cfg(feature = "debug-tools")]
    pub name: String,
    pub kind: u32,
    pub shape: u32,
    /// Map-local.
    pub pos: Vec3,
    pub shape_data: Option<usize>,
    pub type_data: Option<usize>,
}

/// A region entry's start: its name, kind, shape and position.
#[repr(C)]
#[derive(Clone, Copy)]
struct RegionHead {
    name: i64,
    kind: u32,
    _0c: u32,
    shape: u32,
    pos: [f32; 3],
}
// SAFETY: numbers only.
unsafe impl Plain for RegionHead {}
const _: () = assert!(std::mem::size_of::<RegionHead>() == 0x20 && std::mem::offset_of!(RegionHead, pos) == 0x14);

pub fn region(e: usize) -> Option<Region> {
    let h: RegionHead = rd(e)?;
    // Read in every build: an entry without a readable name is no region.
    let _name = resolve(e, h.name).and_then(wstr)?;
    Some(Region {
        #[cfg(feature = "debug-tools")]
        name: _name,
        kind: h.kind,
        shape: h.shape,
        pos: Vec3::from_array(h.pos),
        shape_data: rd::<i64>(e + 0x48).and_then(|v| resolve(e, v)),
        type_data: rd::<i64>(e + 0x58).and_then(|v| resolve(e, v)),
    })
}

/// Test (`set dump_doors 1`): log the asset under the character whenever a
/// door visit makes the game load its dungeon.
#[cfg(feature = "debug-tools")]
pub static DUMP_DOORS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(feature = "debug-tools")]
pub const PART_COLLISION: u32 = 5;
#[cfg(feature = "debug-tools")]
pub const PART_CONNECT_COLLISION: u32 = 11;
#[cfg(feature = "debug-tools")]
pub const REGION_CONNECTION: u32 = 21;
pub const REGION_MOUNT_JUMP: u32 = 46;
#[cfg(feature = "debug-tools")]
pub const REGION_MOUNT_JUMP_FALL: u32 = 52;

/// The part record of a geometry instance (CSWorldGeomIns: info at +0x18,
/// its msb_parts_geom at +0x18 in it, the part pointer at +0x18 in that).
#[cfg(feature = "debug-tools")]
fn geom_part(geom: usize) -> Option<usize> {
    rd::<usize>(geom + 0x48).filter(|p| readable(*p, 0x70))
}

/// A map name as the repository has it ("m60_41_38_00").
fn parse_block(name: &str) -> Option<BlockId> {
    let parts: Vec<u8> = name.strip_prefix('m')?.split('_').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    let [a, b, r, i] = parts[..] else { return None };
    Some(BlockId::from_parts(a, b, r, i))
}

/// The loaded MSBs: (map, base address of the file's bytes). The
/// MsbFileCap keeps a pointer to them at +0x78 (exe 2.7.2.0).
pub fn loaded() -> Vec<(BlockId, usize)> {
    let Some(repo) = crate::game::instance::<MsbRepository>() else { return Vec::new() };
    let mut out = Vec::new();
    for cap in repo.res_cap_holder.entries() {
        let start = cap as *const _ as usize;
        let Some(block) = parse_block(&cap.file_cap.res_cap.name.to_string()) else { continue };
        let base = [0x78usize]
            .into_iter()
            .chain((0x60..0x100).step_by(8))
            .filter_map(|off| rd::<usize>(start + off))
            .find(|p| rd::<[u8; 4]>(*p) == Some(*b"MSB "));
        if let Some(b) = base {
            out.push((block, b));
        }
    }
    out
}

/// A spirit spring: a MountJump region (where Torrent jumps), map-local.
#[derive(Debug, Clone, Copy)]
pub struct Jump {
    pub pos: Vec3,
    pub radius: f32,
    /// How high Torrent jumps from it (metres, as the game has it).
    pub height: f32,
}

/// The MountJump regions of the MSB at `base`.
pub fn mount_jumps(base: usize) -> Vec<Jump> {
    let mut out = Vec::new();
    for p in params(base).iter().filter(|p| p.name.starts_with("POINT")) {
        for r in p.entries.iter().filter_map(|e| region(*e)).filter(|r| r.kind == REGION_MOUNT_JUMP) {
            let radius = if matches!(r.shape, 1..=3) { r.shape_data.and_then(rd::<f32>).unwrap_or(crate::springs::RADIUS) } else { crate::springs::RADIUS };
            let height = r.type_data.and_then(rd::<f32>).filter(|h| h.is_finite()).unwrap_or(30.0);
            out.push(Jump { pos: r.pos, radius, height });
        }
    }
    out
}

/// A connect collision: standing on collision `collision` of this map (a
/// `Hit` handle with that index) makes the game load `target`.
#[cfg(feature = "debug-tools")]
#[derive(Debug, Clone, Copy)]
pub struct Connect {
    pub collision: i32,
    pub target: BlockId,
}

#[cfg(feature = "debug-tools")]
pub fn connects(base: usize) -> Vec<Connect> {
    let mut out = Vec::new();
    for p in params(base).iter().filter(|p| p.name.starts_with("PARTS")) {
        for q in p.entries.iter().filter_map(|e| part(*e)).filter(|q| q.kind == PART_CONNECT_COLLISION) {
            let Some(t) = q.type_data else { continue };
            let (Some(collision), Some(m)) = (rd::<i32>(t), rd::<[u8; 4]>(t + 4)) else { continue };
            if collision >= 0 {
                out.push(Connect { collision, target: BlockId::from_parts(m[0], m[1], m[2], 0) });
            }
        }
    }
    out
}

/// Test: the MsbRepository's first file caps as raw memory (what points
/// where), to find the file data from the repository.
#[cfg(feature = "debug-tools")]
fn probe_repository() {
    let Some(repo) = crate::game::instance::<MsbRepository>() else { return };
    for cap in repo.res_cap_holder.entries().take(2) {
        let start = cap as *const _ as usize;
        log!("msb: cap {} at {start:#x}", cap.file_cap.res_cap.name);
        for off in (0..0x100).step_by(8) {
            let Some(v) = rd::<usize>(start + off) else { break };
            let target = if readable(v, 16) { format!(" -> {}", hex(v, 16)) } else { String::new() };
            log!("msb:   +{off:#05x} {v:#018x}{target}");
        }
    }
}

#[cfg(feature = "debug-tools")]
fn hex(addr: usize, len: usize) -> String {
    (0..len).filter_map(|i| rd::<u8>(addr + i)).map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" ")
}

#[cfg(feature = "debug-tools")]
fn shape_text(r: &Region) -> String {
    let f = |i: usize| r.shape_data.and_then(|d| rd::<f32>(d + 4 * i)).unwrap_or(f32::NAN);
    match r.shape {
        0 => "point".into(),
        1 => format!("circle r {:.1}", f(0)),
        2 => format!("sphere r {:.1}", f(0)),
        3 => format!("cylinder r {:.1} h {:.1}", f(0), f(1)),
        4 => format!("rect {:.1} x {:.1}", f(0), f(1)),
        5 => format!("box {:.1} x {:.1} x {:.1}", f(0), f(1), f(2)),
        s => format!("shape {s}"),
    }
}

/// Test (`set dump_near`): the loaded maps' parts and regions within `r` m
/// of `at` (overworld coordinates): name, type, model, shape.
#[cfg(feature = "debug-tools")]
pub fn dump_near(at: Vec3, r: f32) {
    let mut n = 0;
    let legacy = crate::maps::legacy_maps();
    for (id, base) in loaded() {
        let origin = if matches!(id.area(), 60 | 61) {
            Vec3::new(id.block() as f32 * 256.0, 0.0, id.region() as f32 * 256.0)
        } else if let Some(l) = legacy.iter().find(|l| l.block.0 == id.0) {
            l.origin
        } else {
            log!("near: {}: no place in the overworld", crate::maps::name(id));
            continue;
        };
        let name = crate::maps::name(id);
        for p in params(base) {
            if p.name.starts_with("PARTS") {
                for q in p.entries.iter().filter_map(|e| part(*e)) {
                    let g = origin + q.pos;
                    if (g - at).length() <= r {
                        n += 1;
                        log!("near: {name} part {} type {} model {} at {g:.1?} ({:.1} m)", q.name, q.kind, q.model, (g - at).length());
                    }
                }
            } else if p.name.starts_with("POINT") {
                for q in p.entries.iter().filter_map(|e| region(*e)) {
                    let g = origin + q.pos;
                    if (g - at).length() <= r {
                        n += 1;
                        log!("near: {name} region {} type {} {} at {g:.1?} ({:.1} m)", q.name, q.kind, shape_text(&q), (g - at).length());
                    }
                }
            }
        }
    }
    log!("near: {n} parts and regions within {r:.0} m of {at:.1?}");
}

/// Test (`set dump_msb 1`): every loaded MSB's lists, its connect
/// collisions, connection regions and MountJump regions; with `verbose`,
/// the first entries of each list in hex too (to check the layout).
#[cfg(feature = "debug-tools")]
pub fn dump(verbose: bool) {
    if verbose {
        probe_repository();
    }
    let msbs = loaded();
    log!("msb: {} found", msbs.len());
    for (id, base) in msbs {
        let name = crate::maps::name(id);
        let ps = params(base);
        log!("msb: {name} at {base:#x}: {}", ps.iter().map(|p| format!("{} {}", p.name, p.entries.len())).collect::<Vec<_>>().join(", "));
        for p in &ps {
            if verbose {
                for &e in p.entries.iter().take(2) {
                    log!("msb:   {} entry {e:#x}: {}", p.name, hex(e, 0x70));
                }
            }
            if p.name.starts_with("PARTS") {
                let parts: Vec<Part> = p.entries.iter().filter_map(|e| part(*e)).collect();
                let collisions: Vec<&Part> = parts.iter().filter(|q| q.kind == PART_COLLISION).collect();
                let mut kinds: Vec<(u32, usize)> = Vec::new();
                for q in &parts {
                    match kinds.iter_mut().find(|k| k.0 == q.kind) {
                        Some(k) => k.1 += 1,
                        None => kinds.push((q.kind, 1)),
                    }
                }
                log!("msb:   parts by type {kinds:?}");
                if verbose {
                    for q in parts.iter().take(3) {
                        log!("msb:   part {} type {} model {} at {:.1?}", q.name, q.kind, q.model, q.pos);
                    }
                }
                for q in parts.iter().filter(|q| q.kind == PART_CONNECT_COLLISION) {
                    let Some(t) = q.type_data else { continue };
                    let idx: i32 = rd(t).unwrap_or(-1);
                    let map: [u8; 4] = rd(t + 4).unwrap_or([255; 4]);
                    let col = usize::try_from(idx).ok().and_then(|i| collisions.get(i));
                    log!(
                        "msb:   connect {} -> m{:02}_{:02}_{:02}_{:02}: collision {idx} {} at {:.1?} (part at {:.1?}; type data {})",
                        q.name,
                        map[0],
                        map[1],
                        map[2],
                        map[3],
                        col.map(|c| c.name.as_str()).unwrap_or("?"),
                        col.map(|c| c.pos).unwrap_or(Vec3::NAN),
                        q.pos,
                        hex(t, 16)
                    );
                }
            }
            if p.name.starts_with("POINT") {
                let regions: Vec<Region> = p.entries.iter().filter_map(|e| region(*e)).collect();
                let mut kinds: Vec<(u32, usize)> = Vec::new();
                for r in &regions {
                    match kinds.iter_mut().find(|k| k.0 == r.kind) {
                        Some(k) => k.1 += 1,
                        None => kinds.push((r.kind, 1)),
                    }
                }
                log!("msb:   regions by type {kinds:?}");
                for r in regions.iter().filter(|r| [REGION_CONNECTION, REGION_MOUNT_JUMP, REGION_MOUNT_JUMP_FALL].contains(&r.kind)) {
                    log!(
                        "msb:   region {} type {} at {:.1?}, {}; type data {}",
                        r.name,
                        r.kind,
                        r.pos,
                        shape_text(r),
                        r.type_data.map(|t| hex(t, 16)).unwrap_or_default()
                    );
                }
            }
        }
    }
}

/// Test (`set dump_hit 1`): the asset whose collision the character stands
/// on (a HitGeom handle), by its index in its map's geometry.
#[cfg(feature = "debug-tools")]
pub fn dump_hit(hit: u64) {
    let sel = hit as u32;
    if sel >> 28 != 8 {
        log!("msb: hit {hit:#x} is not an asset's collision (type {})", sel >> 28);
        return;
    }
    let block = BlockId((hit >> 32) as i32);
    let index = sel & 0xF_FFFF;
    let Some(man) = crate::game::instance::<CSWorldGeomMan>() else { return };
    let Some(data) = man.geom_block_data_by_id(&block) else {
        log!("msb: hit {hit:#x}: its map {block:?} has no geometry block");
        return;
    };
    log!("msb: hit {hit:#x} (type {}, index {index}) in a map with {} geometry instances", sel >> 28, data.geom_ins_vector.len());
    for g in data.geom_ins_vector.iter() {
        let addr = crate::game::addr_of_owned(g);
        let Some(sel_g) = rd::<u32>(addr + 8) else { continue };
        if sel_g & 0xF_FFFF != index {
            continue;
        }
        let p = geom_part(addr).and_then(part);
        log!(
            "msb:   geometry {addr:#x} selector {sel_g:#x}: part {} type {} model {} at {:.1?}; type data {}",
            p.as_ref().map(|p| p.name.as_str()).unwrap_or("?"),
            p.as_ref().map(|p| p.kind).unwrap_or(0),
            p.as_ref().map(|p| p.model).unwrap_or(-1),
            p.as_ref().map(|p| p.pos).unwrap_or(Vec3::NAN),
            p.as_ref().and_then(|p| p.type_data).map(|t| hex(t, 64)).unwrap_or_default()
        );
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A fake MSB in memory: one POINT list with the given regions, laid out
    /// as the game's (offsets from the file's start).
    pub(crate) struct Fake(pub(crate) Vec<u8>);

    impl Fake {
        pub(crate) fn new() -> Self {
            Fake(vec![0u8; 0x2000])
        }
        pub(crate) fn base(&self) -> usize {
            self.0.as_ptr() as usize
        }
        fn put<T: Copy>(&mut self, at: usize, v: T) {
            let n = std::mem::size_of::<T>();
            let bytes = unsafe { std::slice::from_raw_parts(&v as *const T as *const u8, n) };
            self.0[at..at + n].copy_from_slice(bytes);
        }
        fn wstr(&mut self, at: usize, s: &str) {
            for (i, c) in s.encode_utf16().chain(std::iter::once(0)).enumerate() {
                self.put(at + 2 * i, c);
            }
        }
        /// A region at `at`: kind, shape, position, shape data (a radius)
        /// and type data (a jump height).
        pub(crate) fn region(&mut self, at: usize, name_at: usize, kind: u32, shape: u32, pos: [f32; 3], radius: f32, height: f32) {
            // A region's offsets count from the region itself.
            self.wstr(name_at, "region");
            self.put(at, (name_at - at) as i64);
            self.put(at + 0x08, kind);
            self.put(at + 0x10, shape);
            self.put(at + 0x14, pos);
            self.put(at + 0x48, 0x100i64);
            self.put(at + 0x100, radius);
            self.put(at + 0x58, 0x110i64);
            self.put(at + 0x110, height);
        }
        /// The list at 0x10: its name and its entries (offsets from the
        /// file's start).
        pub(crate) fn list(&mut self, name: &str, entries: &[usize]) {
            self.wstr(0x1000, name);
            self.put(0x10 + 4, entries.len() as i32 + 1);
            self.put(0x10 + 8, 0x1000i64);
            for (i, e) in entries.iter().enumerate() {
                self.put(0x10 + 16 + 8 * i, *e as i64);
            }
            // the last slot: the next list (none)
            self.put(0x10 + 16 + 8 * entries.len(), 0i64);
        }
    }

    #[test]
    fn a_map_file_damaged_anywhere_gives_fewer_springs_or_others_but_no_panic() {
        let whole = || {
            let mut f = Fake::new();
            for (i, at) in [0x100, 0x400, 0x700].into_iter().enumerate() {
                f.region(at, 0x1100 + 0x40 * i, REGION_MOUNT_JUMP, 2, [i as f32, 0.0, 0.0], 5.0, 40.0);
            }
            f.list("POINT_PARAM_ST", &[0x100, 0x400, 0x700]);
            f
        };
        assert_eq!(mount_jumps(whole().base()).len(), 3);
        let mut dice = crate::testing::Dice::new(3);
        let (mut fewer, mut same) = (0, 0);
        for _ in 0..4000 {
            let mut f = whole();
            for _ in 0..=dice.below(4) {
                // Where something is: the list, a region, a name.
                let at = [0x10, 0x100, 0x400, 0x700, 0x1000, 0x1100][dice.below(6)] + dice.below(0x60);
                f.0[at] ^= 1 << dice.below(8);
            }
            let jumps = mount_jumps(f.base());
            assert!(jumps.iter().all(|j| j.height.is_finite()), "{jumps:?}");
            if jumps.len() < 3 { fewer += 1 } else { same += 1 }
        }
        assert!(fewer > 100 && same > 100, "{fewer}, {same}");
    }

    #[test]
    fn readable_knows_our_own_memory_and_not_low_addresses() {
        let v = vec![1u8; 64];
        assert!(readable(v.as_ptr() as usize, 64));
        assert!(!readable(0, 8));
        assert!(!readable(0x1000, 8));
        assert!(!readable(v.as_ptr() as usize, 0));
        assert!(!readable(0x7fff_ffff_ffff, 8));
    }

    #[test]
    fn rd_reads_unaligned_values() {
        let v: Vec<u8> = vec![0, 0x78, 0x56, 0x34, 0x12, 0];
        assert_eq!(rd::<u32>(v.as_ptr() as usize + 1), Some(0x1234_5678));
        assert_eq!(rd::<u32>(8), None);
    }

    #[test]
    fn wide_strings_end_at_nul_or_96_characters() {
        let mut f = Fake::new();
        f.wstr(0, "POINT_PARAM_ST");
        assert_eq!(wstr(f.base()).as_deref(), Some("POINT_PARAM_ST"));
        let long: String = "x".repeat(120);
        f.wstr(0x400, &long);
        assert_eq!(wstr(f.base() + 0x400).unwrap().len(), 96);
    }

    #[test]
    fn offsets_and_pointers_resolve() {
        assert_eq!(resolve(0x5000_0000, 0), None);
        assert_eq!(resolve(0x5000_0000, -8), None);
        assert_eq!(resolve(0x5000_0000, 0x40), Some(0x5000_0040));
        assert_eq!(resolve(0x5000_0000, 0x2_0000_0000), Some(0x2_0000_0000));
    }

    #[test]
    fn repository_names_parse_into_blocks() {
        assert_eq!(parse_block("m60_41_38_00").map(|b| b.0), Some(BlockId::from_parts(60, 41, 38, 0).0));
        assert!(parse_block("m60_41_38").is_none());
        assert!(parse_block("x60_41_38_00").is_none());
        assert!(parse_block("m60_41_38_zz").is_none());
    }

    #[test]
    fn lists_have_names_and_entries() {
        let mut f = Fake::new();
        f.list("POINT_PARAM_ST", &[0x200, 0x400]);
        let ps = params(f.base());
        assert_eq!(ps.len(), 1);
        assert_eq!(ps[0].name, "POINT_PARAM_ST");
        assert_eq!(ps[0].entries, vec![f.base() + 0x200, f.base() + 0x400]);
    }

    #[test]
    fn regions_read_kind_shape_and_position() {
        let mut f = Fake::new();
        f.region(0x200, 0x800, REGION_MOUNT_JUMP, 2, [1.0, 2.0, 3.0], 7.0, 55.0);
        let r = region(f.base() + 0x200).unwrap();
        assert_eq!((r.kind, r.shape), (REGION_MOUNT_JUMP, 2));
        assert_eq!(r.pos, Vec3::new(1.0, 2.0, 3.0));
        assert_eq!(r.shape_data, Some(f.base() + 0x300));
    }

    #[test]
    fn spirit_springs_are_the_mount_jump_regions() {
        let mut f = Fake::new();
        f.region(0x200, 0x800, REGION_MOUNT_JUMP, 2, [1.0, 2.0, 3.0], 7.0, 55.0);
        f.region(0x400, 0x840, 21, 2, [9.0, 9.0, 9.0], 3.0, 10.0);
        f.region(0x600, 0x880, REGION_MOUNT_JUMP, 0, [4.0, 5.0, 6.0], 99.0, f32::NAN);
        f.list("POINT_PARAM_ST", &[0x200, 0x400, 0x600]);
        let j = mount_jumps(f.base());
        assert_eq!(j.len(), 2);
        assert_eq!((j[0].pos, j[0].radius, j[0].height), (Vec3::new(1.0, 2.0, 3.0), 7.0, 55.0));
        // A point region has no radius; a jump height that isn't a number: 30 m.
        assert_eq!((j[1].radius, j[1].height), (crate::springs::RADIUS, 30.0));
    }

    #[test]
    fn springs_come_only_from_point_lists() {
        let mut f = Fake::new();
        f.region(0x200, 0x800, REGION_MOUNT_JUMP, 2, [1.0, 2.0, 3.0], 7.0, 55.0);
        f.list("PARTS_PARAM_ST", &[0x200]);
        assert!(mount_jumps(f.base()).is_empty());
    }

    #[test]
    fn the_loaded_msbs_are_the_repositorys_maps_with_msb_bytes() {
        let mut g = crate::testing::FakeGame::new();
        assert!(loaded().is_empty(), "no repository yet");
        let mut a = Fake::new();
        a.0[..4].copy_from_slice(b"MSB ");
        let mut b = Fake::new();
        b.0[..4].copy_from_slice(b"MSB ");
        let not_msb = Fake::new();
        g.set_msbs(&[("m60_42_36_00", a.base()), ("m10_00_00_00", b.base()), ("menu", a.base()), ("m60_43_36_00", not_msb.base()), ("m60_44_36_00", 0)]);
        let mut got: Vec<(String, usize)> = loaded().into_iter().map(|(blk, base)| (crate::maps::name(blk), base)).collect();
        got.sort();
        assert_eq!(got, vec![("m10_00_00_00".to_string(), b.base()), ("m60_42_36_00".to_string(), a.base())]);
    }

    #[test]
    fn reserved_and_no_access_memory_is_not_readable() {
        use windows::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc, VirtualFree};
        // Two pages: the first committed, the second only reserved.
        let p = unsafe { VirtualAlloc(None, 0x2000, MEM_RESERVE, PAGE_READWRITE) } as usize;
        assert_ne!(p, 0);
        unsafe { VirtualAlloc(Some(p as *const _), 0x1000, MEM_COMMIT, PAGE_READWRITE) };
        assert!(readable(p, 0x1000));
        assert!(!readable(p + 0xff0, 0x20), "runs into the reserved page");
        assert_eq!((rd::<u64>(p + 0xff8), rd::<u64>(p + 0xff9)), (Some(0), None));
        assert!(!readable(p + 0x1000, 8));
        // Committed but no access.
        let q = unsafe { VirtualAlloc(None, 0x1000, MEM_COMMIT | MEM_RESERVE, PAGE_NOACCESS) } as usize;
        assert!(!readable(q, 8));
        // Memory given back meanwhile.
        let r = unsafe { VirtualAlloc(None, 0x1000, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) } as usize;
        assert!(readable(r, 8));
        unsafe { VirtualFree(r as *mut _, 0, MEM_RELEASE) }.unwrap();
        assert!(!readable(r, 8));
        // Strings, lists and regions running into the reserved page end there.
        let end = p + 0x1000;
        let units = end - 8;
        unsafe { std::slice::from_raw_parts_mut(units as *mut u16, 4).copy_from_slice(&[b'a' as u16; 4]) };
        assert_eq!(wstr(units), None, "no end before the page's");
        unsafe { ((end - 2) as *mut u16).write(0) };
        assert_eq!(wstr(units).as_deref(), Some("aaa"), "its end is the page's");
        assert!(params(end - 0x10).is_empty());
        unsafe { ((end - 0x1c) as *mut i32).write(3) };
        assert!(params(end - 0x30).is_empty(), "three entries where one has room");
        assert!(region(end - 0x10).is_none());
        assert!(region(p).is_none(), "a zeroed entry: no name");
        unsafe {
            let _ = VirtualFree(p as *mut _, 0, MEM_RELEASE);
            let _ = VirtualFree(q as *mut _, 0, MEM_RELEASE);
        }
    }

    #[test]
    fn lists_chain_to_the_next_and_stop_at_a_bad_count() {
        let mut f = Fake::new();
        f.list("POINT_PARAM_ST", &[0x200]);
        // The first list's last slot points at a second list at 0x1100.
        f.put(0x10 + 16 + 8, 0x1100i64);
        f.wstr(0x1400, "PARTS_PARAM_ST");
        f.put(0x1100 + 4, 1i32);
        f.put(0x1100 + 8, 0x1400i64);
        let ps = params(f.base());
        assert_eq!(ps.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), vec!["POINT_PARAM_ST", "PARTS_PARAM_ST"]);
        assert!(ps[1].entries.is_empty());
        // A list whose count isn't one ends the walk.
        f.put(0x1100 + 4, 0i32);
        assert_eq!(params(f.base()).len(), 1);
        f.put(0x10 + 4, 200_000i32);
        assert!(params(f.base()).is_empty());
    }
}
