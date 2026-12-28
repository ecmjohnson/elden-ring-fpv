//! Test and debug tooling of the flight (built only with the `debug-tools`
//! feature, never in the shipped DLL): the scripted test commands
//! (`autotest.txt`), the on-foot walk, and the material and collision scans.

/// `set bullet_dy`: where `set bullet` makes it, metres above the drone.
static BULLET_DY: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0xC040_0000); // -3.0

use super::*;
use crate::autotest;

/// The test script and the on-foot walk.
pub(super) struct State {
    pub(super) autotest: Option<autotest::Script>,
    pub(super) autotest_check_next: f64,
    /// Walking towards this overworld (x, z) at this speed.
    pub(super) walk: Option<(Vec3, f32)>,
    pub(super) walk_log_next: f64,
    /// `probe`: when next, and how many more without `probe = 1`.
    pub(super) probe_next: f64,
    pub(super) probes_left: u32,
    /// A `warp` waiting for the character to be at its grace.
    pub(super) start: Option<Start>,
    /// `set mark 1`: where the character stood (overworld), for `set mark 2`.
    pub(super) mark: Option<Vec3>,
    /// The body `pick_mover` chose, and whether `fly` goes with it.
    mover: Option<(u32, crate::acro::Carrier)>,
    with_mover: bool,
    /// How the world around a replay compares with the flight's.
    pub(super) replay_seen: ReplaySeen,
    /// How the flight goes, and when `live.json` is due.
    pub(super) inspect: super::inspect::Inspect,
    live_next: f64,
    /// A flight that goes round and round.
    pub(super) laps: Option<super::laps::Laps>,
}

/// The ground under a body that walks (its origin is by its feet, and bobs by
/// a metre or two): the lowest that five rays find, as some may meet a foot.
fn grounded(at: Vec3) -> Vec3 {
    let around = [Vec3::ZERO, Vec3::X, -Vec3::X, Vec3::Z, -Vec3::Z];
    let down = around.iter().filter_map(|a| game::cast_ray(at + *a * 6.0 + Vec3::Y * 5.0, -Vec3::Y * 15.0, game::RAY_FILTER_MAP));
    Vec3::new(at.x, down.map(|p| p.y).reduce(f32::min).unwrap_or(at.y), at.z)
}

/// A `warp` on its way: the script's clock waits until the character has
/// stood in the grace's map for a while (a known start for every plan), and the
/// warp is asked again when the game lands it somewhere else.
pub(super) struct Start {
    target: maps::WarpTarget,
    asked: f64,
    tries: u32,
    /// Since when the character has stood still on a map, and whether at
    /// the grace.
    settled: Option<(f64, bool)>,
}

/// The character must stand at the grace this long, and this long after the
/// warp was asked: the game sometimes loads another map some 20 s after
/// landing (F22, from inside Belurat, went on to the last grace rested at).
const START_SETTLE: f64 = 3.0;
const START_AFTER: f64 = 25.0;
/// Near enough to the grace in a neighbouring tile, metres.
const START_NEAR: f32 = 40.0;
const START_TRIES: u32 = 3;

impl State {
    pub(super) fn new(dir: &std::path::Path) -> Self {
        Self {
            autotest: autotest::Script::load(dir),
            autotest_check_next: 0.0,
            walk: None,
            walk_log_next: 0.0,
            probe_next: 0.0,
            probes_left: 8,
            start: None,
            mark: None,
            mover: None,
            with_mover: false,
            replay_seen: Default::default(),
            inspect: Default::default(),
            live_next: 0.0,
            laps: None,
        }
    }
}

/// The frames of a replay (not those it waited in): how many had the ground
/// of the flight under the drone, and how many its map.
#[derive(Default)]
pub(super) struct ReplaySeen {
    frames: u32,
    same: u32,
    no_ground: u32,
    /// The most frames in a row with another ground.
    longest: u32,
    run: u32,
    /// The free camera: where it began and looked, and does now.
    free: Option<[Vec3; 4]>,
}

impl ReplaySeen {
    pub(super) fn frame(&mut self, now: &crate::replay::Around, then: &crate::replay::Around) {
        self.frames += 1;
        self.no_ground += (now.agl.is_none() && then.agl.is_some()) as u32;
        if now.is(then) {
            self.same += 1;
            self.run = 0;
        } else {
            self.run += 1;
            self.longest = self.longest.max(self.run);
            if self.run == 30 {
                log!("replay check: half a second over another world: {now}; in the flight {then}");
            }
        }
    }

    pub(super) fn camera(&mut self, c: &fpv::fpv_camera) {
        let (at, look) = (Vec3::from_array(c.position), Vec3::from_array(c.forward));
        let [from, looked, ..] = self.free.unwrap_or([at, look, at, look]);
        self.free = Some([from, looked, at, look]);
    }

    pub(super) fn report(&self) {
        if let Some([from, looked, at, look]) = self.free {
            log!(
                "replay check: the free camera went {:.1} m from where it began and turned {:.0} degrees",
                at.distance(from),
                looked.angle_between(look).to_degrees()
            );
        }
        let of = |n: u32| 100.0 * n as f32 / self.frames.max(1) as f32;
        log!(
            "replay check: {} frames: the world as in the flight in {:.1} %, none in {:.1} %, the longest otherwise {} frames",
            self.frames,
            of(self.same),
            of(self.no_ground),
            self.longest
        );
    }
}

/// Test: the floor material on a grid around the drone (`material_scan`).
pub(super) struct Scan {
    side: i32,
    step: f32,
    /// How far above the drone the rays down start (low: inside a building).
    top: f32,
    i: i32,
    frames: u32,
    counts: std::collections::BTreeMap<i32, u32>,
    misses: u32,
    logged: u32,
    /// `hit_scan`: per collision handle, the points on it (overworld
    /// metres).
    hits: Option<std::collections::BTreeMap<u64, Vec<Vec3>>>,
}


impl Scan {
    fn new(r: f32, step: f32, top: f32, hits: bool) -> Self {
        let step = step.max(1.0);
        let half = (r / step).floor().max(0.0) as i32;
        Scan { side: 2 * half + 1, step, top, i: 0, frames: 0, counts: Default::default(), misses: 0, logged: 0, hits: hits.then(Default::default) }
    }
    /// The current point, from the drone (Havok, level).
    fn offset(&self) -> Vec3 {
        let half = self.side / 2;
        Vec3::new((self.i % self.side - half) as f32 * self.step, 0.0, (self.i / self.side - half) as f32 * self.step)
    }
    fn next(&mut self) {
        self.i += 1;
        self.frames = 0;
    }
    fn done(&self) -> bool {
        self.i >= self.side * self.side
    }
}


/// The end of a scan (`material_scan`, `hit_scan`): points per material,
/// and per collision where its points are, the connect collisions (doors
/// into another map) marked.
pub(super) fn scan_summary(s: &Scan) {
    log!("scan: done ({} of {} points); points per material {:?}, {} without ground", s.i, s.side * s.side, s.counts, s.misses);
    // Connect collisions of the loaded maps: (map, collision index) -> the
    // map standing on it loads.
    let connects: Vec<(eldenring::cs::BlockId, crate::msb::Connect)> = crate::msb::loaded()
        .into_iter()
        .flat_map(|(b, base)| crate::msb::connects(base).into_iter().map(move |c| (b, c)))
        .collect();
    for (h, pts) in s.hits.iter().flatten() {
        let centre = pts.iter().copied().sum::<Vec3>() / pts.len() as f32;
        let mid = pts.iter().copied().min_by(|a, b| (*a - centre).length().total_cmp(&(*b - centre).length())).unwrap_or(centre);
        let doors: Vec<String> = connects
            .iter()
            // The tile's variant (the last number: m60_45_52_16 in the
            // ashen world) may differ from the MSB's.
            .filter(|(b, c)| {
                (*h as u32) >> 28 == 0 && (maps::hit_block(*h).0 ^ b.0) & !0xFF == 0 && (*h as u32 & 0xF_FFFF) as i32 == c.collision
            })
            .map(|(_, c)| maps::name(c.target))
            .collect();
        let door = if doors.is_empty() { String::new() } else { format!("DOOR to {}: ", doors.join(" or ")) };
        log!("scan: {door}{} at {} points, the one nearest their middle at overworld {mid:.1?}", maps::hit_name(*h), pts.len());
    }
}


/// One frame of a scan: the character set down on the grid point's ground
/// (returned, where the flight carries it), the point's floor counted.
pub(super) fn scan_frame(f: &mut Flight, material: i32, dg: Option<Vec3>, hit_now: u64) -> Option<Vec3> {
    let mut carry = None;
    if let Some(s) = f.scan.as_mut() {
            let at = f.drone_havok + s.offset();
            match game::cast_ray(at + UP * s.top, -UP * (s.top + 600.0), game::RAY_FILTER_MAP) {
                Some(g) => {
                    carry = Some(g + UP * 0.03);
                    f.touch_gravity = true;
                    s.frames += 1;
                    let m = material;
                    if s.frames >= 3 && (m > 0 || s.frames >= 6 || s.hits.is_some()) {
                        *s.counts.entry(m).or_default() += 1;
                        if let (Some(h), Some(d)) = (s.hits.as_mut(), dg) {
                            h.entry(hit_now).or_default().push(d + (g - f.drone_havok));
                        }
                        if m > 6 && s.logged < 400 && s.hits.is_none() {
                            s.logged += 1;
                            log!("scan: material {m} at overworld {:.1?}, {}", dg.map(|d| d + (g - f.drone_havok)), maps::hit_name(hit_now));
                        }
                        s.next();
                    }
                }
                None => {
                    s.misses += 1;
                    s.next();
                }
            }
            if s.done() {
                scan_summary(s);
                f.scan = None;
            }
        }
    carry
}

