//! Debug-tools: the game's collision triangles against its own rays
//! (`set dump_shapes 40`).

use std::collections::{BTreeMap, HashMap};

use glam::Vec3;

use super::{COMPRESSED_MESH, Mesh, SHAPE_TYPE, Tri, get, map_layers};
use crate::{game, log};

/// The triangles within `r` m of `at` that the map's rays can hit, in Havok
/// coordinates, and how many meshes couldn't be read.
fn scene(at: Vec3, r: f32) -> (Vec<Tri>, u32) {
    let (tris, bad, _) = scene_of(at, r, false, |_| true);
    (tris, bad)
}

/// The same of the bodies that `wanted` takes (all their triangles with
/// `whole`), and of which bodies: each with its number of triangles.
fn scene_of(at: Vec3, r: f32, whole: bool, mut wanted: impl FnMut(u32) -> bool) -> (Vec<Tri>, u32, Vec<(u32, usize)>) {
    let (mut out, mut bad, mut of) = (Vec::new(), 0, Vec::new());
    let (Some(layers), Some(bodies)) = (map_layers(), game::bodies()) else { return (out, bad, of) };
    let mut meshes: HashMap<usize, Option<Vec<Tri>>> = HashMap::new();
    for id in 0..bodies.count() {
        let Some(b) = bodies.shape(id).filter(|b| layers >> b.layer & 1 != 0) else { continue };
        let (Some(pose), Some(m)) = (bodies.pose(id), Mesh::of(b.shape)) else { continue };
        let local = pose.rot.inverse() * (at - pose.pos);
        let near = |lo: Vec3, hi: Vec3| (local.clamp(lo, hi) - local).length() <= r;
        if !near(m.lo, m.hi) || !wanted(id) {
            continue;
        }
        let tris = meshes.entry(b.shape).or_insert_with(|| {
            let t = m.copy().and_then(|t| t.triangles());
            bad += t.is_none() as u32;
            t
        });
        let Some(tris) = tris else { continue };
        let had = out.len();
        out.extend(tris.iter().filter(|t| whole || near(t[0].min(t[1]).min(t[2]), t[0].max(t[1]).max(t[2]))).map(|t| t.map(|v| pose.pos + pose.rot * v)));
        of.push((id, out.len() - had));
    }
    (out, bad, of)
}

/// Whose the triangles of a `mesh-<n>.bin` are, a line each in their order
/// ("mesh", how many, the floor's handle, the bits of its room, its place),
/// and the bodies near that are no mesh nor a limb ("solid", its kind, the same, and
/// its turn and how far it reaches both ways along each of its axes).
fn index(of: &[(u32, usize)], at: Vec3, r: f32, by: Vec3) -> String {
    let (Some(layers), Some(bodies)) = (map_layers(), game::bodies()) else { return String::new() };
    let rooms = crate::rooms::Rooms::default();
    let line = |id: u32| {
        let floor = bodies.floor(id);
        let own = floor.zip(bodies.object(id)).and_then(|(f, o)| rooms.own(f, o)).unwrap_or_default();
        let bits: String = own.iter().map(|w| format!("{w:08x}")).collect();
        let pose = bodies.pose(id);
        let p = pose.as_ref().map_or(Vec3::ZERO, |p| p.pos) + by;
        format!("{:016x} {bits} {:.2} {:.2} {:.2} {}\n", floor.unwrap_or(u64::MAX), p.x, p.y, p.z, if pose.is_some_and(|p| p.moving) { "moving" } else { "fixed" })
    };
    let mut out: String = of.iter().map(|(id, n)| format!("mesh {n} {}", line(*id))).collect();
    for id in 0..bodies.count() {
        let Some(b) = bodies.shape(id).filter(|b| layers >> b.layer & 1 != 0) else { continue };
        let kind = kind(b.shape);
        let limb = |p: &game::BodyPose| p.moving && kind.contains("Capsule");
        if Mesh::of(b.shape).is_none() && bodies.pose(id).is_some_and(|p| (p.pos - at).length() < r && !limb(&p)) {
            let rot = bodies.pose(id).map_or(glam::Quat::IDENTITY, |p| p.rot).to_array().map(|v| format!("{v:.3}")).join(" ");
            let reach = reach(&bodies, id).map(|v| format!("{v:.1}")).join(" ");
            out += &format!("solid {} {} {rot} {reach}\n", kind.replace(' ', "_"), line(id).trim_end());
        }
    }
    out
}