/// Test: bodies seen to move between two `scan_movers`, and the one
/// `over_mover` chose.
/// (body, where a scan ray hit it in the body's own frame (it turns as it
/// walks), and in the world then).
static MOVED: std::sync::Mutex<Vec<(u32, Vec3, Vec3)>> = std::sync::Mutex::new(Vec::new());
static CHOSEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(game::NO_BODY);
/// The drone's hits, all flights together.
static HITS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// `ride_check 1`: the drone in the chosen body's own frame, and both in
/// the world, to compare with at `ride_check 2`.
static RIDE: std::sync::Mutex<Option<(Vec3, Vec3)>> = std::sync::Mutex::new(None);

/// `set lift_log 1`: the body the drone sat on then, and how the two have
/// moved since (libfpv coordinates).
#[derive(Clone, Copy)]
struct Lift {
    body: u32,
    started: f64,
    /// The drone in the body's own frame, and the body's height, then.
    at: Vec3,
    height: f32,
    /// The last logged sample: when, the body's and the drone's height.
    last: (f64, f32, f32),
    fastest: f32,
    /// The most the drone rose over its place on the body, sank under it,
    /// and slid on it.
    gap: f32,
    sank: f32,
    slid: f32,
}
static LIFT: std::sync::Mutex<Option<Lift>> = std::sync::Mutex::new(None);

/// All floors at a grace the character is taken to, twice a second: how high
/// over it, and whose.
pub(super) fn floors_at(e: &Entry, at: Vec3, hit_now: u64, now: f64) {
    if e.kind != EntryKind::Enter {
        return;
    }
    let column = |filter: u32| {
        let mut from = 1.5f32;
        let mut out = Vec::new();
        while let Some(h) = game::cast_ray_body(at + UP * from, -UP * (from + 1.5), filter) {
            let y = h.point.y - at.y;
            let whose = game::bodies().and_then(|b| b.floor(h.body)).map_or("-".into(), maps::hit_name);
            out.push(format!("{y:+.2} {whose}"));
            from = y - 0.01;
            if out.len() == 6 || from < -1.4 {
                break;
            }
        }
        out.join(", ")
    };
    log_every!(0.5, "floors at the grace, {:.1} s: map [{}], walk [{}]; the character's {}", now - e.started, column(game::RAY_FILTER_MAP), column(game::RAY_FILTER_WALK), maps::hit_name(hit_now));
}

/// Test, each frame: the drone against the lift it sat on, logged every
/// 0.25 s while either moves.
pub(super) fn lift_frame(f: &Flight) {
    let mut held = LIFT.lock().unwrap_or_else(|e| e.into_inner());
    let Some(l) = held.as_mut() else { return };
    let Some(p) = game::body_pose(l.body) else {
        log!("lift: body {} is gone", l.body);
        *held = None;
        return;
    };
    // Its place is where it sat when the lift started.
    if l.fastest == 0.0 && (world::to_fpv(p.pos).y - l.height).abs() < 0.01 {
        l.at = p.rot.inverse() * (f.drone_havok - p.pos);
        l.started = log::elapsed();
    }
    let local = p.rot.inverse() * (f.drone_havok - p.pos) - l.at;
    (l.gap, l.sank, l.slid) = (l.gap.max(local.y), l.sank.max(-local.y), l.slid.max(local.x.hypot(local.z)));
    let (now, y, drone) = (log::elapsed(), world::to_fpv(p.pos).y, world::to_fpv(f.drone_havok).y);
    let dt = (now - l.last.0) as f32;
    if dt < 0.25 {
        return;
    }
    let (v, vd) = ((y - l.last.1) / dt, (drone - l.last.2) / dt);
    l.last = (now, y, drone);
    if v.abs() > 0.02 {
        l.fastest = l.fastest.max(v.abs());
    }
    if v.abs() > 0.02 || vd.abs() > 0.05 {
        log!(
            "lift: {:.2} s: {:+.2} m at {v:+.2} m/s, the drone at {vd:+.2} m/s, {:+.2} m off its place, slid {:.2} m",
            now - l.started,
            y - l.height,
            local.y,
            local.x.hypot(local.z)
        );
    }
}

/// `set lift_log`: 1 from the body under the drone, 2 what it came to.
fn lift_log(f: &Flight, v: f32) {
    let mut held = LIFT.lock().unwrap_or_else(|e| e.into_inner());
    if v >= 2.0 {
        let Some(l) = held.take() else { return };
        let Some(p) = game::body_pose(l.body) else { return };
        let moved = world::to_fpv(p.pos).y - l.height;
        log!(
            "lift: body {} went {moved:+.1} m at up to {:.1} m/s; the drone rose {:.2} m off its place at most, sank {:.2} m and slid {:.2} m{}",
            l.body,
            l.fastest,
            l.gap,
            l.sank,
            l.slid,
            if moved.abs() > 5.0 && l.gap.max(l.sank) < 0.3 && l.slid < 1.0 { "; the drone rode the lift" } else { "" }
        );
        return;
    }
    let Some(b) = game::cast_ray_body(f.drone_havok + UP * 0.2, -UP * 3.0, game::RAY_FILTER_MAP) else {
        log!("lift: nothing within 3 m under the drone");
        return;
    };
    let Some(p) = game::body_pose(b.body) else { return };
    let (now, y) = (log::elapsed(), world::to_fpv(p.pos).y);
    log!("lift: the drone on body {} at Havok {:.2?} (a motion of its own: {}), {:.2} m over it", b.body, p.pos, p.moving, f.drone_havok.y - b.point.y);
    *held = Some(Lift {
        body: b.body,
        started: now,
        at: p.rot.inverse() * (f.drone_havok - p.pos),
        height: y,
        last: (now, y, world::to_fpv(f.drone_havok).y),
        fastest: 0.0,
        gap: 0.0,
        sank: 0.0,
        slid: 0.0,
    });
}

/// Test: the nearest character of model `c<chr_id>` (Havok position).
fn chr_at(chr_id: i32) -> Option<Vec3> {
    let w = game::world_chr_man()?;
    w.chr_inses_by_distance.iter().find_map(|e| {
        let c = unsafe { e.chr_ins.as_ref() };
        (c.character_id as i32 == chr_id).then(|| game::physics(c).map(|ph| hv(&ph.position))).flatten()
    })
}

impl Mod {
    /// `replay <what> [value]`: F8 > Replay by script.
    fn replay_command(&self, api: &Api, what: &str, v: f32) {
        // The flight `v` before the last one (0: the last).
        let path = || {
            let n = unsafe { (api.fpv_recording_count)() };
            let mut buf = vec![0 as c_char; 1024];
            let r = unsafe { (api.fpv_recording_path)(v as u32, buf.as_mut_ptr(), buf.len() as u32) };
            log!("autotest: replay: flight {v} of {n}: {}", fpv::result_name(api, r));
            buf
        };
        let r = match what {
            "play" => unsafe { (api.fpv_replay_play)(path().as_ptr()) },
            "ghost" => unsafe { (api.fpv_replay_ghost)(path().as_ptr()) },
            "camera" => {
                let o = fpv::fpv_replay_options { struct_size: std::mem::size_of::<fpv::fpv_replay_options>() as u32, camera: v as u32 };
                unsafe { (api.fpv_replay_set_options)(&o) }
            }
            "stop" => {
                unsafe { (api.fpv_replay_stop)() };
                fpv::FPV_OK
            }
            "seek" => {
                unsafe { (api.fpv_replay_seek)(v as f64) };
                fpv::FPV_OK
            }
            "speed" => {
                unsafe { (api.fpv_replay_set_speed)(v) };
                fpv::FPV_OK
            }
            "pause" => {
                unsafe { (api.fpv_replay_set_paused)(v as c_int) };
                fpv::FPV_OK
            }
            _ => {
                log!("autotest: replay: unknown {what}");
                return;
            }
        };
        let (paused, at, secs) = crate::replay::state(api);
        log!("autotest: replay {what} {v} -> {}{}, at {at:.1} of {secs:.1} s, paused {paused}", fpv::result_name(api, r), if r == fpv::FPV_OK { String::new() } else { format!(" ({})", fpv::last_error(api)) });
    }

    /// Test: the drone `height` m over the nearest character of model
    /// `c<chr_id>`, held at that height.
    fn over_chr(&mut self, api: &Api, chr_id: i32, height: f32) {
        let Some(p) = chr_at(chr_id) else {
            log!("autotest: over_chr: no c{chr_id:04} loaded");
            return;
        };
        let rot = self.frame.rotation;
        let Some(f) = &mut self.flight else { return };
        let to = world::to_fpv(p + UP * height);
        f.teleported(to);
        rays::new_batch();
        unsafe { (api.fpv_drone_reset)(f.drone, to.to_array().as_ptr(), rot.as_ptr()) };
        log!("autotest: over_chr c{chr_id:04} at Havok {p:.2?}: drone put {height} m over it");
        if let Some(s) = &mut self.dbg.autotest {
            let fwd = Quat::from_array(rot) * HOST_FORWARD;
            s.follow_heading(to.y, 0.0, fwd.x.atan2(fwd.z).to_degrees().rem_euclid(360.0), true);
        }
    }