/// How far the corners of a hull or a box reach from its place, both ways
/// along each of its axes (x, -x, y...). They lie behind the shape's header,
/// four f32 each, the last of them 0.5 with the corner's number in its low
/// bits.
fn corners(shape: usize) -> Option<[f32; 6]> {
    let nth = |from: usize, i: u32| get::<u32>(from + i as usize * 16 + 12) == Some(0x3f00_0000 | i);
    let from = (0x40..0xa0).step_by(4).map(|o| shape + o).find(|f| (0..4).all(|i| nth(*f, i)))?;
    let mut far = [0.0f32; 6];
    for i in (0..256).take_while(|i| nth(from, *i)) {
        for axis in 0..3 {
            let v = f32::from_bits(get::<u32>(from + i as usize * 16 + axis * 4)?);
            far[axis * 2] = far[axis * 2].max(v);
            far[axis * 2 + 1] = far[axis * 2 + 1].max(-v);
        }
    }
    Some(far)
}

/// How far a small body reaches from its place, both ways along each of its
/// axes (x, -x, y...): by its corners, or else the rays of the map's from
/// outside. 0: none hit it.
fn reach(bodies: &game::Bodies, id: u32) -> [f32; 6] {
    const OUT: f32 = 8.0;
    if let Some(far) = bodies.shape(id).and_then(|b| corners(b.shape)) {
        return far;
    }
    let mut far = [0.0f32; 6];
    let Some(pose) = bodies.pose(id) else { return far };
    // (A door's place is at its foot, by its hinge: rays up and down past it
    // on every side too.)
    const PAST: f32 = 0.4;
    for (up, x, z) in [(0.0, 0.0, 0.0), (1.2, 0.0, 0.0), (0.0, PAST, 0.0), (0.0, -PAST, 0.0), (0.0, 0.0, PAST), (0.0, 0.0, -PAST)] {
        let at = pose.pos + pose.rot * Vec3::new(x, up, z);
        for (i, d) in [Vec3::X, -Vec3::X, Vec3::Y, -Vec3::Y, Vec3::Z, -Vec3::Z].iter().enumerate() {
            if x + z != 0.0 && !(2..4).contains(&i) {
                continue;
            }
            let d = pose.rot * *d;
            let mut left = OUT;
            for _ in 0..12 {
                let Some(h) = game::cast_ray_body(at + d * left, -d * left, game::RAY_FILTER_MAP) else { break };
                left = (h.point - at).dot(d);
                if h.body == id {
                    far[i] = far[i].max(left + if d.y.abs() > 0.7 { up * d.y.signum() } else { 0.0 });
                    break;
                }
                left -= 0.05;
                if left <= 0.0 {
                    break;
                }
            }
        }
    }
    far
}