    /// Test: the drone `height` m over the highest body seen to move, or the
    /// highest place near there, of any of them, where it can sit: level for
    /// 1.5 m around (a mausoleum's ornaments and eaves throw it off).
    fn over_mover(&mut self, api: &Api, height: f32) {
        let moved = MOVED.lock().map(|m| m.clone()).unwrap_or_default();
        let Some(&(top, local, _)) = moved.iter().max_by(|a, b| a.2.y.total_cmp(&b.2.y)) else {
            log!("autotest: over_mover: no body seen to move");
            return;
        };
        let Some(p) = game::body_pose(top) else { return };
        let mid = p.pos + p.rot * local;
        let down = |x: f32, z: f32| {
            let hit = game::cast_ray_body(mid + Vec3::new(x, 15.0, z), -UP * 40.0, game::RAY_FILTER_MAP)?;
            moved.iter().any(|m| m.0 == hit.body).then_some(hit)
        };
        let level = |x: f32, z: f32| {
            let h = down(x, z)?;
            let even = |(dx, dz): (f32, f32)| down(x + dx, z + dz).is_some_and(|o| (o.point.y - h.point.y).abs() < 0.3);
            [(1.5, 0.0), (-1.5, 0.0), (0.0, 1.5), (0.0, -1.5)].into_iter().all(even).then_some(h)
        };
        let places = (-15..=15).flat_map(|x| (-15..=15).map(move |z| (x as f32, z as f32)));
        let place = places.filter_map(|(x, z)| level(x, z)).max_by(|a, b| a.point.y.total_cmp(&b.point.y));
        let on = place.and_then(|h| game::body_pose(h.body).map(|p| (h.body, p, p.rot.inverse() * (h.point - p.pos))));
        if on.is_none() {
            log!("autotest: over_mover: no level place on it");
        }
        let (b, p, local) = on.unwrap_or((top, p, local));
        CHOSEN.store(b, Ordering::Relaxed);
        let rot = self.frame.rotation;
        let Some(f) = &mut self.flight else { return };
        // Over where the scan hit it, moved and turned with it since.
        let to = world::to_fpv(p.pos + p.rot * local + UP * height);
        f.teleported(to);
        rays::new_batch();
        unsafe { (api.fpv_drone_reset)(f.drone, to.to_array().as_ptr(), rot.as_ptr()) };
        log!("autotest: over_mover: body {b} at Havok {:.2?}: the drone {height} m over it", p.pos);
        if let Some(s) = &mut self.dbg.autotest {
            let fwd = Quat::from_array(rot) * HOST_FORWARD;
            s.follow_heading(to.y, 0.0, fwd.x.atan2(fwd.z).to_degrees().rem_euclid(360.0), true);
        }
    }

    /// Test: the drone 50 m south of the nearest `c<chr_id>`, 20 m up,
    /// facing it, held there.
    fn face_chr(&mut self, api: &Api, chr_id: i32) {
        let Some(p) = chr_at(chr_id) else {
            log!("autotest: face_chr: no c{chr_id:04} loaded");
            return;
        };
        let Some(f) = &mut self.flight else { return };
        let to = world::to_fpv(p + Vec3::new(0.0, 20.0, -50.0));
        let rot = Quat::IDENTITY; // facing +Z, north: at it
        f.teleported(to);
        rays::new_batch();
        unsafe { (api.fpv_drone_reset)(f.drone, to.to_array().as_ptr(), rot.to_array().as_ptr()) };
        log!("autotest: face_chr c{chr_id:04} at Havok {p:.2?}: the drone 50 m south of it");
        if let Some(s) = &mut self.dbg.autotest {
            s.follow_heading(to.y, 0.0, 0.0, true);
        }
    }

    /// From where the drone is through these points (overworld metres), if
    /// rays find nothing in the way.
    fn go(&mut self, api: &Api, gates: &[crate::acro::Gate]) {
        let (Some(at), Some(first)) = (self.drone_global(), gates.first()) else { return };
        let here = Vec3::from_array(self.frame.position);
        let mut from = at;
        let mut way = 0.0;
        for g in gates {
            let leg = g.at - from;
            let (a, b) = leg.normalize_or(Vec3::Y).any_orthonormal_pair();
            for side in [Vec3::ZERO, a, -a, b, -b] {
                let o = world::to_havok(here + (from - at) + side * 0.35);
                if let Some(h) = game::cast_ray_body(o, leg, game::RAY_FILTER_MAP) {
                    let what = game::bodies().and_then(|x| x.floor(h.body)).map_or("something".into(), maps::hit_name);
                    log!("autotest: go: {what} is in the way after {:.1} m, by overworld {:.1?}", way + (h.point - o).length(), at + (world::to_fpv(h.point) - here));
                    return;
                }
            }
            way += leg.length();
            from = g.at;
        }
        let start = crate::acro::Gate { at: here, speed: 2.0, roll: 0.0, look: first.look.map(|l| l - at + here) };
        let mut path: Vec<_> = std::iter::once(start).chain(gates.iter().map(|g| crate::acro::Gate { at: g.at - at + here, look: g.look.map(|l| l - at + here), ..*g })).collect();
        if let Some(l) = path.last_mut() {
            l.speed = l.speed.min(2.0);
        }
        let (Some(p), Some(f)) = (crate::acro::Pilot::stopping(&path), &mut self.flight) else { return };
        let (to, rot) = p.start();
        f.teleported(to);
        rays::new_batch();
        unsafe { (api.fpv_drone_reset)(f.drone, to.to_array().as_ptr(), rot.to_array().as_ptr()) };
        log!("autotest: go: {way:.0} m in about {:.1} s", p.seconds());
        self.dbg.with_mover = false;
        self.dbg.inspect.start();
        if let Some(s) = &mut self.dbg.autotest {
            s.fly(p);
        }
    }

    /// `live`: where the drone is and what is around it, in `live.json`, four
    /// times a second.
    fn live_state(&mut self, heading: f32, speed: f32) {
        let now = log::elapsed();
        if now < self.dbg.live_next || !self.dbg.autotest.as_ref().is_some_and(|s| s.live()) {
            return;
        }
        self.dbg.live_next = now + 0.25;
        let flying = self.flight.is_some();
        let on_path = self.dbg.autotest.as_ref().is_some_and(|s| s.on_path());
        let at = self.drone_global().or_else(|| game::main_player().and_then(|p| player_global(p))).unwrap_or(Vec3::ZERO);
        let Some(o) = self.probe_origin() else { return };
        let free = |d: Vec3| game::cast_ray(o, d * 150.0, game::RAY_FILTER_MAP).map_or(150.0, |h| (h - o).length());
        let turn = |deg: f32| {
            let (s, c) = (heading + deg).to_radians().sin_cos();
            free(Vec3::new(s, 0.0, c))
        };
        let names = ["ahead", "ahead_right", "right", "back_right", "back", "back_left", "left", "ahead_left"];
        let around: Vec<String> = names.iter().enumerate().map(|(i, n)| format!("\"{n}\": {:.1}", turn(i as f32 * 45.0))).collect();
        let text = format!(
            "{{\"time\": {now:.1}, \"flying\": {flying}, \"on_path\": {on_path}, \"at\": [{:.1}, {:.1}, {:.1}], \"heading\": {heading:.0}, \"speed\": {speed:.1}, \"floor\": \"{}\", \"up\": {:.1}, \"down\": {:.1}, {}}}\n",
            at.x,
            at.y,
            at.z,
            self.dbg.inspect.here(),
            free(UP),
            free(-UP),
            around.join(", ")
        );
        // (Never half of it.)
        let to = self.dir.join("live.json");
        let _ = std::fs::write(to.with_extension("tmp"), text).and_then(|_| std::fs::rename(to.with_extension("tmp"), to));
    }

    /// Where the test looks from: the drone during a flight, else the
    /// character's feet (Havok).
    fn probe_origin(&self) -> Option<Vec3> {
        match &self.flight {
            Some(f) => Some(f.drone_havok),
            None => game::main_player().and_then(|p| game::physics(&p.chr_ins)).map(|ph| hv(&ph.position) + UP * 0.5),
        }
    }

    /// Test: the Havok body under the drone or the character.
    fn dump_body(&self) {
        let Some(o) = self.probe_origin() else { return };
        let Some(hit) = game::cast_ray_body(o, -UP * 50.0, game::RAY_FILTER_MAP) else {
            log!("body: nothing within 50 m under {o:.2?}");
            return;
        };
        let plain = game::cast_ray(o, -UP * 50.0, game::RAY_FILTER_MAP);
        log!(
            "body: {} hit at {:.3?} (the game's own ray: {:.3?}), pose {:?}",
            hit.body,
            hit.point,
            plain,
            game::body_pose(hit.body)
        );
        if let Some((world, count, bytes)) = game::body_bytes(hit.body) {
            let f: Vec<String> = bytes.chunks(4).map(|c| {
                let u = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
                let x = f32::from_bits(u);
                if x.is_finite() && x.abs() > 1e-6 && x.abs() < 1e7 { format!("{x:.3}") } else { format!("{u:#x}") }
            }).collect();
            log!("body: world {world:#x}, {count} bodies; body {}: {}", hit.body, f.join(" "));
        }
    }

    /// Test: the bodies within `radius` m (rays down on a 1 m grid from
    /// 2.5 m above the drone or the character, inside rooms too), each with
    /// its hits' extent and pose; the 40 smallest (a lift's platform, an
    /// asset), not the map's collision.
    fn scan_grid(&self, radius: f32) {
        let Some(o) = self.probe_origin() else { return };
        let r = radius.clamp(2.0, 60.0);
        let n = r as i32;
        let mut bodies: Vec<(u32, u32, Vec3, Vec3, Option<game::BodyPose>)> = Vec::new();
        for i in -n..=n {
            for j in -n..=n {
                let at = o + Vec3::new(i as f32, 2.5, j as f32);
                let Some(h) = game::cast_ray_body(at, -UP * 12.0, game::RAY_FILTER_MAP) else { continue };
                match bodies.iter_mut().find(|b| b.0 == h.body) {
                    Some(b) => {
                        b.1 += 1;
                        b.2 = b.2.min(h.point);
                        b.3 = b.3.max(h.point);
                    }
                    None => bodies.push((h.body, 1, h.point, h.point, game::body_pose(h.body))),
                }
            }
        }
        bodies.sort_by_key(|b| b.1);
        log!("grid: {} bodies within {r:.0} m of {o:.1?}", bodies.len());
        for (b, hits, lo, hi, pose) in bodies.iter().take(40) {
            log!(
                "body {b}: {hits} hits, x {:.1}..{:.1}, y {:.1}..{:.1}, z {:.1}..{:.1}; pose {:?}",
                lo.x,
                hi.x,
                lo.y,
                hi.y,
                lo.z,
                hi.z,
                pose.map(|p| (p.pos, p.moving))
            );
        }
    }

    /// Test: the moving bodies within `radius` m, from rays down on a 2 m
    /// grid from 60 m above the drone or the character: those with a motion
    /// of their own, and those that moved since the last scan.
    fn scan_movers(&self, radius: f32) {
        static LAST: std::sync::Mutex<Vec<(u32, Vec3)>> = std::sync::Mutex::new(Vec::new());
        let Some(o) = self.probe_origin() else { return };
        let r = radius.clamp(2.0, 200.0);
        let mut found: Vec<(u32, game::BodyPose, Vec3)> = Vec::new();
        let mut seen: Vec<(u32, game::BodyPose, Vec3)> = Vec::new();
        let mut bodies = std::collections::BTreeSet::new();
        let n = (r / 2.0) as i32;
        for i in -n..=n {
            for j in -n..=n {
                let at = o + Vec3::new(i as f32 * 2.0, 60.0, j as f32 * 2.0);
                if let Some(h) = game::cast_ray_body(at, -UP * 160.0, game::RAY_FILTER_MAP) {
                    let new = bodies.insert(h.body);
                    let pose = game::body_pose(h.body);
                    if new {
                        if let Some(p) = pose {
                            seen.push((h.body, p, h.point));
                        }
                    }
                    if found.iter().any(|f| f.0 == h.body) {
                        continue;
                    }
                    if let Some(p) = pose.filter(|p| p.moving) {
                        found.push((h.body, p, h.point));
                    }
                }
            }
        }
        log!("movers: {} bodies within {r:.0} m of {o:.1?}, {} moving", bodies.len(), found.len());
        for (b, p, hit) in found {
            log!("mover: body {b} at {:.2?} rotation {:.3?}, hit at {:.2?}", p.pos, p.rot, hit);
        }
        if let Ok(mut last) = LAST.lock() {
            for (b, p, hit) in &seen {
                let (now, motion) = (&p.pos, &p.moving);
                if let Some((_, was)) = last.iter().find(|(lb, _)| lb == b) {
                    if (*now - *was).length() > 0.01 {
                        log!(
                            "mover: body {b} moved {:.2} m since the last scan, {was:.2?} -> {now:.2?} (hit at {hit:.2?}{})",
                            (*now - *was).length(),
                            if *motion { ", a motion of its own" } else { "" }
                        );
                        // Only what the game moves by its transform
                        // (no motion): not the ragdolls' bones.
                        if !*motion {
                            if let Ok(mut m) = MOVED.lock() {
                                m.retain(|(mb, _, _)| mb != b);
                                m.push((*b, p.rot.inverse() * (*hit - p.pos), *hit));
                            }
                        }
                    }
                }
            }
            *last = seen.iter().map(|(b, p, _)| (*b, p.pos)).collect();
        }
    }