/// Test (`set dump_mesh 150`): the triangles within `r` m of `at` (Havok),
/// moved by `by`, into `mesh-<n>.bin` in `dir`: nine f32 each; whose they
/// are into `mesh-<n>.txt`. With `new` (`set dump_new 150`) only of the
/// bodies that no such dump had before, and those whole: a dungeon's come
/// room by room, and each floor twice, coarse from afar and fine nearby.
pub fn save(dir: &std::path::Path, at: Vec3, r: f32, by: Vec3, new: bool) {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    /// A floor's handle, its shape, and where it is (overworld, dm).
    static HAD: std::sync::Mutex<std::collections::BTreeSet<(u64, usize, [i32; 3])>> = std::sync::Mutex::new(std::collections::BTreeSet::new());
    let (Some(bodies), Ok(mut had)) = (game::bodies(), HAD.lock()) else { return };
    let (tris, bad, of) = scene_of(at, r, new, |id| {
        let shape = bodies.shape(id).map_or(0, |s| s.shape);
        let p = bodies.pose(id).map_or(Vec3::ZERO, |p| (p.pos + by) * 10.0);
        !new || had.insert((bodies.floor(id).unwrap_or(0), shape, [p.x as i32, p.y as i32, p.z as i32]))
    });
    let bytes: Vec<u8> = tris.iter().flatten().flat_map(|v| (*v + by).to_array()).flat_map(f32::to_le_bytes).collect();
    let file = dir.join(format!("mesh-{}.bin", N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    let saved = std::fs::write(&file, bytes).and_then(|_| std::fs::write(file.with_extension("txt"), index(&of, at, r, by)));
    log!("shapes: {} triangles within {r:.0} m of overworld {:.1?} into {} ({bad} meshes not read): {saved:?}", tris.len(), at + by, file.display());
}

/// Test (`set dump_solids 30`): the bodies that are no mesh of the map's,
/// felt by rays along the axes, 0.5 m apart: a square of that size at each
/// hit, in the format of [`save`], into `solids-<n>.bin`.
pub fn feel(dir: &std::path::Path, at: Vec3, r: f32, by: Vec3) {
    const CELL: f32 = 0.5;
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let Some(bodies) = game::bodies() else { return };
    let start = std::time::Instant::now();
    let n = (r / CELL) as i32;
    let (mut out, mut ids, mut rays) = (Vec::<f32>::new(), BTreeMap::<u32, (u32, Vec3, Vec3)>::new(), 0u32);
    // (A mesh that can't be read counts too.)
    let mut read: HashMap<usize, bool> = HashMap::new();
    let mut known = |b: game::BodyShape| *read.entry(b.shape).or_insert_with(|| Mesh::of(b.shape).and_then(|m| m.copy()).and_then(|c| c.triangles()).is_some());
    for (d, u, v) in [(Vec3::Y, Vec3::X, Vec3::Z), (Vec3::X, Vec3::Z, Vec3::Y), (Vec3::Z, Vec3::X, Vec3::Y)] {
        for way in [1.0f32, -1.0] {
            let d = d * way;
            for i in -n..=n {
                for j in -n..=n {
                    let mut from = at + u * (i as f32 * CELL) + v * (j as f32 * CELL) - d * r;
                    let mut left = 2.0 * r;
                    for _ in 0..16 {
                        rays += 1;
                        let Some(h) = game::cast_ray_body(from, d * left, game::RAY_FILTER_MAP) else { break };
                        let gone = (h.point - from).dot(d) + 0.05;
                        if !bodies.shape(h.body).is_some_and(&mut known) {
                            let of = ids.entry(h.body).or_insert((0, Vec3::INFINITY, Vec3::NEG_INFINITY));
                            *of = (of.0 + 1, of.1.min(h.point + by), of.2.max(h.point + by));
                            let (p, a, b) = (h.point + by, u * (CELL / 2.0), v * (CELL / 2.0));
                            for c in [p - a - b, p + a - b, p + a + b, p - a - b, p + a + b, p - a + b] {
                                out.extend(c.to_array());
                            }
                        }
                        from += d * gone;
                        left -= gone;
                        if left <= 0.1 {
                            break;
                        }
                    }
                }
            }
        }
    }
    let file = dir.join(format!("solids-{}.bin", N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    let mut whose = String::new();
    for (id, (n, lo, hi)) in &ids {
        let Some(b) = bodies.shape(*id) else { continue };
        let moving = bodies.pose(*id).is_some_and(|p| p.moving);
        let at = bodies.pose(*id).map(|p| (p.pos + by, p.rot));
        whose += &format!("{n} {} {:x?} layer {} {} from {lo:.1?} to {hi:.1?} at {at:.2?} corners {:.1?}\n", kind(b.shape), bodies.floor(*id), b.layer, if moving { "moving" } else { "fixed" }, corners(b.shape));
    }
    let saved = std::fs::write(&file, out.iter().flat_map(|f| f.to_le_bytes()).collect::<Vec<u8>>()).and_then(|_| std::fs::write(file.with_extension("txt"), whose));
    log!("shapes: {} squares of {} bodies felt within {r:.0} m of overworld {:.1?} with {rays} rays in {:.1} s, into {}: {saved:?}", out.len() / 18, ids.len(), at + by, start.elapsed().as_secs_f32(), file.display());
}

/// Test (`set dump_floors 1`): every body of the map's floors: whose it is,
/// its layer (and whether the map's rays see that), its triangles, its bounds
/// (overworld), into `floors-<n>.txt`.
pub fn floors(dir: &std::path::Path, by: Vec3) {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let Some(bodies) = game::bodies() else { return };
    let (seen, mut out) = (map_layers().unwrap_or_default(), String::new());
    for id in 0..bodies.count() {
        let (Some(b), Some(pose)) = (bodies.shape(id), bodies.pose(id)) else { continue };
        let floor = bodies.floor(id);
        let (lo, hi) = Mesh::of(b.shape).map_or((Vec3::ZERO, Vec3::ZERO), |m| (m.lo, m.hi));
        let (p, r) = (pose.pos + by, pose.rot);
        let (a, z) = (0..8).map(|i| p + r * Vec3::new(if i & 1 != 0 { hi.x } else { lo.x }, if i & 2 != 0 { hi.y } else { lo.y }, if i & 4 != 0 { hi.z } else { lo.z })).fold((Vec3::INFINITY, Vec3::NEG_INFINITY), |(a, z), v| (a.min(v), z.max(v)));
        out += &format!("{id} {:016x} {:02x} {} {} {:.1} {:.1} {:.1} {:.1} {:.1} {:.1} {:x}\n", floor.unwrap_or(u64::MAX), b.layer, if seen >> b.layer & 1 != 0 { "seen" } else { "off" }, kind(b.shape), a.x, a.y, a.z, z.x, z.y, z.z, b.shape);
    }
    let file = dir.join(format!("floors-{}.txt", N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    log!("shapes: the floors of {} of the {} bodies at {:#x} into {}: {:?}", out.lines().count(), bodies.count(), bodies.place(), file.display(), std::fs::write(&file, out));
}

/// What body `id` is, in words.
pub fn whose(id: u32) -> String {
    let Some(bodies) = game::bodies() else { return format!("body {id}") };
    let floor = bodies.floor(id).map_or("no floor".into(), crate::maps::hit_name);
    let (kind, layer) = bodies.shape(id).map_or(("?".into(), 0), |b| (kind(b.shape), b.layer));
    let moving = if bodies.pose(id).is_some_and(|p| p.moving) { "moving" } else { "fixed" };
    format!("body {id}: {floor}, {kind}, layer {layer:x}, {moving}")
}

/// Test (`set under 60`, `set ahead 10`): all that is along `d` from `at`
/// (Havok): what the map's rays meet, from hit to hit, and the meshes there,
/// also of layers these rays don't see.
pub fn line(at: Vec3, d: Vec3, by: Vec3) {
    let Some(bodies) = game::bodies() else { return };
    log!("shapes: along {d:.1?} from overworld {:.1?}, of {} bodies:", at + by, (0..bodies.count()).filter(|i| bodies.shape(*i).is_some()).count());
    let (mut from, long) = (at, d.length());
    for _ in 0..12 {
        let left = d * (1.0 - (from - at).length() / long);
        let Some(h) = game::cast_ray_body(from, left, game::RAY_FILTER_MAP) else { break };
        log!("shapes:   ray: {:.2} m: {}", (h.point - at).length(), whose(h.body));
        from = h.point + d / long * 0.03;
        if (from - at).length() >= long {
            break;
        }
    }
    let seen = map_layers().unwrap_or_default();
    for id in 0..bodies.count() {
        let (Some(b), Some(pose)) = (bodies.shape(id), bodies.pose(id)) else { continue };
        let Some(m) = Mesh::of(b.shape) else { continue };
        let (o, l) = (pose.rot.inverse() * (at - pose.pos), pose.rot.inverse() * d);
        if (o.max(o + l).cmplt(m.lo) | o.min(o + l).cmpgt(m.hi)).any() {
            continue;
        }
        let Some(tris) = m.copy().and_then(|c| c.triangles()) else { continue };
        if let Some(t) = ray(&tris, o, l) {
            log!("shapes:   mesh: {:.2} m: {}{}", t * long, whose(id), if seen >> b.layer & 1 != 0 { "" } else { " (no layer of the map's rays)" });
        }
    }
}

/// How far along `d` (0 to 1) the nearest of `tris` is.
fn ray(tris: &[Tri], o: Vec3, d: Vec3) -> Option<f32> {
    let mut best: Option<f32> = None;
    for [a, b, c] in tris {
        let (e1, e2) = (*b - *a, *c - *a);
        let h = d.cross(e2);
        let det = e1.dot(h);
        if det.abs() < 1e-12 {
            continue;
        }
        let s = o - *a;
        let u = s.dot(h) / det;
        let q = s.cross(e1);
        let v = d.dot(q) / det;
        let t = e2.dot(q) / det;
        if u >= -1e-5 && v >= -1e-5 && u + v <= 1.00001 && (0.0..=1.0).contains(&t) && best.is_none_or(|x| t < x) {
            best = Some(t);
        }
    }
    best
}

fn kind(shape: usize) -> String {
    let p = fromsoftware_shared::Program::current();
    let name = crate::msb::rd::<usize>(shape).and_then(|vt| fromsoftware_shared::vftable_classname(&p, vt));
    name.unwrap_or_else(|| format!("type {:#x}", get::<u8>(shape + SHAPE_TYPE).unwrap_or(0)))
}

/// Test (`set dump_shapes 40`): the kinds of shape of the bodies, and the
/// triangles within `r` m of `at` (Havok) against 400 of the game's rays
/// from there. It takes about a second: not in a flight that matters.
pub fn dump(at: Vec3, r: f32) {
    let Some(bodies) = game::bodies() else {
        log!("shapes: no bodies");
        return;
    };
    let mut kinds: BTreeMap<String, u32> = BTreeMap::new();
    for b in (0..bodies.count()).filter_map(|id| bodies.shape(id)) {
        *kinds.entry(kind(b.shape)).or_default() += 1;
    }
    log!("shapes: bodies by shape {kinds:?}");
    match map_layers() {
        Some(l) => log!("shapes: the map's rays hit layers {}", (0..128).filter(|i| l >> i & 1 != 0).map(|i| format!("{i:x}")).collect::<Vec<_>>().join(" ")),
        None => log!("shapes: no collision filter"),
    }
    let start = std::time::Instant::now();
    let (tris, bad) = scene(at, r);
    log!("shapes: {} triangles within {r:.0} m of {at:.1?}, read in {:.0} ms ({bad} meshes not read)", tris.len(), start.elapsed().as_secs_f32() * 1e3);
    let (mut same, mut wrong) = (0, 0);
    let mut others: BTreeMap<String, u32> = BTreeMap::new();
    let mut seed = 0x9e37_79b9u32;
    let mut random = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as f32 / u32::MAX as f32 * 2.0 - 1.0
    };
    for _ in 0..400 {
        let d = Vec3::new(random(), random(), random()).normalize_or(Vec3::Y) * r;
        let hit = game::cast_ray_body(at, d, game::RAY_FILTER_MAP);
        if let Some(b) = hit.and_then(|h| bodies.shape(h.body)) {
            if get::<u8>(b.shape + SHAPE_TYPE) != Some(COMPRESSED_MESH) {
                *others.entry(kind(b.shape)).or_default() += 1;
                continue;
            }
        }
        match (hit.map(|h| (h.point - at).length()), ray(&tris, at, d).map(|t| t * r)) {
            (None, None) => same += 1,
            (Some(a), Some(b)) if (a - b).abs() < 0.02 => same += 1,
            _ => wrong += 1,
        }
    }
    log!("shapes: of the game's 400 rays {same} are the same on the triangles (2 cm), {wrong} not; on other shapes: {others:?}");
}