    /// One frame of the test script: loads a new `autotest.txt` between
    /// scripts, and runs the command due. Returns whether it launched.
    pub(super) fn script_step(&mut self, api: &Api, dt: f32, toggle: &mut bool) -> bool {
        let _t = crate::frames::timed(crate::frames::TOOLING);
        let mut script_cmd = autotest::Command::None;
        // A new autotest.txt is picked up between scripts (several tests in
        // one game session).
        if self.dbg.autotest.as_ref().is_none_or(|s| s.finished()) && log::elapsed() >= self.dbg.autotest_check_next {
            self.dbg.autotest_check_next = log::elapsed() + 2.0;
            if let Some(s) = autotest::Script::load(&self.dir) {
                // A script's `set` overrides end with it: the next plan
                // starts from F8's settings.
                STAND_IN_TEST.store(0, Ordering::Relaxed);
                BULLET_DY.store((-3.0f32).to_bits(), Ordering::Relaxed);
                self.dbg.autotest = Some(s);
            }
        }
        if let Some((b, c)) = &mut self.dbg.mover {
            if let Some(p) = game::body_pose(*b) {
                c.frame(world::to_fpv(grounded(p.pos)), p.rot, dt);
            }
        }
        let tel = self.telemetry();
        let flying = self.flight.is_some();
        let flown = self.dbg.autotest.as_ref().map_or(0, |s| s.flown);
        if let Some(s) = &mut self.dbg.autotest {
            script_cmd = s.step(dt, flying, tel, api);
        }
        let on_path = self.dbg.autotest.as_ref().is_some_and(|s| s.on_path());
        match (&self.flight, self.drone_global()) {
            (Some(f), Some(at)) => self.dbg.inspect.frame(at, f.drone_havok, &f.rooms, on_path),
            _ => self.dbg.inspect.flight_over(),
        }
        let path_flown = self.dbg.autotest.as_ref().is_some_and(|s| s.flown != flown);
        if path_flown {
            self.dbg.inspect.report("the path");
        }
        if self.dbg.laps.is_some() {
            let next = self.laps_step(path_flown);
            if matches!(script_cmd, autotest::Command::None) {
                script_cmd = next;
            }
        }
        self.live_state(tel.heading, tel.speed);
        match &script_cmd {
            autotest::Command::Launch => {
                if self.flight.is_none() {
                    *toggle = true;
                }
            }
            autotest::Command::End => {
                if self.flight.as_ref().is_some_and(|f| f.landing.is_none()) {
                    *toggle = true;
                }
            }
            autotest::Command::Replay(what, v) => self.replay_command(api, what, *v),
            autotest::Command::Return => {
                if self.flight.as_ref().is_some_and(|f| f.landing.is_none() && f.playback.is_none()) {
                    self.request_return();
                }
            }
            autotest::Command::ForceEnd => {
                if self.flight.as_ref().is_some_and(|f| f.landing.is_none()) {
                    self.request_end(true);
                }
            }
            autotest::Command::Preset(name) => {
                if let Some(f) = &self.flight {
                    let c = CString::new(name.as_str()).unwrap_or_default();
                    let r = unsafe { (api.fpv_drone_set_preset)(f.drone, c.as_ptr()) };
                    log!("autotest: preset {name:?} -> {}", fpv::result_name(api, r));
                }
            }
            autotest::Command::Repair => {
                self.repair(api);
            }
            autotest::Command::Lift(m) => {
                if let Some(f) = &mut self.flight {
                    let pos = Vec3::from_array(self.frame.position) + UP * *m;
                    f.teleported(pos);
                    let fwd = f.drone_rot * HOST_FORWARD;
                    let flat = Vec3::new(fwd.x, 0.0, fwd.z).normalize_or(HOST_FORWARD);
                    let yaw = Quat::from_rotation_arc(HOST_FORWARD, flat);
                    rays::new_batch();
                    unsafe { (api.fpv_drone_reset)(f.drone, pos.to_array().as_ptr(), yaw.to_array().as_ptr()) };
                    log!("autotest: drone lifted {m} m to {:.1?}", pos);
                }
            }
            autotest::Command::Goto(area, height) => {
                // straight over the map's origin, at `height` above it
                let target = self.heading_to_legacy(*area, *height);
                let at = self.drone_global();
                let legacy = maps::legacy_maps().into_iter().find(|l| l.block.area() == *area);
                let here = Vec3::from_array(self.frame.position);
                let rot = self.frame.rotation;
                if let (Some((h, y, _)), Some(at), Some(l), Some(f)) = (target, at, legacy, &mut self.flight) {
                    let d = l.origin - at;
                    let to = Vec3::new(here.x + d.x, y, here.z + d.z);
                    f.teleported(to);
                    rays::new_batch();
                    unsafe { (api.fpv_drone_reset)(f.drone, to.to_array().as_ptr(), rot.as_ptr()) };
                    log!("autotest: goto {height} m over {}: drone put at {to:.1?}", maps::name(l.block));
                    if let Some(s) = &mut self.dbg.autotest {
                        s.follow_heading(y, 0.0, h, true);
                    }
                }
            }
            to @ (autotest::Command::GotoAt(_) | autotest::Command::GotoLift(_)) => {
                let target = match *to {
                    autotest::Command::GotoLift(p) => self.lift_plate(p) + UP,
                    autotest::Command::GotoAt(p) => Vec3::from_array(p),
                    _ => return false,
                };
                let at = self.drone_global();
                let here = Vec3::from_array(self.frame.position);
                let rot = self.frame.rotation;
                if let (Some(at), Some(f)) = (at, &mut self.flight) {
                    let to = here + (target - at);
                    f.teleported(to);
                    rays::new_batch();
                    unsafe { (api.fpv_drone_reset)(f.drone, to.to_array().as_ptr(), rot.as_ptr()) };
                    log!("autotest: goto_at overworld {target:.1?}: drone put at {to:.1?}");
                    if let Some(s) = &mut self.dbg.autotest {
                        let fwd = Quat::from_array(rot) * HOST_FORWARD;
                        s.follow_heading(to.y, 0.0, fwd.x.atan2(fwd.z).to_degrees().rem_euclid(360.0), true);
                    }
                }
            }
            autotest::Command::GotoHome(d) => {
                let rot = self.frame.rotation;
                if let Some(f) = &mut self.flight {
                    let to = f.fpv0 + Vec3::from_array(*d);
                    f.teleported(to);
                    rays::new_batch();
                    unsafe { (api.fpv_drone_reset)(f.drone, to.to_array().as_ptr(), rot.as_ptr()) };
                    let back = f.fpv0 - to;
                    let heading = back.x.atan2(back.z).to_degrees().rem_euclid(360.0);
                    log!("autotest: goto_home {d:?}: drone put at {to:.1?}, heading {heading:.0}");
                    if let Some(s) = &mut self.dbg.autotest {
                        s.follow_heading(to.y, 0.0, heading, true);
                    }
                }
            }
            autotest::Command::AimAt(p, pitch) => {
                let target = Vec3::from_array(*p);
                if let Some(at) = self.drone_global() {
                    let d = target - at;
                    let dist = Vec3::new(d.x, 0.0, d.z).length();
                    let heading = d.x.atan2(d.z).to_degrees().rem_euclid(360.0);
                    let y = self.frame.position[1] + d.y;
                    log!("autotest: aim_at overworld {target:.0?} from {at:.0?}: {dist:.0} m away level, {:.0} m up, heading {heading:.0}", d.y);
                    if let Some(s) = &mut self.dbg.autotest {
                        s.follow_heading(y, *pitch * (dist / 150.0).clamp(0.0, 1.0), heading, true);
                    }
                }
            }
            autotest::Command::Go(gates) => self.go(api, gates),
            autotest::Command::Move([ahead, right, up], speed) => {
                if let Some(at) = self.drone_global() {
                    let (s, c) = tel.heading.to_radians().sin_cos();
                    let to = at + Vec3::new(s * ahead + c * right, *up, c * ahead - s * right);
                    // Sideways or back, up or down: still looking ahead.
                    let look = (*ahead <= 0.0 || right.abs().max(up.abs()) > *ahead).then(|| to + Vec3::new(s, 0.0, c) * 200.0);
                    self.go(api, &[crate::acro::Gate { at: to, speed: *speed, roll: 0.0, look }]);
                }
            }
            autotest::Command::Cruise(points, clearance, speed, laps) => self.cruise(points, *clearance, *speed, *laps),
            autotest::Command::Fly(gates, mover, laps) => {
                self.dbg.inspect.start();
                let carrier = self.dbg.mover.filter(|_| *mover).map(|m| m.1);
                let from = if *mover { carrier.map(|_| Vec3::ZERO) } else { self.drone_global().map(|at| Vec3::from_array(self.frame.position) - at) };
                let (Some(from), Some(f)) = (from, &mut self.flight) else {
                    log!("autotest: fly: no flight, or no body chosen");
                    return false;
                };
                let given = gates.clone();
                let gates: Vec<_> = gates.iter().map(|g| crate::acro::Gate { at: g.at + from, look: g.look.map(|l| l + from), ..*g }).collect();
                let Some(p) = crate::acro::Pilot::new(&gates) else {
                    log!("autotest: fly: no path through {} points", gates.len());
                    return false;
                };
                let (at, rot) = p.start();
                let (at, rot) = carrier.map_or((at, rot), |c| (c.place(at), c.turned() * rot));
                f.teleported(at);
                rays::new_batch();
                unsafe { (api.fpv_drone_reset)(f.drone, at.to_array().as_ptr(), rot.to_array().as_ptr()) };
                log!("autotest: fly: {:.0} m through {} points in about {:.1} s, from {at:.1?}{}", p.length(), gates.len(), p.seconds(), carrier.map_or(String::new(), |c| format!(", with {c:.2?}")));
                self.dbg.with_mover = *mover;
                if let Some(s) = &mut self.dbg.autotest {
                    s.fly(p);
                }
                if *laps > 0 {
                    self.to_and_fro(&given, *laps);
                }
            }
            autotest::Command::Warp(row) => {
                if self.flight.is_some() {
                    log!("autotest: warp refused during a flight");
                } else if let Some(target) = maps::warp_to_grace(*row) {
                    self.dbg.start = Some(Start { target, asked: log::elapsed(), tries: 1, settled: None });
                    if let Some(s) = &mut self.dbg.autotest {
                        s.hold();
                    }
                }
            }
            autotest::Command::Spawn(ids, d) => {
                let at = match &self.flight {
                    Some(f) => Some(f.home_havok() + Vec3::new(d[0], 0.0, d[1])),
                    // On foot: (d[0], d[1]) = (right, forward) of the game's
                    // camera, on the ground there.
                    None => game::render_cam().map(|cam| {
                        let (r, _, fw, pos) = game::cam_axes(cam);
                        let flat = |v: Vec3| Vec3::new(v.x, 0.0, v.z).normalize_or_zero();
                        let p = pos + flat(r) * d[0] + flat(fw) * d[1];
                        let ground = game::cast_ray(p + UP * 5.0, -UP * 20.0, game::RAY_FILTER_MAP);
                        ground.map_or(p, |g| g + UP * 0.05)
                    }),
                };
                if let Some(at) = at {
                    crate::pilot::spawn(ids[0], ids[1], ids[2], ids[3], at);
                }
            }
            autotest::Command::FaceHome(h) => {
                if let Some(f) = &self.flight {
                    let d = f.fpv0 - Vec3::from_array(self.frame.position);
                    let heading = d.x.atan2(d.z).to_degrees().rem_euclid(360.0);
                    let y = f.fpv0.y + *h;
                    log!("autotest: face_home: heading {heading:.0}, {:.0} m away", Vec3::new(d.x, 0.0, d.z).length());
                    if let Some(s) = &mut self.dbg.autotest {
                        s.follow_heading(y, 0.0, heading, true);
                    }
                }
            }
            autotest::Command::MaterialScan(r, step, top, hits) => {
                if let Some(f) = &mut self.flight {
                    let scan = Scan::new(*r, *step, *top, *hits);
                    log!("autotest: {} scan of {} points, {step} m apart, around the drone", if *hits { "collision" } else { "material" }, scan.side * scan.side);
                    f.scan = Some(scan);
                }
            }
            autotest::Command::Walk(p, v) => {
                self.dbg.walk = (*v > 0.0).then(|| (Vec3::new(p[0], 0.0, p[1]), *v));
                log!("autotest: walk to overworld ({}, {}) at {v} m/s from {:.1?}", p[0], p[1], game::main_player().and_then(|p| player_global(p)));
            }
            autotest::Command::Place(p) => {
                let target = Vec3::from_array(*p);
                if let Some(pl) = game::main_player() {
                    if let (Some(at), Some(ph)) = (player_global(pl), game::physics(&pl.chr_ins)) {
                        let to = hv(&ph.position) + (target - at);
                        let floor = game::cast_ray(to + UP * 1.5, -UP * 4.0, game::RAY_FILTER_MAP).map(|g| g.y - to.y);
                        let roof = game::cast_ray(to + UP * 0.5, UP * 40.0, game::RAY_FILTER_MAP).map(|g| g.y - to.y);
                        ph.position = game::to_hv(to);
                        ph.chr_proxy_pos_update_requested = true;
                        log!("autotest: character put at overworld {target:.1?} (Havok {to:.1?}) from {at:.1?}; floor {floor:?}, roof {roof:?}");
                    }
                }
            }
            autotest::Command::SaveProbe => crate::saves::probe_write(),
            autotest::Command::Ram(dist) => {
                self.place_before_wall(api, *dist);
            }
            autotest::Command::Sink(m) => {
                if let Some(f) = &self.flight {
                    let to = Vec3::from_array(self.frame.position) - UP * *m;
                    let rot = self.frame.rotation;
                    rays::new_batch();
                    unsafe { (api.fpv_drone_reset)(f.drone, to.to_array().as_ptr(), rot.as_ptr()) };
                    log!("autotest: sink: drone put {m} m lower at {to:.2?} (unannounced)");
                }
            }
            autotest::Command::WatchChrBlock(secs) => {
                if let Some(p) = game::main_player() {
                    let addr = &p.chr_ins.block_id as *const _ as usize;
                    crate::watch::start(addr, *secs);
                }
            }
            autotest::Command::WatchBlock(secs) => {
                if let Some(p) = game::main_player() {
                    let addr = &p.current_block_id as *const _ as usize;
                    crate::watch::start(addr, *secs);
                }
            }
            autotest::Command::Aim(area, height, pitch) => {
                // `height` above the map's origin, held in libfpv's frame
                // and less pitch over the last 150 m, so it stops over it
                if let (Some((h, y, dist)), Some(s)) = (self.heading_to_legacy(*area, *height), &mut self.dbg.autotest) {
                    s.follow_heading(y, *pitch * (dist / 150.0).clamp(0.0, 1.0), h, true);
                }
            }
            autotest::Command::Set(k, v) => {
                match k.as_str() {
                    "carry_ground" => self.sw.carry_ground = *v != 0.0,
                    "force_block" => self.sw.force_block = *v != 0.0,
                    "unpin" => self.sw.unpin = *v != 0.0,
                    "legacy" => self.sw.legacy = *v as u8,
                    "origin_override" => self.sw.origin_override = *v != 0.0,
                    "touch" => self.sw.touch = *v,
                    "touch_frames" => self.sw.touch_frames = *v as u32,
                    "touch_gravity" => self.sw.touch_gravity = *v != 0.0,
                    "touch_reach" => self.sw.touch_reach = *v,
                    "touch_move" => self.sw.touch_move = *v,
                    "legacy_entry" => self.sw.legacy_entry = *v != 0.0,
                    "legacy_block" => self.sw.legacy_block = *v != 0.0,
                    "view" => self.set_view((*v as u32).min(2)),

                    "shadow_debug" => crate::drone3d::SHADOW_DEBUG.store(*v as u32, Ordering::Relaxed),
                    "dump_graces" => maps::dump_graces(),
                    "dump_chrs" => crate::pilot::dump_chrs(if *v > 1.0 { *v as usize } else { 40 }),
                    "dump_gestures" => crate::pilot::dump_gestures(),
                    // Test: BulletParam rows that are blasts (the first `v`).
                    "blast_rows" => crate::blasts::dump_blast_rows(if *v > 1.0 { *v as usize } else { 40 }),
                    // Test: blasts made `bullet_dy` m above the drone (default
                    // 3 m under it).
                    "bullet_dy" => BULLET_DY.store(v.to_bits(), Ordering::Relaxed),
                    // Test: the game makes bullet `v` there.
                    "bullet" => {
                        if let Some(f) = &self.flight {
                            let dy = f32::from_bits(BULLET_DY.load(Ordering::Relaxed));
                            crate::blasts::spawn(*v as i32, f.drone_havok + glam::Vec3::Y * dy);
                        }
                    }
                    "pose_anim" => crate::pilot::set_pose(Some(*v as i32), None),
                    "pose_at" => crate::pilot::set_pose(None, Some((*v * 1000.0) as i32)),
                    "dump_materials" => maps::dump_materials(),
                    // On foot: libfpv's coordinates begin elsewhere from here
                    // on, as after a new start of the game.
                    "new_origin" => {
                        if self.flight.is_none() {
                            world::apply_shift(Vec3::new(1234.5, -67.0, -2345.25) * *v);
                            log!("autotest: libfpv's origin moved; offset now {:.2?}", world::offset());
                        }
                    }
                    // Test: props take damage (1) or not (0), as F8 > Drone.
                    "damage" => {
                        let o = unsafe { (api.fpv_sim_get_options)() };
                        let o = if *v != 0.0 { o & !fpv::FPV_SIM_NO_DAMAGE } else { o | fpv::FPV_SIM_NO_DAMAGE };
                        unsafe { (api.fpv_sim_set_options)(o) };
                        log!("autotest: damage {} (options {o:#x})", if *v != 0.0 { "on" } else { "off" });
                    }
                    // Test: no enemy attacks or moves, and none is in the way
                    // (a flight for the rooms, not for the fights).
                    "quiet" => {
                        let on = *v != 0.0;
                        rays::QUIET.store(on, Ordering::Relaxed);
                        if let Some(d) = dbg_flags() {
                            (d.all_no_attack, d.all_no_move) = (on, on);
                        }
                    }
                    // Test: the bodies of the asset floor `v` (HitGeom), their
                    // layers, and the game's code that puts the coarse one on
                    // another layer within 20 s.
                    "watch_floor" => {
                        let mut watched = false;
                        for (id, b, body, object) in game::bodies().map(|b| b.of_floor(0x8ff0_0000 | *v as u32)).unwrap_or_default() {
                            let layer = body + 0x6c;
                            log!("watch_floor: body {id} at {body:#x}, layer {:x} at {layer:#x}, shape {:#x}, its floor {object:#x}", b.layer, b.shape);
                            if b.layer != 0x37 && !std::mem::replace(&mut watched, true) {
                                crate::watch::start(layer, 20.0);
                            }
                        }
                    }
                    "ray_guard" => rays::GUARD.store(*v != 0.0, Ordering::Relaxed),
                    "dump_maps" => maps::dump_map_info(),
                    "dump_msb" => crate::msb::dump(*v >= 2.0),
                    "dump_doors" => crate::msb::DUMP_DOORS.store(*v != 0.0, Ordering::Relaxed),
                    "dump_hit" => {
                        if let Some(pl) = game::main_player() {
                            crate::msb::dump_hit(maps::current_hit(pl));
                        }
                    }
                    "dump_regions" => maps::dump_play_regions(),
                    // Test: the Havok body under the drone (or the
                    // character), its pose and its bytes.
                    "dump_body" => self.dump_body(),
                    "mesh" => self.sw.mesh = *v != 0.0,
                    // Test: the bodies' collision shapes, and the triangles
                    // within `v` m against the game's rays.
                    "dump_shapes" => {
                        if let Some(o) = self.probe_origin() {
                            crate::shapes::debug::dump(o, v.clamp(5.0, 100.0));
                        }
                    }
                    // Test: moving bodies within `v` m (rays down on a 2 m
                    // grid around the drone or the character).
                    "scan_movers" => self.scan_movers(*v),
                    "scan_grid" => self.scan_grid(*v),
                    // Test: the triangles within `v` m, in overworld metres,
                    // into a file next to the DLL (to plan a `fly` with).
                    "dump_mesh" | "dump_new" => {
                        if let (Some(o), Some(at)) = (self.probe_origin(), self.drone_global().or_else(|| game::main_player().and_then(|p| player_global(p)))) {
                            crate::shapes::debug::save(&self.dir, o, v.clamp(5.0, 400.0), at - o, k == "dump_new");
                        }
                    }
                    // Test: what `dump_mesh` can't read (boxes, hulls, what
                    // moves), felt with rays within `v` m, into such a file.
                    "dump_solids" => {
                        if let (Some(o), Some(at)) = (self.probe_origin(), self.drone_global()) {
                            crate::shapes::debug::feel(&self.dir, o, v.clamp(5.0, 60.0), at - o);
                        }
                    }
                    // Test: a room (its number; less than 0: not any more)
                    // the game draws too; which rooms count now.
                    "room" => {
                        if let Ok(mut m) = crate::rooms::MORE.lock() {
                            let n = v.abs() as usize % 256;
                            m.0[n / 32] = m.0[n / 32] & !(1 << (n % 32)) | ((*v >= 0.0) as u32) << (n % 32);
                        }
                    }
                    "rooms" => {
                        if let Ok(m) = crate::rooms::MORE.lock() {
                            let hit = game::main_player().map_or("none".into(), |p| maps::hit_name(maps::current_hit(p)));
                            log!("rooms: {:?}, and by hand {:?}; the character's floor: {hit}", super::inspect::numbers(m.1), super::inspect::numbers(m.0));
                        }
                    }
                    // Test: the bodies there are and their layers, into a file.
                    "dump_floors" => {
                        if let (Some(o), Some(at)) = (self.probe_origin(), self.drone_global()) {
                            crate::shapes::debug::floors(&self.dir, at - o);
                        }
                    }
                    // Test: whose all is that is within `v` m below the drone,
                    // or ahead of it.
                    "under" | "ahead" => {
                        if let (Some(o), Some(at)) = (self.probe_origin(), self.drone_global()) {
                            let (s, c) = tel.heading.to_radians().sin_cos();
                            let d = if k == "under" { -Vec3::Y } else { Vec3::new(s, 0.0, c) };
                            crate::shapes::debug::line(o, d * v.clamp(1.0, 300.0), at - o);
                        }
                    }
                    // Test: the moved body that stands tallest over its own
                    // origin, for `fly mover`, the drone left where it is (a
                    // mausoleum's ornaments are bodies too, as high up).
                    "pick_mover" => {
                        let tall = |m: &(u32, Vec3, Vec3)| game::body_pose(m.0).map_or(0.0, |p| (p.rot * m.1).y);
                        let pick = MOVED.lock().ok().and_then(|m| m.iter().max_by(|a, b| tall(a).total_cmp(&tall(b))).copied());
                        if let Some((b, ..)) = pick {
                            CHOSEN.store(b, Ordering::Relaxed);
                            self.dbg.mover = game::body_pose(b).map(|p| (b, crate::acro::Carrier::new(world::to_fpv(grounded(p.pos)), p.rot)));
                        }
                        log!("autotest: pick_mover: {:?} at {:.1?}", pick.map(|p| p.0), pick.and_then(|p| game::body_pose(p.0)).map(|p| (p.pos, p.rot)));
                    }
                    // Test: the maps' parts and regions within `v` m of the
                    // character (overworld maps).
                    "dump_near" => {
                        if let Some(g) = game::main_player().and_then(|p| player_global(p)) {
                            crate::msb::dump_near(g, *v);
                        }
                    }
                    // Test: the drone on the lift under it.
                    "lift_log" => {
                        if let Some(f) = &self.flight {
                            lift_log(f, *v);
                        }
                    }
                    // Test: the bodies with a motion of their own within `v`
                    // m that are walkable platforms (a lift): rays down on
                    // them hit them.
                    "scan_platforms" => {
                        if let Some(o) = self.probe_origin() {
                            let list = game::moving_bodies_near(o, v.clamp(1.0, 500.0));
                            let mut n = 0;
                            for (id, motion, p) in &list {
                                let mut hits = 0;
                                let mut top = None;
                                for d in [Vec3::ZERO, Vec3::X * 1.5, -Vec3::X * 1.5, Vec3::Z * 1.5, -Vec3::Z * 1.5] {
                                    let from = p.pos + d + UP * 4.0;
                                    if let Some(h) = game::cast_ray_body(from, -UP * 8.0, game::RAY_FILTER_MAP) {
                                        if h.body == *id {
                                            hits += 1;
                                            top = Some(h.point);
                                        }
                                    }
                                }
                                if hits >= 3 {
                                    n += 1;
                                    log!(
                                        "platform: body {id} (motion {motion}) at {:.2?}, {:.1} m away, top {top:.2?}, {hits} of 5 rays; overworld {:.1?}",
                                        p.pos,
                                        (p.pos - o).length(),
                                        game::main_player().and_then(|pl| player_global(pl)).zip(game::main_player().and_then(|pl| game::physics(&pl.chr_ins)).map(|ph| hv(&ph.position))).map(|(g, h)| g + (p.pos - h))
                                    );
                                }
                            }
                            log!("platforms: {n} among {} bodies with a motion within {v:.0} m of {o:.1?}", list.len());
                        }
                    }
                    // Test: a line for a screen capture outside the game.
                    "shot" => log!("autotest: shot {}", *v as i32),
                    // Test: the stand-in's distance (and half of it back)
                    // instead of F8's; 0: F8's again.
                    "stand_in_distance" => STAND_IN_TEST.store(v.to_bits(), Ordering::Relaxed),
                    // Test: the drone 40 m over the nearest character of
                    // model c<v> (the walking mausoleum: 4355), and logs
                    // where that character is.
                    "over_chr" => self.over_chr(api, *v as i32, 40.0),
                    // Test: the drone `v` m over the highest body seen to
                    // move between two scans (the walking mausoleum's top).
                    "over_mover" => self.over_mover(api, *v),
                    // Test: did the drone ride the chosen mover? 1 marks
                    // where it is on it, 2 compares.
                    "ride_check" => {
                        let b = CHOSEN.load(Ordering::Relaxed);
                        if let (Some(p), Some(f)) = (game::body_pose(b), &self.flight) {
                            let local = p.rot.inverse() * (f.drone_havok - p.pos);
                            let mut r = RIDE.lock().unwrap_or_else(|e| e.into_inner());
                            match (*v >= 2.0, *r) {
                                (true, Some((was_local, was_world))) => {
                                    let on = (local - was_local).length();
                                    let moved = (world::to_fpv(f.drone_havok) - was_world).length();
                                    let under = game::cast_ray_body(f.drone_havok + UP * 0.5, -UP * 4.0, game::RAY_FILTER_MAP);
                                    let still = under.is_some_and(|h| h.body == b);
                                    log!(
                                        "ride: the drone moved {moved:.1} m with mover {b} and {on:.2} m on it, {}{}",
                                        if still { "still on it" } else { "no longer on it" },
                                        // Carried with it: a mausoleum's roof
                                        // moves in jerks of up to 0.3 m, which
                                        // throw the drone some metres along it.
                                        if moved > 5.0 && still && on < 8.0 { "; the drone rode the mover" } else { "" }
                                    );
                                }
                                _ => {
                                    *r = Some((local, world::to_fpv(f.drone_havok)));
                                    log!("ride: the drone at {local:.2?} on mover {b}");
                                }
                            }
                        }
                    }
                    "where_mover" => {
                        let b = CHOSEN.load(Ordering::Relaxed);
                        match (game::body_pose(b), &self.flight) {
                            (Some(p), Some(f)) => log!(
                                "mover {b} at Havok {:.2?} rotation {:.3?}, overworld {:.2?}; the drone {:.2?} from it, {:.1} km/h, agl {:.1?}",
                                p.pos,
                                p.rot,
                                self.drone_global().map(|at| at + (p.pos - f.drone_havok)),
                                f.drone_havok - p.pos,
                                self.frame.speed_kmh,
                                f.agl
                            ),
                            _ => log!("mover {b}: no pose"),
                        }
                    }
                    // Test: the drone 50 m from character c<v>, 20 m up,
                    // facing it (to see it).
                    "face_chr" => self.face_chr(api, *v as i32),
                    // Test: rays down onto character c<v> with each
                    // collision filter: what each one hits.
                    "filters_at_chr" => {
                        if let Some(p) = chr_at(*v as i32) {
                            for (dx, dz) in [(0.0, 0.0), (3.0, 0.0), (-3.0, 0.0), (0.0, 3.0), (0.0, -3.0), (6.0, 6.0)] {
                                let from = p + Vec3::new(dx, 60.0, dz);
                                let mut out = Vec::new();
                                for filter in [0x0200_0058u32, 0x0000_0000, 0x0000_0058, 0x0200_0000, 0x0000_0001, 0x0000_0008, 0x0000_0010, 0x0000_0040, 0x0400_0000, 0x0800_0000, 0x1000_0000, 0x0000_0020, 0x0000_0002, 0x0000_0004, 0xffff_ffff] {
                                    let h = game::cast_ray_body(from, -UP * 120.0, filter);
                                    out.push(match h {
                                        Some(h) => format!(
                                            "{filter:#x}: {:.1} m body {}{}",
                                            from.y - h.point.y,
                                            h.body,
                                            if game::body_pose(h.body).is_some_and(|b| b.moving) { " (motion)" } else { "" }
                                        ),
                                        None => format!("{filter:#x}: -"),
                                    });
                                }
                                log!("filters at c{:04} {p:.1?} +({dx}, {dz}): {}", *v as i32, out.join(", "));
                            }
                        }
                    }
                    "where_chr" => {
                        let d = self.flight.as_ref().map(|f| f.drone_havok);
                        match (chr_at(*v as i32), d) {
                            (Some(p), Some(d)) => log!("chr c{:04} at Havok {p:.2?}; the drone {:.2?} from it", *v as i32, d - p),
                            (Some(p), None) => log!("chr c{:04} at Havok {p:.2?}", *v as i32),
                            _ => log!("chr c{:04}: not loaded", *v as i32),
                        }
                    }
                    // Test: every body with a motion within `v` m (the body
                    // array, not rays: also under roofs).
                    "scan_bodies" => {
                        if let Some(o) = self.probe_origin() {
                            let list = game::moving_bodies_near(o, v.clamp(1.0, 500.0));
                            log!("bodies: {} with a motion within {v:.0} m of {o:.1?} (upright ones listed)", list.len());
                            // Upright: lifts, platforms, assets (not the
                            // bones of the characters' ragdolls).
                            let upright = list.iter().filter(|(_, _, p)| p.rot.x.abs() < 0.05 && p.rot.z.abs() < 0.05);
                            for (id, motion, p) in upright.take(400) {
                                log!("body {id}: motion {motion} at {:.2?} ({:.1} m) rotation {:.3?}", p.pos, (p.pos - o).length(), p.rot);
                            }
                        }
                    }
                    "dump_config" => log!("config: {:?}", config::get()),
                    // Test: how far the character moves between `set mark 1`
                    // and `set mark 2` (keys the game must not get).
                    "mark" => {
                        let at = game::main_player().and_then(|p| player_global(p));
                        match (at, self.dbg.mark) {
                            (Some(p), Some(m)) if *v >= 2.0 => {
                                log!("autotest: the character moved {:.1} m since the mark", (p - m).length())
                            }
                            (Some(p), _) => {
                                self.dbg.mark = Some(p);
                                log!("autotest: mark at {p:.1?}");
                            }
                            (None, _) => log!("autotest: mark: no character position"),
                        }
                    }
                    _ => log!("autotest: unknown switch {k}"),
                }
                log!("autotest: switches now {:?}, ray guard {}", self.sw, rays::GUARD.load(Ordering::Relaxed));
            }
            autotest::Command::None => {}
        }
        matches!(script_cmd, autotest::Command::Launch)
    }

    /// The drone as the test script sees it (from the last frame).
    pub(super) fn telemetry(&self) -> autotest::Telemetry {
        let Some(f) = &self.flight else { return autotest::Telemetry::default() };
        let fwd = f.drone_rot * HOST_FORWARD;
        let heading = fwd.x.atan2(fwd.z).to_degrees().rem_euclid(360.0);
        // Look ahead: the ground 1.5 s along the way counts too, so the
        // height hold climbs before a cliff or a wall rather than at it.
        let v = Vec3::from_array(self.frame.velocity);
        let flat = Vec3::new(v.x, 0.0, v.z);
        let mut agl = f.agl;
        if flat.length() > 2.0 {
            for t in [0.75f32, 1.5] {
                let ahead = f.drone_havok + flat * t;
                // from above the drone, so a slope rising past it is found
                let from = ahead + UP * 60.0;
                if let Some(g) = game::cast_ray(from, -UP * 360.0, game::RAY_FILTER_MAP) {
                    let h = f.drone_havok.y - g.y;
                    agl = Some(agl.map_or(h, |a| a.min(h)));
                }
            }
        }
        autotest::Telemetry {
            agl,
            vy: self.frame.velocity[1],
            heading,
            y: self.frame.position[1],
            pos: self.frame.position,
            speed: Vec3::from_array(self.frame.velocity).length(),
            drone: {
                let rot = Quat::from_array(self.frame.rotation);
                let camera = rot.inverse() * Vec3::from_array(self.frame.camera.forward);
                crate::acro::Drone { pos: Vec3::from_array(self.frame.position), vel: v, rot, uptilt: camera.y.clamp(-1.0, 1.0).asin() }
            },
            mover: self.dbg.mover.filter(|_| self.dbg.with_mover).map(|m| m.1),
            impacts: HITS.fetch_add(self.frame.impact_count, Ordering::Relaxed) + self.frame.impact_count,
        }
    }

    /// Test: where a lift's plate is, at its top (a floor within 1 m of
    /// there) or else at its bottom (overworld metres).
    fn lift_plate(&self, [x, top, bottom, z]: [f32; 4]) -> Vec3 {
        let at = |y: f32| Vec3::new(x, y, z);
        let here = Vec3::from_array(self.frame.position);
        let floor = self.drone_global().and_then(|g| {
            let from = world::to_havok(here + (at(top + 1.0) - g));
            game::cast_ray(from, -UP * 2.0, game::RAY_FILTER_MAP)
        });
        log!("autotest: the lift is at its {}", if floor.is_some() { "top" } else { "bottom" });
        at(if floor.is_some() { top } else { bottom })
    }

    /// The drone's overworld global position (see maps.rs).
    pub(super) fn drone_global(&self) -> Option<Vec3> {
        let f = self.flight.as_ref()?;
        let (_, gx0, gz0, pos0) = f.world_base?;
        let local = pos0 + (Vec3::from_array(self.frame.position) - f.fpv0);
        Some(Vec3::new(gx0 as f32 * 256.0 + local.x, local.y, gz0 as f32 * 256.0 + local.z))
    }


    /// Test (`aim <area>`): the heading from the drone to the origin of the
    /// legacy map with that area number (10 Stormveil, 14 Raya Lucaria).
    /// Also the libfpv-frame height `above` the map's origin.
    pub(super) fn heading_to_legacy(&self, area: u8, above: f32) -> Option<(f32, f32, f32)> {
        let at = self.drone_global()?;
        let Some(l) = maps::legacy_maps().into_iter().find(|l| l.block.area() == area) else {
            log!("autotest: aim: no legacy map m{area:02}");
            return None;
        };
        let d = l.origin - at;
        let heading = d.x.atan2(d.z).to_degrees().rem_euclid(360.0);
        log!(
            "autotest: aim at {} origin {:.0?} from {:.0?}: {:.0} m away level, {:.0} m up, heading {heading:.0}",
            maps::name(l.block),
            l.origin,
            at,
            Vec3::new(d.x, 0.0, d.z).length(),
            d.y
        );
        let y = self.frame.position[1] + d.y + above;
        Some((heading, y, Vec3::new(d.x, 0.0, d.z).length()))
    }


    /// Test: the drone `dist` metres in front of the nearest wall around
    /// it, at its height, upright and facing the wall (`ram` in a script).
    pub(super) fn place_before_wall(&mut self, api: &Api, dist: f32) {
        let Some(f) = &mut self.flight else { return };
        let here = world::to_havok(Vec3::from_array(self.frame.position)) + UP * 0.3;
        let mut best: Option<(f32, Vec3, Vec3)> = None;
        for i in 0..72 {
            let a = (i as f32) * 5.0f32.to_radians();
            let d = Vec3::new(a.sin(), 0.0, a.cos());
            if let Some((t, n)) = game::cast_ray_with_normal(here, d, 80.0, game::RAY_FILTER_MAP) {
                if n.y.abs() < 0.5 && t > dist + 1.0 && best.is_none_or(|b| t < b.0) {
                    best = Some((t, d, n));
                }
            }
        }
        let Some((t, d, n)) = best else {
            log!("autotest: ram: no wall within 80 m around {:.1?}", here);
            return;
        };
        let pos = world::to_fpv(here + d * (t - dist));
        let yaw = Quat::from_rotation_arc(HOST_FORWARD, d);
        f.teleported(pos);
        rays::new_batch();
        unsafe { (api.fpv_drone_reset)(f.drone, pos.to_array().as_ptr(), yaw.to_array().as_ptr()) };
        log!("autotest: ram: wall {t:.1} m away towards {:.2?} (normal {n:.2?}); drone put {dist} m before it at {pos:.2?}", d);
    }

    /// A `warp` on its way (see [`Start`]).
    pub(super) fn start_step(&mut self) {
        let Some(st) = &mut self.dbg.start else { return };
        let now = log::elapsed();
        let at = game::main_player().map(|p| (p.current_block_id, Vec3::new(p.block_position.x, p.block_position.y, p.block_position.z)));
        let here = at.filter(|(b, _)| b.0 != -1).map(|(b, p)| (b, st.target.distance(b, p)));
        let Some((block, dist)) = here else {
            st.settled = None; // loading
            return;
        };
        // In the grace's own map: the game puts the character at the
        // grace's spawn point, which can be hundreds of metres from the
        // row's position (the map's marker); a warp the game won't do
        // lands at the last grace rested at, in another map.
        let near = block.0 == st.target.map.0 || dist.is_some_and(|d| d < START_NEAR);
        match st.settled {
            Some((_, was_near)) if was_near == near => {}
            _ => st.settled = Some((now, near)),
        }
        let (since, _) = st.settled.unwrap();
        if now - since < START_SETTLE || now - st.asked < START_AFTER {
            return;
        }
        let row = st.target.row;
        if near {
            log!(
                "autotest: at the start: grace {row} in {}, {:.1} m from it, {:.1} s after the warp",
                maps::name(block),
                dist.unwrap_or(0.0),
                now - st.asked
            );
        } else if st.tries < START_TRIES && self.flight.is_none() {
            log!(
                "autotest: the warp to grace {row} landed in {} ({}); asking again",
                maps::name(block),
                dist.map_or("another map".to_string(), |d| format!("{d:.0} m from it"))
            );
            if maps::warp_to_grace(row).is_some() {
                st.tries += 1;
                st.asked = now;
                st.settled = None;
                return;
            }
        } else {
            log!(
                "autotest: the warp to grace {row} failed: the character is in {} after {} tries",
                maps::name(block),
                st.tries
            );
        }
        self.dbg.start = None;
        if let Some(s) = &mut self.dbg.autotest {
            s.resume();
        }
    }

    /// Test, on foot: one frame of `walk`.
    pub(super) fn walk_step(&mut self, dt: f32) {
        let Some((target, speed)) = self.dbg.walk else { return };
        let Some(p) = game::main_player() else { return };
        let Some(at) = player_global(p) else { return };
        let Some(ph) = game::physics(&p.chr_ins) else { return };
        let d = Vec3::new(target.x - at.x, 0.0, target.z - at.z);
        let now = log::elapsed();
        if now >= self.dbg.walk_log_next {
            self.dbg.walk_log_next = now + 0.5;
            // Is Stormveil's collision there? A ray down at its main gate.
            let gate = maps::legacy_maps().into_iter().find(|l| l.block.area() == 10).map(|l| l.origin + Vec3::new(-28.5, -1.8, -18.6));
            let probe = gate.and_then(|g| {
                let from = hv(&ph.position) + (g - at) + UP * 20.0;
                game::cast_ray(from, -UP * 60.0, game::RAY_FILTER_MAP).map(|h| h.y - (hv(&ph.position).y + (g.y - at.y)))
            });
            log!(
                "walk: at overworld {at:.1?}, {:.1} m to go, on ground {}, falling {}, hit {}, play region {}, gate probe {:?}",
                d.length(),
                ph.standing_on_solid_ground,
                ph.is_falling,
                maps::hit_name(maps::current_hit(p)),
                p.play_region_id,
                probe
            );
        }
        if d.length() < 0.3 {
            log!("walk: arrived at {at:.1?}");
            self.dbg.walk = None;
            return;
        }
        let step = d.normalize() * (speed * dt.clamp(0.0, 0.1)).min(d.length());
        let mut pos = hv(&ph.position) + step;
        // Along the floor: up a step or a slope of up to 0.5 m, never up a
        // wall, never off a ledge (stop at a drop of more than 3 m).
        match game::cast_ray(pos + UP * 0.5, -UP * 3.5, game::RAY_FILTER_MAP) {
            Some(g) => {
                if g.y > pos.y {
                    pos.y = g.y + 0.02;
                }
            }
            None => {
                log!("walk: a drop ahead at {at:.1?}; stopped");
                self.dbg.walk = None;
                return;
            }
        }
        ph.position = game::to_hv(pos);
        ph.chr_proxy_pos_update_requested = true;
    }

    /// `save.request` next to the DLL (the test harness, before it stops the
    /// game): asks the game to save, as it does after picking something up.
    pub(super) fn poll_save_request(&mut self) {
        let now = log::elapsed();
        if now < self.save_check_next {
            return;
        }
        self.save_check_next = now + 1.0;
        let req = self.dir.join("save.request");
        if req.exists() {
            let _ = std::fs::remove_file(&req);
            request_save("test harness");
        }
        #[cfg(coverage)]
        {
            let req = self.dir.join("coverage.request");
            if req.exists() {
                let _ = std::fs::remove_file(&req);
                write_coverage(&self.dir.join("libfpv_eldenring.profraw"));
            }
        }
    }

    /// Diagnostics (debug builds): the character, the game camera and a
    /// sweep of rays, every 2 s; the first 8 times in a session, and always
    /// with `probe = 1` in the ini.
    pub(super) fn probe(&mut self) {
        let now = log::elapsed();
        if now < self.dbg.probe_next {
            return;
        }
        self.dbg.probe_next = now + 2.0;
        self.dbg.probes_left = self.dbg.probes_left.saturating_sub(1);
        let Some(player) = game::main_player() else { return };
        let Some(phys) = game::physics(&player.chr_ins) else { return };
        let Some(cam) = game::render_cam() else { return };
        let feet = hv(&phys.position);
        let (r, u, f, p) = cam_axes(cam);
        let triple = r.cross(u).dot(f);
        let to_player = (feet + UP * 1.2 - p).normalize_or_zero();
        let q = Quat::from_array([phys.orientation.0, phys.orientation.1, phys.orientation.2, phys.orientation.3]);
        log!(
            "probe: feet {:.2?} block {:?} blockpos ({:.2},{:.2},{:.2}) yaw {:.2} | q*Z {:.2?} q*-Z {:.2?} | cam pos {:.2?} r {:.2?} u {:.2?} f {:.2?} | r x u . f = {triple:.2}, f . to_player = {:.2} | fov {:.4} aspect {:.3} near {:.3} far {:.1} mask {:#x} | offset {:.2?}",
            feet,
            player.current_block_id,
            player.block_position.x,
            player.block_position.y,
            player.block_position.z,
            player.block_position.yaw,
            q * Vec3::Z,
            q * -Vec3::Z,
            p,
            r,
            u,
            f,
            f.dot(to_player),
            cam.fov,
            cam.aspect_ratio,
            cam.near_plane,
            cam.far_plane,
            game::camera().map(|c| c.camera_mask).unwrap_or(0),
            world::offset()
        );
        // A sweep of rays: straight down, and 8 directions 50 m out.
        let chest = feet + UP * 1.0;
        let t0 = std::time::Instant::now();
        let down = game::cast_ray_with_normal(chest, -UP, 20.0, game::RAY_FILTER_MAP);
        let mut around = Vec::new();
        for i in 0..8 {
            let a = i as f32 * std::f32::consts::FRAC_PI_4;
            let d = Vec3::new(a.sin(), 0.0, a.cos());
            around.push(game::cast_ray_with_normal(chest, d, 50.0, game::RAY_FILTER_MAP).map(|(t, _)| t));
        }
        let us = t0.elapsed().as_micros();
        log!("probe rays ({us} us for 9 rays with normals): down {down:.2?}; around {around:.1?}");
    }
}

/// The coverage counters so far, written to `path` (system test coverage:
/// `tools\systest.ps1 -Coverage` builds with `-C instrument-coverage`, which
/// links the profiler runtime and sets `cfg(coverage)`). The game is
/// stopped by its PID, so the runtime's own write at exit never runs.
#[cfg(coverage)]
fn write_coverage(path: &std::path::Path) {
    unsafe extern "C" {
        fn __llvm_profile_set_filename(name: *const std::ffi::c_char);
        fn __llvm_profile_write_file() -> i32;
    }
    // The runtime keeps the pointer: the name lives for the session.
    let name = std::ffi::CString::new(path.to_string_lossy().into_owned()).unwrap_or_default();
    let name: &'static std::ffi::CStr = Box::leak(name.into_boxed_c_str());
    let r = unsafe {
        __llvm_profile_set_filename(name.as_ptr());
        __llvm_profile_write_file()
    };
    log!("coverage: counters written to {} ({r})", path.display());
}
