//! libfpv's world as the game's own collision triangles: the meshes of the
//! game's Havok world around the drone (`shapes.rs`), given to libfpv as
//! surface objects.
//!
//! Every frame of a flight ([`frame`], on the game's thread, a fraction of a
//! millisecond):
//! - look through a part of the game's bodies for meshes near the drone and
//!   where it will be in a second, on the layers the map's rays hit;
//! - copy the ones not seen before: the game may free them, so they are
//!   copied here and nowhere else;
//! - decide which pieces libfpv should have, the nearest first;
//! - say where the bodies that move are (lifts, doors, the walking
//!   mausoleums): their pieces ride with them, and carry a drone set down on
//!   them as they carry the game's characters ([`CARRIES`]).
//!
//! A worker thread decodes the copies, cuts them into pieces and hands those
//! to libfpv one at a time. libfpv keeps its world locked while it takes
//! triangles, so its next tick waits for that on the game's thread: 400,000
//! at once (`fpv_static_surfaces_load`) are a hitch of 100 ms from whichever
//! thread, a piece of 2000 is nothing to notice (`collision_lab::loading`).
//!
//! Everything else stays with the rays (`rays.rs`), libfpv takes both at
//! once: what isn't a mesh (boxes, capsules, cylinders, hulls, compounds),
//! what isn't loaded yet, and what is far away. A ray that hits a triangle
//! libfpv has is a miss ([`covers`]): it finds that one itself.
//!
//! While the player has libfpv's collision view on (F8), libfpv projects and
//! sorts all these triangles for every frame of the game's, 80 ms of it and
//! more (`collision_lab::view`): then it gets those near the drone only
//! ([`drawn`]), and a smaller display to draw them on ([`many_drawn`]).
//!
//! All in libfpv's steady frame (`world.rs`): the game's re-basing moves
//! every body and the offset, and so nothing here.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use glam::{Quat, Vec3};

use crate::fpv::{self, Api, fpv_mesh, fpv_transform};
use crate::game::{self, Bodies, BodyPose, BodyShape};
use crate::shapes::{self, Key, Mesh, Tree, Tri};
use crate::{log, log_every, world};

/// Pieces this near the drone's way are given to libfpv (m)...
const LOAD: f32 = 40.0;
/// ... and taken back this much farther away (times their distance).
const KEEP: f32 = 1.5;
/// ... but nearer ones only while libfpv's overlay draws more vertices than
/// this (its collision view; 100,000 are about 5 ms), down to [`NEAR`], and
/// farther ones again, a little at each choice, while it draws few.
const MANY: u32 = 100_000;
const FEW: u32 = 40_000;
const NEAR: f32 = 4.0;
/// The view is off when the overlay draws no more than this.
const VIEW_OFF: u32 = 1000;
const FARTHER: f32 = 1.02;
/// Meshes are copied and decoded from here on, and forgotten past
/// [`FORGET`] (m).
const FOLLOW: f32 = 60.0;
const FORGET: f32 = 90.0;
/// The drone's way: where it is now and at its speed after these times (s).
const AHEAD: [f32; 3] = [0.0, 0.5, 1.0];
/// Triangles in a piece, at most.
const PIECE: usize = 2000;
/// Pieces libfpv has at once, at most (the nearest).
const MAX_PIECES: usize = 400;
/// Pieces asked of the worker at once.
const PENDING: usize = 4;
/// The worker's pause after a piece, for libfpv's ticks.
const PAUSE: Duration = Duration::from_millis(3);
/// Body slots looked at in a frame, at most, and the time looking and
/// copying may take (it stops at the first of the two; a mesh being copied
/// is copied whole).
const SCAN: u32 = 1000;
const BUDGET: Duration = Duration::from_micros(400);
/// Frames between two choices of the pieces to have.
const CHOOSE: u32 = 6;
/// A body moves when it goes this far (m, radians)...
const MOVED: f32 = 0.005;
const TURNED: f32 = 0.0005;
/// ... and until it has stood still for this long (s): libfpv takes the
/// speed of a surface from its poses, a last one that stands still too.
const SETTLE: f64 = 0.5;
/// While something moves, the frames libfpv is told of are in turn this much
/// longer and shorter than the game's (s): [`uneven`].
const UNEVEN: f32 = 0.00025;
/// A body that goes farther than this in a frame didn't move there (m).
const JUMP: f32 = 2.0;
/// How far outside a piece's bounds a ray's hit is still its own (m).
const EDGE: f32 = 0.02;
/// How near the origins of the bodies of one moving thing are (m): one of
/// a lift's at 14 m/s is up to a frame ahead of the other.
const TWIN: f32 = 0.5;
/// After libfpv refused a piece: how long until the next one (s).
const RETRY: f64 = 2.0;

/// libfpv's material for what moves (0, its default, is all the rest).
pub const CARRIES: u8 = 1;

/// Tells libfpv the materials: `CARRIES` is its default for a hard surface,
/// but a drone resting on it doesn't slide.
pub fn set_materials(api: &Api) {
    let m = fpv::fpv_material { restitution: 0.2, friction: 0.55, flags: fpv::FPV_MATERIAL_CARRIES };
    let r = unsafe { (api.fpv_material_set)(CARRIES, &m) };
    if r != fpv::FPV_OK {
        log!("fpv_material_set: {}", fpv::result_name(api, r));
    }
}

/// A part of a mesh, as one of libfpv's surface objects: its triangles
/// around the middle of its bounds (libfpv looks for objects by a sphere
/// around their origin).
struct Piece {
    mid: Vec3,
    lo: Vec3,
    hi: Vec3,
    triangles: Vec<Tri>,
}

/// Cuts a mesh's triangles into pieces, neighbours together.
fn pieces(mut tris: Vec<Tri>) -> Vec<Piece> {
    // (One with no area has no side to be hit on.)
    tris.retain(|[a, b, c]| a.is_finite() && b.is_finite() && c.is_finite() && (*b - *a).cross(*c - *a).length_squared() > 0.0);
    let mut out = Vec::new();
    cut(&mut tris, &mut out);
    out
}

fn cut(tris: &mut [Tri], out: &mut Vec<Piece>) {
    if tris.is_empty() {
        return;
    }
    let (mut lo, mut hi) = (Vec3::MAX, Vec3::MIN);
    for v in tris.as_flattened() {
        (lo, hi) = (lo.min(*v), hi.max(*v));
    }
    if tris.len() <= PIECE {
        let mid = (lo + hi) * 0.5;
        let triangles = tris.iter().map(|t| t.map(|v| v - mid)).collect();
        out.push(Piece { mid, lo, hi, triangles });
        return;
    }
    // In two halves along its longest side.
    let d = hi - lo;
    let axis = if d.x >= d.y && d.x >= d.z { 0 } else if d.y >= d.z { 1 } else { 2 };
    let at = |t: &Tri| t[0][axis] + t[1][axis] + t[2][axis];
    let half = tris.len() / 2;
    tris.select_nth_unstable_by(half, |a, b| at(a).total_cmp(&at(b)));
    let (a, b) = tris.split_at_mut(half);
    cut(a, out);
    cut(b, out);
}

/// Where a body is, in libfpv's frame.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Pose {
    pos: Vec3,
    rot: Quat,
}

impl Pose {
    fn of(p: &BodyPose) -> Pose {
        Pose { pos: world::to_fpv(p.pos), rot: p.rot }
    }

    fn local(&self, p: Vec3) -> Vec3 {
        self.rot.inverse() * (p - self.pos)
    }

    /// Where it will be this part of a frame from now, by its way since the
    /// frame before, when it was at `o`.
    fn on(&self, o: &Pose, part: f32) -> Pose {
        let way = self.pos - o.pos;
        if part == 0.0 || way.length() > JUMP {
            return *self;
        }
        let turn = Quat::IDENTITY.slerp((self.rot * o.rot.inverse()).normalize(), part);
        Pose { pos: self.pos + way * part, rot: (turn * self.rot).normalize() }
    }

    fn moved_from(&self, o: &Pose) -> bool {
        (self.pos - o.pos).length() > MOVED || (o.rot.inverse() * self.rot).xyz().length() * 2.0 > TURNED
    }

    /// The transform of a piece of the body.
    fn piece(&self, mid: Vec3) -> fpv_transform {
        fpv_transform { position: (self.pos + self.rot * mid).to_array(), rotation: self.rot.to_array(), scale: [1.0; 3] }
    }

    /// The drone's way seen from the body.
    fn way(&self, way: &[Vec3; 3]) -> [Vec3; 3] {
        way.map(|p| self.local(p))
    }
}

/// How near the box `lo` to `hi` the way comes.
fn distance(way: &[Vec3; 3], lo: Vec3, hi: Vec3) -> f32 {
    way.iter().map(|p| (p.clamp(lo, hi) - *p).length()).fold(f32::MAX, f32::min)
}

/// A piece of a body: not libfpv's, asked of the worker, or libfpv's (as
/// this object, last said to be there).
#[derive(Clone, Copy, PartialEq)]
enum Slot {
    Out,
    Asked,
    In { object: u32, at: Pose },
}

/// A body of the game's near the drone's way, with a mesh.
struct Body {
    key: Key,
    shape: BodyShape,
    lo: Vec3,
    hi: Vec3,
    /// This body and no later one in the same slot of the game's.
    serial: u32,
    now: Pose,
    /// Where it was when it last went [`MOVED`], and until when it moves.
    was: Pose,
    moves_until: f64,
    /// It can move, or was seen to: its pieces are [`CARRIES`].
    carries: bool,
    /// Its pieces, once its mesh is decoded.
    slots: Vec<Slot>,
}

/// A mesh the bodies near the drone have (several may have the same).
enum Shape {
    Wanted,
    Decoding,
    Ready(Arc<[Piece]>),
    /// Nothing for libfpv: its rays say what is there.
    None,
}

enum Job {
    Decode(Key, Tree),
    Create { body: u32, serial: u32, mesh: Arc<[Piece]>, piece: usize, at: Pose },
    Delete(u32),
}

/// What was read of a shape: a mesh and its bounds, or another shape.
#[derive(Clone, Copy)]
struct Seen {
    mesh: Option<(Vec3, Vec3)>,
    /// Read it again from this round on.
    until: u32,
}

/// The longest of each in some time: [`frame`], libfpv's tick, the game's
/// frame (ms).
#[derive(Default, Clone, Copy)]
struct Worst {
    step: f32,
    tick: f32,
    frame: f32,
}

impl Worst {
    fn or(self, o: Worst) -> Worst {
        Worst { step: self.step.max(o.step), tick: self.tick.max(o.tick), frame: self.frame.max(o.frame) }
    }
}

/// A stretch of loading: since when, the pieces and triangles libfpv took.
#[derive(Default)]
struct Loading {
    from: f64,
    pieces: usize,
    triangles: usize,
    worst: Worst,
}

#[derive(Default)]
struct State {
    bodies: HashMap<u32, Body>,
    shapes: HashMap<Key, Shape>,
    seen: HashMap<usize, Seen>,
    /// The next body slot to look at, and how many times all were.
    next: u32,
    round: u32,
    /// The layers the map's rays hit, as of this round.
    layers: Option<u128>,
    serial: u32,
    frames: u32,
    /// How far libfpv's frames are ahead of the game's (s), and what part of
    /// this frame that is ([`uneven`]).
    ahead: f32,
    part: f32,
    /// Pieces to ask of the worker, the last one first: body, its serial,
    /// its mesh, which piece.
    wanted: Vec<(u32, u32, Arc<[Piece]>, usize)>,
    jobs: VecDeque<Job>,
    /// Pieces the worker has been asked for and hasn't answered.
    asked: usize,
    refused_at: Option<f64>,
    /// Pieces libfpv has, and their triangles.
    count: (usize, usize),
    /// How near pieces must be while libfpv draws many; None: [`LOAD`].
    reach: Option<f32>,
    /// When libfpv's last tick began.
    ticked: Option<Instant>,
    loading: Option<Loading>,
    /// Since the last status line.
    worst: Worst,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Default::default);
static WORK: Condvar = Condvar::new();
/// Vertices in the last frame of libfpv's overlay.
pub(crate) static DRAWN: AtomicU32 = AtomicU32::new(0);
/// Whether they were more than [`MANY`] since the view is on.
static MANY_DRAWN: AtomicBool = AtomicBool::new(false);

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|p| p.into_inner())
}

/// libfpv's functions for the worker.
#[derive(Clone, Copy)]
struct Calls {
    create: unsafe extern "C" fn(*const fpv_mesh, *const fpv_transform, *mut u32) -> fpv::fpv_result,
    delete: unsafe extern "C" fn(u32) -> fpv::fpv_result,
}

impl Calls {
    fn of(api: &Api) -> Calls {
        Calls { create: api.fpv_surface_object_create, delete: api.fpv_surface_object_delete }
    }
}

/// Before libfpv's tick, every frame of a flight: `drone` in Havok
/// coordinates, its `velocity`. Off: libfpv's triangles are taken back.
pub fn frame(api: &Api, on: bool, drone: Vec3, velocity: Vec3) {
    if !on {
        take_back();
        return;
    }
    let start = Instant::now();
    let now = log::elapsed();
    let at = world::to_fpv(drone);
    let way = AHEAD.map(|t| at + if velocity.is_finite() { velocity * t } else { Vec3::ZERO });
    let mut moves = Vec::new();
    let mut s = state();
    match game::bodies() {
        Some(b) => {
            s.follow(&b, now, &mut moves);
            s.scan(&b, &way, start);
            s.copy(&b, &way, start);
        }
        None => s.forget_all(),
    }
    s.frames = s.frames.wrapping_add(1);
    if s.frames.is_multiple_of(CHOOSE) {
        s.choose(&way, now);
    }
    s.ask(now);
    let work = !s.jobs.is_empty();
    drop(s);
    // (Without the lock: libfpv may be busy with the worker's piece.)
    for (object, at) in &moves {
        let r = unsafe { (api.fpv_surface_object_move)(*object, at) };
        if r != fpv::FPV_OK {
            log_every!(5.0, "fpv_surface_object_move: {}", fpv::result_name(api, r));
        }
    }
    if work {
        start_worker(Calls::of(api));
        WORK.notify_one();
    }
    state().note(Worst { step: start.elapsed().as_secs_f32() * 1e3, ..Default::default() });
}

/// The frame time to tell libfpv for the game's, `dt`; before [`frame`].
///
/// libfpv works out by itself whether a host moves its surfaces before or
/// after its tick: by which of the two times the poses lie on a smooth path.
/// But the game's frames are all of one length, on which both are as smooth,
/// and its guess changed now and then: a lift at 13 m/s jumped by a frame's
/// way, 0.22 m, up into the drone on it, which flew off. So while something
/// moves, every other frame is a little longer and the next one shorter, and
/// the pieces are where they are at those times: smooth by the right one only
/// (`collision_lab::lift`).
pub fn uneven(dt: f32) -> f32 {
    let mut s = state();
    // (The game stands still, or nearly: another time.)
    if dt < 4.0 * UNEVEN {
        s.part = 0.0;
        return dt;
    }
    let now = log::elapsed();
    let ahead = if s.ahead == 0.0 && s.bodies.values().any(|b| now < b.moves_until) { UNEVEN } else { 0.0 };
    let told = dt + ahead - s.ahead;
    (s.ahead, s.part) = (ahead, ahead / dt);
    told
}

/// How long libfpv's tick took, and when it began: the frame is the time
/// since the one before (the game's own frame time ends at 50 ms).
pub fn took(tick: Duration, began: Instant) {
    let mut s = state();
    let frame = s.ticked.replace(began).map_or(Duration::ZERO, |t| began.saturating_duration_since(t));
    s.note(Worst { step: 0.0, tick: tick.as_secs_f32() * 1e3, frame: frame.as_secs_f32() * 1e3 });
}

/// How many vertices libfpv's overlay has this frame (the render thread).
pub fn drawn(vertices: u32) {
    DRAWN.store(vertices, Ordering::Relaxed);
    if vertices > MANY {
        MANY_DRAWN.store(true, Ordering::Relaxed);
    } else if vertices <= VIEW_OFF {
        MANY_DRAWN.store(false, Ordering::Relaxed);
    }
}

/// Whether libfpv's collision view is on and draws, or has drawn, too many
/// vertices: how many a triangle has goes with its size on the display
/// (`input.rs`).
pub fn many_drawn() -> bool {
    MANY_DRAWN.load(Ordering::Relaxed)
}

/// Whether libfpv has the triangles of the game's body `body` at `at`
/// (libfpv's frame), where a ray hit it.
pub fn covers(body: u32, at: Vec3) -> bool {
    let s = state();
    s.bodies.get(&body).is_some_and(|b| s.has(b, at, EDGE))
}

/// Whether the game's body `body` is on the move ([`MOVED`] in the last
/// [`SETTLE`]).
pub fn moves(body: u32) -> bool {
    state().bodies.get(&body).is_some_and(|b| log::elapsed() < b.moves_until)
}

/// Whether a body at `pos` is another one of a thing on the move whose
/// triangles are here (libfpv's frame): a lift has its plate as a mesh and
/// often a plain slab on it, with the same origin, half a frame ahead of it.
pub fn moves_with(pos: Vec3) -> bool {
    let now = log::elapsed();
    state().bodies.values().any(|b| now < b.moves_until && (b.now.pos - pos).length() < TWIN)
}

/// The same, and libfpv has its triangles around `at`.
pub fn covers_with(pos: Vec3, at: Vec3) -> bool {
    let s = state();
    let now = log::elapsed();
    s.bodies.values().filter(|b| now < b.moves_until && (b.now.pos - pos).length() < TWIN).any(|b| s.has(b, at, TWIN))
}

/// At the end of a flight: libfpv's triangles are taken back.
pub fn clear() {
    state().ticked = None;
    take_back();
}

fn take_back() {
    let mut s = state();
    s.reach = None;
    if s.bodies.is_empty() && s.shapes.is_empty() {
        return;
    }
    s.forget_all();
    s.shapes.clear();
    s.seen.clear();
    (s.next, s.loading, s.count) = (0, None, (0, 0));
    drop(s);
    WORK.notify_one();
}

/// For the status line: what libfpv has, and the longest step, tick and
/// frame since the last one.
pub fn summary() -> String {
    let mut s = state();
    let w = std::mem::take(&mut s.worst);
    let drawn = DRAWN.load(Ordering::Relaxed);
    let view = if drawn > VIEW_OFF && many_drawn() { format!(", drawn with {drawn} vertices") } else { String::new() };
    format!("{} pieces ({} triangles) step {:.1} tick {:.1} frame {:.0} ms{view}", s.count.0, s.count.1, w.step, w.tick, w.frame)
}

/// Gives the tables' spare room back, and tells what they hold: with bodies
/// coming and going one doubles sooner or later, once, however few it has
/// (`src/memory.rs` counts what is held).
#[cfg(feature = "debug-tools")]
pub fn trim() -> String {
    let mut s = state();
    s.bodies.shrink_to_fit();
    s.shapes.shrink_to_fit();
    s.seen.shrink_to_fit();
    format!("{} bodies, {} meshes, {} shapes seen", s.bodies.len(), s.shapes.len(), s.seen.len())
}

/// As at the game's start (unit tests).
#[cfg(test)]
pub fn reset() {
    *state() = State::default();
    drawn(0);
}

impl State {
    fn note(&mut self, w: Worst) {
        self.worst = self.worst.or(w);
        if let Some(l) = &mut self.loading {
            l.worst = l.worst.or(w);
        }
    }

    /// Whether libfpv has every piece of `b` around `at` (libfpv's frame),
    /// `edge` m around their bounds, and there is one.
    fn has(&self, b: &Body, at: Vec3, edge: f32) -> bool {
        let Some(Shape::Ready(mesh)) = self.shapes.get(&b.key) else { return false };
        let p = b.now.local(at);
        let mut there = false;
        for (piece, slot) in mesh.iter().zip(&b.slots) {
            if p.cmpge(piece.lo - edge).all() && p.cmple(piece.hi + edge).all() {
                if !matches!(slot, Slot::In { .. }) {
                    return false;
                }
                there = true;
            }
        }
        there
    }

    /// The bodies known: still there, and where. `moves`: the objects to
    /// move, and where to.
    fn follow(&mut self, bodies: &Bodies, now: f64, moves: &mut Vec<(u32, fpv_transform)>) {
        let mut gone = Vec::new();
        let part = self.part;
        for (&id, b) in &mut self.bodies {
            let pose = match bodies.shape(id) {
                Some(shape) if shape == b.shape => bodies.pose(id),
                _ => None,
            };
            let Some(pose) = pose else {
                gone.push(id);
                continue;
            };
            let before = std::mem::replace(&mut b.now, Pose::of(&pose));
            if b.now.moved_from(&b.was) {
                if b.moves_until == 0.0 {
                    log_every!(1.0, "moving surface: body {id}'s triangles, at {:.2?}", b.now.pos);
                }
                // Its pieces again, as ones that carry (the rays stand in
                // for them meanwhile).
                if !b.carries {
                    b.carries = true;
                    for slot in &mut b.slots {
                        if let Slot::In { object, .. } = *slot {
                            *slot = Slot::Out;
                            self.jobs.push_back(Job::Delete(object));
                        }
                    }
                }
                b.was = b.now;
                b.moves_until = now + SETTLE;
            }
            let Some(Shape::Ready(mesh)) = self.shapes.get(&b.key) else { continue };
            for (piece, slot) in mesh.iter().zip(&mut b.slots) {
                let Slot::In { object, at } = slot else { continue };
                if now < b.moves_until || b.now.moved_from(at) {
                    *at = b.now;
                    moves.push((*object, b.now.on(&before, part).piece(piece.mid)));
                }
            }
        }
        for id in gone {
            self.forget(id);
        }
    }

    /// Looks at the next slots of the game's bodies for meshes on the way.
    fn scan(&mut self, bodies: &Bodies, way: &[Vec3; 3], start: Instant) {
        if self.next == 0 {
            self.layers = shapes::map_layers();
        }
        let layers = self.layers.unwrap_or(0);
        for n in 1..=SCAN {
            if self.next >= bodies.count() {
                self.end_round();
                return;
            }
            let id = self.next;
            self.next += 1;
            self.look(bodies, id, layers, way);
            if n % 32 == 0 && start.elapsed() > BUDGET {
                return;
            }
        }
    }

    fn look(&mut self, bodies: &Bodies, id: u32, layers: u128, way: &[Vec3; 3]) {
        let shape = bodies.shape(id).filter(|b| layers >> b.layer & 1 != 0);
        let known = self.bodies.get(&id).map(|b| b.key);
        let Some(shape) = shape else {
            // (Its layer is one the rays pass now: a door that opened.)
            if known.is_some() {
                self.forget(id);
            }
            return;
        };
        if let Some(key) = known {
            // Another mesh where the first was, once the game has freed it?
            if Mesh::of(shape.shape).is_some_and(|m| m.key == key) {
                return;
            }
            self.forget(id);
            self.seen.remove(&shape.shape);
        }
        let Some((lo, hi)) = self.bounds(shape.shape) else { return };
        let Some((pose, carries)) = bodies.pose(id).map(|p| (Pose::of(&p), p.moving)) else { return };
        if distance(&pose.way(way), lo, hi) > FOLLOW {
            return;
        }
        let Some(m) = Mesh::of(shape.shape) else { return };
        self.serial = self.serial.wrapping_add(1);
        self.shapes.entry(m.key).or_insert(Shape::Wanted);
        self.bodies.insert(
            id,
            Body { key: m.key, shape, lo: m.lo, hi: m.hi, serial: self.serial, now: pose, was: pose, moves_until: 0.0, carries, slots: Vec::new() },
        );
    }

    /// The bounds of the mesh `shape` is (None: no mesh), read once every
    /// few rounds: there are thousands.
    fn bounds(&mut self, shape: usize) -> Option<(Vec3, Vec3)> {
        if let Some(s) = self.seen.get(&shape).filter(|s| self.round < s.until) {
            return s.mesh;
        }
        let mesh = Mesh::of(shape).map(|m| (m.lo, m.hi));
        self.seen.insert(shape, Seen { mesh, until: self.round + 4 + (shape >> 6) as u32 % 8 });
        mesh
    }

    /// All slots were looked at: forget what no body has any more.
    fn end_round(&mut self) {
        self.next = 0;
        self.round += 1;
        let round = self.round;
        self.seen.retain(|_, s| round <= s.until);
        let bodies = &self.bodies;
        self.shapes.retain(|k, _| bodies.values().any(|b| b.key == *k));
    }

    /// Copies the meshes not seen before, the nearest first.
    fn copy(&mut self, bodies: &Bodies, way: &[Vec3; 3], start: Instant) {
        if !self.shapes.values().any(|s| matches!(s, Shape::Wanted)) {
            return;
        }
        let mut near: Vec<(f32, u32)> = self
            .bodies
            .iter()
            .filter(|(_, b)| matches!(self.shapes.get(&b.key), Some(Shape::Wanted)))
            .map(|(id, b)| (distance(&b.now.way(way), b.lo, b.hi), *id))
            .collect();
        near.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        for (i, (_, id)) in near.into_iter().enumerate() {
            if i > 0 && start.elapsed() > BUDGET {
                return;
            }
            let key = self.bodies[&id].key;
            if !matches!(self.shapes.get(&key), Some(Shape::Wanted)) {
                continue; // Another body's, copied just now.
            }
            let Some(m) = bodies.shape(id).and_then(|b| Mesh::of(b.shape)).filter(|m| m.key == key) else {
                self.forget(id);
                continue;
            };
            let shape = match m.copy() {
                Some(tree) => {
                    self.jobs.push_back(Job::Decode(key, tree));
                    Shape::Decoding
                }
                None => {
                    log_every!(5.0, "mesh: body {id}'s couldn't be read; its rays stay");
                    Shape::None
                }
            };
            self.shapes.insert(key, shape);
        }
    }

    /// How near the drone's way pieces must be: [`LOAD`], or less while
    /// libfpv's overlay draws too many of them.
    fn reach(&mut self) -> f32 {
        let (vertices, reach) = (DRAWN.load(Ordering::Relaxed), self.reach.unwrap_or(LOAD));
        let next = if vertices > MANY {
            // (On a surface they grow with the square of the distance.)
            let next = (reach * (MANY as f32 * 0.5 / vertices as f32).sqrt()).max(NEAR);
            if next < reach {
                log_every!(5.0, "mesh: libfpv's overlay draws {vertices} vertices (its collision view); triangles within {next:.0} m, not {reach:.0}");
            }
            next
        } else if vertices < FEW {
            reach * FARTHER
        } else {
            reach
        };
        self.reach = (next < LOAD).then_some(next);
        next.min(LOAD)
    }

    /// Which pieces libfpv should have: the ones on the drone's way, the
    /// nearest first, and those it has already a little longer.
    fn choose(&mut self, way: &[Vec3; 3], now: f64) {
        let reach = self.reach();
        let far = |b: &Body| distance(&b.now.way(way), b.lo, b.hi) > FORGET;
        let far: Vec<u32> = self.bodies.iter().filter(|(_, b)| far(b)).map(|(id, _)| *id).collect();
        for id in far {
            self.forget(id);
        }
        let mut list: Vec<(f32, u32, Arc<[Piece]>, usize)> = Vec::new();
        for (&id, b) in &mut self.bodies {
            let Some(Shape::Ready(mesh)) = self.shapes.get(&b.key) else { continue };
            if b.slots.len() != mesh.len() {
                b.slots = vec![Slot::Out; mesh.len()];
            }
            let way = b.now.way(way);
            for (i, (piece, slot)) in mesh.iter().zip(&b.slots).enumerate() {
                let d = distance(&way, piece.lo, piece.hi);
                list.push((if *slot == Slot::Out { d } else { d / KEEP }, id, mesh.clone(), i));
            }
        }
        list.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        self.wanted.clear();
        self.count = (0, 0);
        for (n, (rank, id, mesh, i)) in list.into_iter().enumerate() {
            let b = self.bodies.get_mut(&id).unwrap();
            let keep = n < MAX_PIECES && rank <= reach;
            match b.slots[i] {
                Slot::Out if keep => self.wanted.push((id, b.serial, mesh, i)),
                Slot::In { object, .. } if !keep => {
                    b.slots[i] = Slot::Out;
                    self.jobs.push_back(Job::Delete(object));
                }
                Slot::In { .. } => {
                    self.count.0 += 1;
                    self.count.1 += mesh[i].triangles.len();
                }
                _ => {}
            }
        }
        self.wanted.reverse();
        self.tell(now);
    }

    /// Logs a stretch of loading once all of it is there.
    fn tell(&mut self, now: f64) {
        let busy = !self.wanted.is_empty() || self.asked > 0 || self.shapes.values().any(|s| matches!(s, Shape::Wanted | Shape::Decoding));
        if !self.wanted.is_empty() {
            self.loading.get_or_insert_with(|| Loading { from: now, ..Default::default() });
        }
        if busy {
            return;
        }
        let Some(l) = self.loading.take() else { return };
        log_every!(
            1.0,
            "mesh: {} pieces ({} triangles) loaded in {:.1} s, {} there now; meanwhile a step took {:.1} ms at most, libfpv's tick {:.1}, a frame {:.0}",
            l.pieces,
            l.triangles,
            now - l.from,
            self.count.0,
            l.worst.step,
            l.worst.tick,
            l.worst.frame
        );
    }

    /// Asks the worker for the next pieces.
    fn ask(&mut self, now: f64) {
        if self.refused_at.is_some_and(|t| now < t + RETRY) {
            return;
        }
        while self.asked < PENDING {
            let Some((id, serial, mesh, piece)) = self.wanted.pop() else { return };
            let Some(b) = self.bodies.get_mut(&id).filter(|b| b.serial == serial) else { continue };
            b.slots[piece] = Slot::Asked;
            self.asked += 1;
            self.jobs.push_back(Job::Create { body: id, serial, mesh, piece, at: b.now });
        }
    }

    /// Body `id` is gone, far away or another one: its pieces are taken
    /// back (one the worker is making now, once it is made).
    fn forget(&mut self, id: u32) {
        let slots = self.bodies.remove(&id).into_iter().flat_map(|b| b.slots);
        self.jobs.extend(slots.filter_map(|s| match s {
            Slot::In { object, .. } => Some(Job::Delete(object)),
            _ => None,
        }));
    }

    fn forget_all(&mut self) {
        for id in self.bodies.keys().copied().collect::<Vec<_>>() {
            self.forget(id);
        }
        self.wanted.clear();
    }
}

/// The worker's next job; None: nothing to do now.
fn next_job() -> Option<Job> {
    state().jobs.pop_front()
}

/// Does a job, without the lock while libfpv or the decoder is at it.
fn work(calls: &Calls, job: Job) {
    match job {
        Job::Decode(key, tree) => {
            if !state().shapes.contains_key(&key) {
                return; // Nobody's any more.
            }
            let mesh = tree.triangles().map(pieces).filter(|p| !p.is_empty());
            let mesh = mesh.map_or(Shape::None, |p| Shape::Ready(p.into()));
            state().shapes.entry(key).and_modify(|s| *s = mesh);
        }
        Job::Create { body, serial, mesh, piece, at } => {
            let carries = state().bodies.get(&body).filter(|b| b.serial == serial).map(|b| b.carries);
            let Some(carries) = carries else { return }; // Gone meanwhile.
            let p = &mesh[piece];
            let m = fpv_mesh {
                positions: p.triangles.as_ptr() as *const f32,
                vertex_count: p.triangles.len() as u32 * 3,
                vertex_stride: 0,
                indices: std::ptr::null(),
                triangle_count: p.triangles.len() as u32,
                materials: std::ptr::null(),
                material: if carries { CARRIES } else { 0 },
            };
            let mut object = 0;
            let r = unsafe { (calls.create)(&m, &at.piece(p.mid), &mut object) };
            let made = r == fpv::FPV_OK;
            let mut s = state();
            let slot = s.bodies.get_mut(&body).filter(|b| b.serial == serial).and_then(|b| {
                // (It moved for the first time meanwhile: made again.)
                let same = b.carries == carries;
                b.slots.get_mut(piece).map(|s| (s, same))
            });
            let wanted = matches!(slot, Some((_, true)));
            if let Some((slot, same)) = slot {
                *slot = if made && same { Slot::In { object, at } } else { Slot::Out };
            }
            if !made {
                s.refused_at = Some(log::elapsed());
                log_every!(5.0, "fpv_surface_object_create: error {r} for {} triangles; the rays stay there", p.triangles.len());
            } else if let Some(l) = &mut s.loading {
                l.pieces += 1;
                l.triangles += p.triangles.len();
            }
            drop(s);
            if made && !wanted {
                unsafe { (calls.delete)(object) };
            }
        }
        Job::Delete(object) => {
            unsafe { (calls.delete)(object) };
        }
    }
}

/// Runs the worker until it has nothing to do, with a `pause` after each
/// piece.
fn work_off(calls: &Calls, pause: Duration) {
    while let Some(job) = next_job() {
        let piece = matches!(job, Job::Create { .. });
        // (A panic here must not end the worker for the session.)
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(calls, job))).is_err() {
            log_every!(5.0, "mesh: the worker panicked");
        }
        if piece {
            let mut s = state();
            s.asked = s.asked.saturating_sub(1);
            drop(s);
            std::thread::sleep(pause);
        }
    }
}

/// The worker's jobs until now, on this thread (unit tests).
#[cfg(test)]
pub(crate) fn pump(api: &Api) {
    work_off(&Calls::of(api), Duration::ZERO);
}

/// The worker thread, from the first job on. (None in unit tests but the one
/// of this: they do its work themselves, [`pump`].)
fn start_worker(calls: Calls) {
    static STARTED: std::sync::Once = std::sync::Once::new();
    #[cfg(test)]
    if !tests::WORKER.load(Ordering::Relaxed) {
        return;
    }
    STARTED.call_once(|| {
        let run = move || {
            loop {
                work_off(&calls, PAUSE);
                drop(WORK.wait_while(state(), |s| s.jobs.is_empty()));
            }
        };
        if let Err(e) = std::thread::Builder::new().name("libfpv-eldenring-mesh".into()).spawn(run) {
            log!("mesh: no worker thread ({e}): the rays stay");
        }
    });
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use crate::testing::{HavokBody, MAP_LAYER, MeshShape, Object, globals, map_body, objects, recording_api, refuse_objects, set_havok, set_layers};

    /// The worker is a thread, as in the game (a process of its own).
    pub(super) static WORKER: AtomicBool = AtomicBool::new(false);

    /// A flat square floor of `n` by `n` squares of 1 m, its corner at the
    /// origin: two triangles each.
    fn floor(n: i32) -> MeshShape {
        let mut t = Vec::new();
        for i in 0..n * n {
            let p = Vec3::new((i % n) as f32, 0.0, (i / n) as f32);
            t.push([p, p + Vec3::Z, p + Vec3::X + Vec3::Z]);
            t.push([p, p + Vec3::X + Vec3::Z, p + Vec3::X]);
        }
        MeshShape::new(&t)
    }

    /// Everything near `at` (Havok) given to `api`, by its frames and the
    /// worker's jobs.
    pub(crate) fn load(api: &Api, at: Vec3) {
        for _ in 0..30 {
            frame(api, true, at, Vec3::ZERO);
            pump(api);
        }
    }

    /// A flight's frames, 60 a second, and the worker's jobs of each done
    /// before the next.
    struct Flight {
        api: Api,
        _g: crate::testing::Globals,
    }

    impl Flight {
        fn new() -> Flight {
            let g = globals();
            reset();
            // (`log_every!` goes by the clock: later in each test.)
            static START: AtomicU32 = AtomicU32::new(1);
            log::set_clock(START.fetch_add(1, Ordering::Relaxed) as f64 * 3.0e7);
            log::take_lines();
            Flight { api: recording_api(), _g: g }
        }

        fn frame(&self, at: Vec3) {
            frame(&self.api, true, at, Vec3::ZERO);
            log::set_clock(log::elapsed() + 1.0 / 60.0);
        }

        fn frames(&self, at: Vec3, n: u32) {
            for _ in 0..n {
                self.frame(at);
                pump(&self.api);
            }
        }
    }

    fn triangles(o: &std::collections::BTreeMap<u32, Object>) -> usize {
        o.values().map(|o| o.triangles.len()).sum()
    }

    #[test]
    fn a_mesh_is_cut_into_pieces_of_neighbours() {
        let tris: Vec<Tri> = (0..5000)
            .map(|i| {
                let p = Vec3::new((i % 100) as f32, 5.0, (i / 100) as f32);
                [p, p + Vec3::X, p + Vec3::Z]
            })
            .collect();
        let p = pieces(tris.clone());
        assert_eq!(p.iter().map(|p| p.triangles.len()).sum::<usize>(), 5000, "every triangle once");
        assert!(p.iter().all(|p| p.triangles.len() <= PIECE) && p.len() == 4);
        for q in &p {
            assert!((q.hi - q.lo).x <= 52.0, "cut across its long side: {} to {}", q.lo, q.hi);
            assert_eq!(q.mid, (q.lo + q.hi) * 0.5);
            for v in q.triangles.as_flattened() {
                let v = *v + q.mid;
                assert!(v.cmpge(q.lo - 1e-3).all() && v.cmple(q.hi + 1e-3).all());
            }
        }
    }

    #[test]
    fn triangles_that_are_none_are_left_out() {
        let good = [Vec3::ZERO, Vec3::X, Vec3::Z];
        let p = pieces(vec![good, [Vec3::ZERO, Vec3::X, Vec3::X * 2.0], [Vec3::NAN, Vec3::X, Vec3::Z], [Vec3::ONE; 3]]);
        assert_eq!((p.len(), p[0].triangles.len()), (1, 1));
        assert!(pieces(vec![[Vec3::ONE; 3]]).is_empty() && pieces(Vec::new()).is_empty());
    }

    #[test]
    fn the_meshes_near_the_drone_become_libfpvs_where_they_are() {
        let f = Flight::new();
        let m = floor(4);
        let turned = HavokBody { rot: Quat::from_rotation_y(1.0), ..map_body(&m, Vec3::new(10.0, 2.0, 0.0)) };
        set_havok(&[None, Some(turned), Some(map_body(&m, Vec3::new(500.0, 0.0, 0.0)))]);
        f.frames(Vec3::ZERO, 20);
        let o = objects();
        assert_eq!((o.len(), triangles(&o)), (1, 32), "not the far one");
        // Every corner of the floor where the body has it.
        let corner = turned.pos + turned.rot * Vec3::new(4.0, 0.0, 4.0);
        let all = o[&1].world();
        assert!(all.as_flattened().iter().any(|v| v.abs_diff_eq(corner, 0.01)));
        assert!(all.as_flattened().iter().all(|v| (v.y - 2.0).abs() < 0.01));
        assert_eq!(o[&1].moves, 0, "nothing moves");
        assert!(log::take_lines().iter().any(|l| l.contains("mesh: 1 pieces (32 triangles) loaded")));
        assert!(summary().starts_with("1 pieces (32 triangles)"));
    }

    #[test]
    fn a_ray_on_a_loaded_mesh_is_covered_and_no_other() {
        let f = Flight::new();
        let m = floor(4);
        set_havok(&[Some(map_body(&m, Vec3::new(1.0, 0.0, 0.0))), Some(map_body(&m, Vec3::new(500.0, 0.0, 0.0)))]);
        let on = Vec3::new(3.0, 0.01, 2.0);
        assert!(!covers(0, on), "before any frame");
        f.frame(Vec3::ZERO);
        assert!(!covers(0, on), "seen, not decoded");
        pump(&f.api);
        while !matches!(state().bodies[&0].slots.first(), Some(Slot::Asked)) {
            f.frame(Vec3::ZERO);
        }
        assert!(!covers(0, on), "asked for");
        pump(&f.api);
        assert!(covers(0, on));
        assert!(!covers(0, Vec3::new(3.0, 1.0, 2.0)), "not on it");
        assert!(!covers(1, on) && !covers(game::NO_BODY, on), "another body");
    }

    #[test]
    fn a_hit_near_a_piece_that_isnt_there_is_not_covered() {
        let f = Flight::new();
        let m = floor(60);
        set_havok(&[Some(map_body(&m, Vec3::ZERO))]);
        f.frames(Vec3::new(30.0, 1.0, 30.0), 30);
        let p = |x| Vec3::new(x, 0.0, 30.5);
        assert!(objects().len() == 4 && (0..60).all(|x| covers(0, p(x as f32))));
        // One of its four goes: only what is on it is the rays' again.
        state().bodies.get_mut(&0).unwrap().slots[0] = Slot::Out;
        let inside = objects().values().next().unwrap().world()[0].iter().sum::<Vec3>() / 3.0;
        assert!(!covers(0, inside));
        assert!(covers(0, Vec3::new(60.0, 0.0, 60.0) - inside), "the opposite one");
    }

    #[test]
    fn the_games_re_basing_moves_nothing() {
        let f = Flight::new();
        let m = floor(4);
        set_havok(&[Some(map_body(&m, Vec3::ZERO))]);
        f.frames(Vec3::Y, 20);
        let before = objects();
        let d = Vec3::new(-256.0, 0.0, 512.0);
        world::apply_shift(d);
        set_havok(&[Some(map_body(&m, d))]);
        f.frames(Vec3::Y + d, 60);
        let after = objects();
        assert_eq!(after.keys().collect::<Vec<_>>(), before.keys().collect::<Vec<_>>());
        assert!(after[&1].moves == 0 && after[&1].at == before[&1].at);
        assert!(covers(0, Vec3::new(1.0, 0.0, 1.0)));
    }

    #[test]
    fn a_lifts_second_body_is_not_the_rays_while_its_plate_is_libfpvs() {
        let f = Flight::new();
        crate::rays::reset();
        let m = floor(4);
        // The plate going down, and a slab at its place half a frame ahead:
        // what a ray from the drone's centre finds of the slab.
        let ray = |plate: f32, slab: f32| {
            set_havok(&[Some(map_body(&m, Vec3::Y * plate))]);
            crate::testing::set_world(&[crate::testing::floor(slab + 0.02).on_body(5)]);
            crate::testing::set_body(5, game::BodyPose { pos: Vec3::Y * slab, rot: Quat::IDENTITY, moving: true });
            f.frames(Vec3::ZERO, 1);
            crate::rays::new_batch();
            let mut hit = fpv::fpv_raycast_hit_ex { struct_size: std::mem::size_of::<fpv::fpv_raycast_hit_ex>() as u32, ..Default::default() };
            let o = Vec3::new(1.0, plate + 0.05, 1.0);
            unsafe { crate::rays::raycast_cb(std::ptr::null_mut(), o.as_ref().as_ptr(), Vec3::NEG_Y.as_ref().as_ptr(), 2.0, &mut hit) }
        };
        for _ in 0..20 {
            assert_eq!(ray(0.0, 0.0), 1, "it stands: both are there");
        }
        assert!(!crate::rays::on_the_move(5));
        let mut y = 0.0;
        for i in 1..=30 {
            y = i as f32 * -0.2;
            // (Its first move: the triangles are made again, as ones that carry.)
            assert!(ray(y, y - 0.1) == 0 || i <= CHOOSE as i32 + 1, "move {i}");
        }
        assert!(crate::rays::on_the_move(5), "no surface to be behind of either");
        // Another lift beside it, and the slab with the plate not libfpv's.
        assert_eq!(ray(y, y - 0.8), 1);
        state().bodies.get_mut(&0).unwrap().slots[0] = Slot::Asked;
        assert_eq!(ray(y, y - 0.1), 1);
        crate::testing::set_world(&[]);
        crate::rays::reset();
    }

    #[test]
    fn a_lifts_triangles_ride_with_it_and_stop_with_it() {
        let f = Flight::new();
        let m = floor(4);
        let lift = |y: f32| set_havok(&[Some(map_body(&m, Vec3::Y * y))]);
        lift(0.0);
        f.frames(Vec3::ZERO, 20);
        for i in 1..=60 {
            lift(i as f32 * 0.02);
            f.frames(Vec3::ZERO, 1);
        }
        let o = objects()[&2].clone();
        assert!((55..=60).contains(&o.moves), "one a frame: {}", o.moves);
        assert!((o.at.y - 1.2).abs() < 1e-4);
        assert!(moves_with(Vec3::Y * 1.2) && !moves_with(Vec3::Y * 2.0), "what is at its place, not above it");
        assert!(covers(0, Vec3::new(1.0, 1.2, 1.0)) && !covers(0, Vec3::new(1.0, 0.6, 1.0)));
        // It stands: libfpv is told for half a second, then no more.
        f.frames(Vec3::ZERO, 60);
        let still = objects()[&2].moves;
        assert!((80..=95).contains(&still), "{still}");
        assert!(!moves_with(Vec3::Y * 1.2));
        f.frames(Vec3::ZERO, 60);
        assert_eq!(objects()[&2].moves, still);
        assert_eq!(log::take_lines().iter().filter(|l| l.contains("moving surface")).count(), 1);
        // It carries what rests on it from its first move on, and no other
        // surface does.
        assert_eq!(o.material, CARRIES);
        // A turn alone is a move too.
        set_havok(&[Some(HavokBody { rot: Quat::from_rotation_y(0.01), ..map_body(&m, Vec3::Y * 1.2) })]);
        f.frames(Vec3::ZERO, 1);
        assert_eq!(objects()[&2].moves, still + 1);
    }

    /// libfpv tells which times the poses are for by which make them a
    /// smooth path: the ones it is told, and no others.
    #[test]
    fn only_the_times_libfpv_is_told_make_a_lifts_way_smooth() {
        let f = Flight::new();
        let m = floor(4);
        const DT: f32 = 1.0 / 60.0;
        assert_eq!(uneven(DT), DT, "nothing moves");
        // Going down at 12 m/s and turning.
        let mut n = 0;
        let mut go = |dt: f32| {
            n += 1;
            let t = n as f32 * DT;
            let told = uneven(dt);
            set_havok(&[Some(HavokBody { rot: Quat::from_rotation_y(t), ..map_body(&m, Vec3::Y * (-12.0 * t)) })]);
            f.frame(Vec3::Y * (-12.0 * t));
            pump(&f.api);
            (told, objects().values().next().map(|o| (o.at, o.rot)))
        };
        for _ in 0..30 {
            go(DT);
        }
        let mut rows = Vec::new();
        let (mut told, mut all) = (0.0, 0.0);
        for _ in 0..20 {
            let (dt, o) = go(DT);
            assert!((dt - DT).abs() > 0.9 * UNEVEN && (dt - DT).abs() < 1.1 * UNEVEN, "{dt}");
            told += dt;
            all += DT;
            assert!((told - all).abs() < 1.1 * UNEVEN, "no more than that apart");
            let (at, rot) = o.unwrap();
            rows.push((told, at.y, rot.to_scaled_axis().y));
        }
        // How far the poses are off the line at these speeds, by the times
        // told and by the ones of the frames before.
        let off = |late: usize, of: fn(&(f32, f32, f32)) -> f32, speed: f32| {
            let d: Vec<f32> = rows.windows(2).map(|w| of(&w[1]) - speed * w[1 - late].0).collect();
            d.iter().fold(f32::MIN, |a, b| a.max(*b)) - d.iter().fold(f32::MAX, |a, b| a.min(*b))
        };
        let (y, turn) = (|r: &(f32, f32, f32)| r.1, |r: &(f32, f32, f32)| r.2);
        assert!(off(0, y, -12.0) < 0.001 && off(1, y, -12.0) > 0.004, "{} {}", off(0, y, -12.0), off(1, y, -12.0));
        assert!(off(0, turn, 1.0) < 0.0001 && off(1, turn, 1.0) > 0.0004, "{} {}", off(0, turn, 1.0), off(1, turn, 1.0));
        // The game stands still: so do libfpv's times, and the lift.
        assert_eq!(go(0.0).0, 0.0);
        // Far from there at once: there, and no part of that way farther.
        for y in [-200.0, -400.0] {
            uneven(DT);
            set_havok(&[Some(map_body(&m, Vec3::Y * y))]);
            f.frame(Vec3::Y * y);
            assert!(objects().values().all(|o| o.at.y == y), "{y}");
        }
    }

    #[test]
    fn what_can_move_carries_what_rests_on_it_and_the_map_does_not() {
        let f = Flight::new();
        let m = floor(4);
        let lift = HavokBody { moving: true, ..map_body(&m, Vec3::X * 20.0) };
        set_havok(&[Some(map_body(&m, Vec3::ZERO)), Some(lift)]);
        f.frames(Vec3::ZERO, 20);
        let on = |lift: bool| objects().values().find(|o| (o.at.x > 12.0) == lift).unwrap().material;
        assert_eq!((on(false), on(true)), (0, CARRIES));
    }

    #[test]
    fn a_lift_that_starts_before_its_triangles_are_there_gets_ones_that_carry() {
        let f = Flight::new();
        let m = floor(4);
        let lift = |y: f32| set_havok(&[Some(map_body(&m, Vec3::Y * y))]);
        let asked = || state().bodies.get(&0).is_some_and(|b| b.slots.contains(&Slot::Asked));
        lift(0.0);
        for _ in 0..60 {
            f.frame(Vec3::ZERO);
            if asked() {
                break;
            }
            pump(&f.api);
        }
        assert!(asked() && objects().is_empty(), "on its way to libfpv");
        lift(0.5);
        f.frame(Vec3::ZERO);
        assert!(state().bodies[&0].carries);
        f.frames(Vec3::ZERO, 30);
        assert_eq!(objects().values().map(|o| o.material).collect::<Vec<_>>(), [CARRIES]);
    }

    #[test]
    fn a_piece_made_as_its_body_first_moves_is_made_again() {
        thread_local!(static FIRST: std::cell::Cell<Option<Calls>> = const { std::cell::Cell::new(None) });
        unsafe extern "C" fn slow(m: *const fpv_mesh, t: *const fpv_transform, id: *mut u32) -> fpv::fpv_result {
            // The body moves while libfpv takes its piece.
            state().bodies.values_mut().for_each(|b| b.carries = true);
            unsafe { (FIRST.get().unwrap().create)(m, t, id) }
        }
        let f = Flight::new();
        let m = floor(4);
        set_havok(&[Some(map_body(&m, Vec3::ZERO))]);
        let calls = Calls { create: slow, ..Calls::of(&f.api) };
        FIRST.set(Some(Calls::of(&f.api)));
        for _ in 0..20 {
            f.frame(Vec3::ZERO);
            work_off(&calls, Duration::ZERO);
        }
        let o = objects();
        assert_eq!(o.values().map(|o| o.material).collect::<Vec<_>>(), [CARRIES], "and the first one is gone");
    }

    #[test]
    fn a_material_libfpv_refuses_is_logged() {
        thread_local!(static SET: std::cell::Cell<Option<(u8, f32, f32, u32)>> = const { std::cell::Cell::new(None) });
        unsafe extern "C" fn set(id: u8, m: *const fpv::fpv_material) -> fpv::fpv_result {
            let m = unsafe { *m };
            SET.set(Some((id, m.restitution, m.friction, m.flags)));
            -3
        }
        let _f = Flight::new();
        let mut api = Api::stub();
        set_materials(&api);
        assert!(log::take_lines().is_empty());
        api.fpv_material_set = set;
        set_materials(&api);
        assert_eq!(SET.get(), Some((CARRIES, 0.2, 0.55, fpv::FPV_MATERIAL_CARRIES)));
        assert!(log::take_lines()[0].starts_with("fpv_material_set:"));
    }

    #[test]
    fn a_body_that_goes_or_changes_takes_its_triangles_along() {
        let f = Flight::new();
        let (a, b) = (floor(4), floor(5));
        set_havok(&[Some(map_body(&a, Vec3::ZERO)), Some(map_body(&a, Vec3::X * 10.0))]);
        f.frames(Vec3::ZERO, 20);
        assert_eq!(triangles(&objects()), 64);
        // Its slot is free, or another body has it.
        set_havok(&[None, Some(map_body(&b, Vec3::X * 10.0))]);
        f.frames(Vec3::ZERO, 1);
        assert!(objects().is_empty() && !covers(0, Vec3::new(1.0, 0.0, 1.0)));
        f.frames(Vec3::ZERO, 20);
        assert_eq!(triangles(&objects()), 50);
        // Another mesh in the same place in memory.
        let mut c = floor(3);
        set_havok(&[Some(map_body(&c, Vec3::ZERO))]);
        f.frames(Vec3::ZERO, 20);
        assert_eq!(triangles(&objects()), 18);
        let d = floor(2);
        *c.data = *d.data;
        f.frames(Vec3::ZERO, 20);
        assert_eq!(triangles(&objects()), 8);
        // No Havok world (a loading screen).
        set_havok(&[]);
        f.frames(Vec3::ZERO, 1);
        assert!(objects().is_empty());
    }

    #[test]
    fn only_the_layers_the_maps_rays_hit_are_libfpvs() {
        let f = Flight::new();
        let m = floor(4);
        let on = |layer| Some(HavokBody { layer, ..map_body(&m, Vec3::ZERO) });
        set_havok(&[on(MAP_LAYER + 1)]);
        f.frames(Vec3::ZERO, 20);
        assert!(objects().is_empty(), "the rays pass it");
        set_havok(&[on(MAP_LAYER)]);
        f.frames(Vec3::ZERO, 20);
        assert_eq!(objects().len(), 1);
        // The game puts the body on another layer (a door that opened)...
        set_havok(&[on(MAP_LAYER + 1)]);
        f.frames(Vec3::ZERO, 20);
        assert!(objects().is_empty());
        // ... or its filter changes, or isn't there.
        set_havok(&[on(MAP_LAYER)]);
        f.frames(Vec3::ZERO, 20);
        set_layers(None);
        f.frames(Vec3::ZERO, 20);
        assert!(objects().is_empty());
    }

    #[test]
    fn the_pieces_follow_the_drone_and_its_speed() {
        let f = Flight::new();
        // 16 floors in a row along X, 30 m each.
        let m = floor(30);
        let row: Vec<_> = (0..16).map(|i| Some(map_body(&m, Vec3::X * 30.0 * i as f32))).collect();
        set_havok(&row);
        let xs = || {
            let o = objects();
            let x = |o: &Object| (o.at.x / 30.0) as i32;
            (o.values().map(x).min().unwrap(), o.values().map(x).max().unwrap())
        };
        f.frames(Vec3::new(15.0, 1.0, 15.0), 30);
        assert_eq!(xs(), (0, 1), "within 40 m");
        // At 60 m/s: what it reaches within a second is there before it.
        for _ in 0..30 {
            frame(&f.api, true, Vec3::new(15.0, 1.0, 15.0), Vec3::X * 60.0);
            pump(&f.api);
        }
        assert_eq!(xs(), (0, 3), "within 40 m of 75 m");
        // Far on: the first ones are gone, a little later than they came.
        f.frames(Vec3::new(105.0, 1.0, 15.0), 30);
        assert_eq!(xs(), (1, 4), "45 m behind: kept");
        f.frames(Vec3::new(255.0, 1.0, 15.0), 30);
        assert_eq!(xs(), (7, 9));
        // A speed that is none counts as standing still.
        frame(&f.api, true, Vec3::new(255.0, 1.0, 15.0), Vec3::NAN);
    }

    #[test]
    fn libfpv_has_the_nearest_pieces_and_no_more_than_it_should() {
        let f = Flight::new();
        let m = floor(1);
        let all: Vec<_> = (0..900).map(|i| Some(map_body(&m, Vec3::new((i % 30) as f32, 0.0, (i / 30) as f32)))).collect();
        set_havok(&all);
        f.frames(Vec3::ZERO, 200);
        let o = objects();
        assert_eq!(o.len(), MAX_PIECES);
        assert!(o.values().all(|o| o.at.length() < 25.0), "the nearest");
        assert_eq!(state().shapes.len(), 1, "one mesh, however many bodies have it");
    }

    #[test]
    fn while_libfpv_draws_the_triangles_it_gets_the_near_ones_only() {
        let f = Flight::new();
        let m = floor(4);
        set_havok(&(0..100).map(|i| Some(map_body(&m, Vec3::new((i % 10) as f32, 0.0, (i / 10) as f32) * 4.0 - Vec3::new(20.0, 0.0, 20.0)))).collect::<Vec<_>>());
        // libfpv's view: so many vertices for each square metre it has.
        let view = |each: u32| (0..600).map(|_| {
            drawn(objects().len() as u32 * 16 * each);
            f.frames(Vec3::Y, 1);
            objects().len()
        }).collect::<Vec<_>>();
        assert_eq!(*view(0).last().unwrap(), 100);
        assert_eq!(*view(50).last().unwrap(), 100, "80,000 vertices: as before");
        log::take_lines();
        let n = view(150);
        let last = *n.last().unwrap();
        assert!((FEW as usize / 2400..=MANY as usize / 2400).contains(&last), "{last} pieces of 2400 vertices");
        assert!(n[30..].iter().all(|n| *n == last), "at once, and no coming and going: {n:?}");
        assert!(covers(55, Vec3::new(1.0, 0.0, 1.0)), "the ground under the drone stays");
        assert_eq!(log::take_lines().iter().filter(|l| l.contains("(its collision view)")).count(), 1);
        // The status line says how many until the view is off.
        assert!(many_drawn() && summary().ends_with(&format!(" ms, drawn with {} vertices", last * 2400)), "{}", summary());
        // However many it draws of them: never without those.
        view(100_000);
        assert!(covers(55, Vec3::new(1.0, 0.0, 1.0)));
        // Off again: all of them, not all at once.
        assert!(view(0)[60] < 60);
        assert_eq!(*view(0).last().unwrap(), 100, "after 12 s");
        assert!(!many_drawn() && summary().ends_with(" ms"));
        // A new flight starts with all.
        view(150);
        clear();
        pump(&f.api);
        drawn(0);
        f.frames(Vec3::Y, 60);
        assert_eq!(objects().len(), 100);
    }

    #[test]
    fn a_piece_made_while_the_flight_ends_is_taken_back() {
        type Create = unsafe extern "C" fn(*const fpv::fpv_mesh, *const fpv::fpv_transform, *mut u32) -> fpv::fpv_result;
        thread_local! {
            static CREATE: std::cell::Cell<Option<Create>> = const { std::cell::Cell::new(None) };
            static ENDED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        unsafe extern "C" fn as_it_ends(m: *const fpv::fpv_mesh, t: *const fpv::fpv_transform, id: *mut u32) -> fpv::fpv_result {
            clear();
            ENDED.set(true);
            unsafe { CREATE.get().unwrap()(m, t, id) }
        }
        let mut f = Flight::new();
        let m = floor(4);
        set_havok(&[Some(map_body(&m, Vec3::ZERO))]);
        CREATE.set(Some(std::mem::replace(&mut f.api.fpv_surface_object_create, as_it_ends)));
        while !ENDED.get() {
            f.frames(Vec3::ZERO, 1);
        }
        assert!(objects().is_empty());
        // The next flight has it again.
        f.api.fpv_surface_object_create = CREATE.get().unwrap();
        f.frames(Vec3::ZERO, 20);
        assert_eq!(objects().len(), 1);
    }

    #[test]
    fn at_most_a_few_pieces_wait_for_the_worker() {
        let f = Flight::new();
        let m = floor(1);
        set_havok(&(0..50).map(|i| Some(map_body(&m, Vec3::X * i as f32 * 0.5))).collect::<Vec<_>>());
        f.frames(Vec3::ZERO, 1);
        for _ in 0..30 {
            f.frame(Vec3::ZERO); // The worker is busy elsewhere.
        }
        assert_eq!(state().asked, PENDING);
        assert_eq!(state().jobs.len(), PENDING);
        f.frames(Vec3::ZERO, 30);
        assert_eq!(objects().len(), 50);
    }

    #[test]
    fn a_flights_end_takes_everything_back() {
        let f = Flight::new();
        let m = floor(4);
        set_havok(&[Some(map_body(&m, Vec3::ZERO)), Some(map_body(&m, Vec3::X * 5.0))]);
        f.frames(Vec3::ZERO, 20);
        assert_eq!(objects().len(), 2);
        clear();
        assert!(!covers(0, Vec3::new(1.0, 0.0, 1.0)), "the rays at once");
        pump(&f.api);
        assert!(objects().is_empty());
        assert!(summary().starts_with("0 pieces (0 triangles)"));
        clear();
        assert!(next_job().is_none(), "nothing to take back twice");
        // While the worker still has pieces to make: they are not made.
        f.frames(Vec3::ZERO, 1);
        while state().asked == 0 {
            f.frame(Vec3::ZERO);
            if state().asked == 0 {
                pump(&f.api);
            }
        }
        clear();
        pump(&f.api);
        assert!(objects().is_empty() && state().asked == 0);
        // Switched off in a flight: the same.
        f.frames(Vec3::ZERO, 20);
        assert_eq!(objects().len(), 2);
        frame(&f.api, false, Vec3::ZERO, Vec3::ZERO);
        pump(&f.api);
        assert!(objects().is_empty());
    }

    #[test]
    fn a_piece_made_for_a_body_gone_meanwhile_is_deleted() {
        let f = Flight::new();
        let m = floor(4);
        set_havok(&[Some(map_body(&m, Vec3::ZERO))]);
        thread_local! {
            static REAL: std::cell::Cell<Option<Calls>> = const { std::cell::Cell::new(None) };
        }
        // The body goes while libfpv takes its piece.
        unsafe extern "C" fn create(m: *const fpv_mesh, t: *const fpv_transform, id: *mut u32) -> fpv::fpv_result {
            state().forget_all();
            unsafe { (REAL.get().unwrap().create)(m, t, id) }
        }
        let calls = Calls::of(&f.api);
        REAL.set(Some(calls));
        while state().asked == 0 {
            f.frame(Vec3::ZERO);
            if state().asked == 0 {
                work_off(&calls, Duration::ZERO);
            }
        }
        work_off(&Calls { create, ..calls }, Duration::ZERO);
        assert!(objects().is_empty() && state().asked == 0);
    }

    #[test]
    fn what_libfpv_refuses_stays_with_the_rays_and_is_offered_again() {
        let f = Flight::new();
        let m = floor(4);
        set_havok(&[Some(map_body(&m, Vec3::ZERO))]);
        refuse_objects(true);
        f.frames(Vec3::ZERO, 60);
        assert!(objects().is_empty() && !covers(0, Vec3::new(1.0, 0.0, 1.0)));
        assert_eq!(log::take_lines().iter().filter(|l| l.contains("fpv_surface_object_create: error")).count(), 1);
        refuse_objects(false);
        f.frames(Vec3::ZERO, 30);
        assert!(objects().is_empty(), "not at once");
        f.frames(Vec3::ZERO, 120);
        assert_eq!(objects().len(), 1);
    }

    #[test]
    fn a_mesh_that_doesnt_read_stays_with_the_rays() {
        let f = Flight::new();
        let (mut a, mut b, c) = (floor(4), floor(4), floor(4));
        a.data.packed.at = 0x10_0000_0000; // Freed: not copied.
        b.primitives[0] = [250; 4]; // Copied, and not decoded.
        set_havok(&[Some(map_body(&a, Vec3::ZERO)), Some(map_body(&b, Vec3::ZERO)), Some(map_body(&c, Vec3::ZERO))]);
        f.frames(Vec3::ZERO, 40);
        let on = Vec3::new(1.0, 0.0, 1.0);
        assert_eq!([0, 1, 2].map(|b| covers(b, on)), [false, false, true]);
        assert!(log::take_lines().iter().any(|l| l.contains("couldn't be read")));
    }

    #[test]
    fn the_longest_step_tick_and_frame_are_told_once() {
        let _g = globals();
        reset();
        let t = Instant::now();
        took(Duration::from_millis(3), t);
        took(Duration::from_millis(1), t + Duration::from_millis(120));
        took(Duration::from_millis(1), t + Duration::from_millis(137));
        assert!(summary().ends_with("tick 3.0 frame 120 ms"), "{}", summary());
        assert!(summary().ends_with("tick 0.0 frame 0 ms"));
        // On rays alone too (`mesh = 0`), but not from one flight to the next.
        frame(&crate::testing::recording_api(), false, Vec3::ZERO, Vec3::ZERO);
        took(Duration::from_millis(1), t + Duration::from_millis(157));
        assert!(summary().ends_with("frame 20 ms"));
        clear();
        took(Duration::from_millis(1), t + Duration::from_secs(60));
        assert!(summary().ends_with("frame 0 ms"));
    }

    #[test]
    fn the_loaders_state_outlives_a_panic_of_the_worker() {
        let f = Flight::new();
        let m = floor(4);
        set_havok(&[Some(map_body(&m, Vec3::ZERO))]);
        let calls = Calls::of(&f.api);
        while state().asked == 0 {
            f.frame(Vec3::ZERO);
            if state().asked == 0 {
                work_off(&calls, Duration::ZERO);
            }
        }
        // The piece it is asked for isn't one of the mesh's.
        assert!(matches!(state().jobs.pop_front(), Some(Job::Create { .. })));
        let mesh = pieces(vec![[Vec3::ZERO, Vec3::X, Vec3::Z]]).into();
        let b = (0, state().bodies[&0].serial, Pose { pos: Vec3::ZERO, rot: Quat::IDENTITY });
        state().jobs.push_front(Job::Create { body: b.0, serial: b.1, mesh, piece: 99, at: b.2 });
        work_off(&calls, Duration::ZERO);
        assert!(log::take_lines().iter().any(|l| l.contains("the worker panicked")));
        assert_eq!(state().asked, 0);
    }

    #[test]
    fn a_long_mesh_is_cut_across_its_length_whichever_way_it_runs() {
        for ax in 0..3 {
            let (along, side) = (Vec3::AXES[ax], Vec3::AXES[(ax + 1) % 3]);
            let tris = (0..5000).map(|i| {
                let p = along * (i / 10) as f32 + side * (i % 10) as f32;
                [p, p + along, p + side]
            });
            for q in pieces(tris.collect()) {
                assert!((q.hi - q.lo)[ax] < 130.0, "axis {ax}: {} to {}", q.lo, q.hi);
            }
        }
    }

    #[test]
    fn the_loader_goes_on_after_a_panic_with_its_state_held() {
        let f = Flight::new();
        let m = floor(4);
        set_havok(&[Some(map_body(&m, Vec3::ZERO))]);
        let _ = std::panic::catch_unwind(|| {
            let _s = state();
            panic!("with the lock");
        });
        assert!(STATE.is_poisoned());
        f.frames(Vec3::ZERO, 20);
        assert_eq!(objects().len(), 1);
        STATE.clear_poison();
    }

    #[test]
    fn a_move_libfpv_refuses_is_logged_and_tried_again() {
        unsafe extern "C" fn refuse(_: u32, _: *const fpv_transform) -> fpv::fpv_result {
            1
        }
        let mut f = Flight::new();
        let m = floor(4);
        let lift = |y: f32| set_havok(&[Some(HavokBody { moving: true, ..map_body(&m, Vec3::Y * y) })]);
        lift(0.0);
        f.frames(Vec3::ZERO, 20);
        let real = std::mem::replace(&mut f.api.fpv_surface_object_move, refuse);
        lift(1.0);
        f.frames(Vec3::ZERO, 3);
        assert_eq!(objects()[&1].at.y, 0.0);
        assert_eq!(log::take_lines().iter().filter(|l| l.contains("fpv_surface_object_move: ")).count(), 1);
        f.api.fpv_surface_object_move = real;
        f.frames(Vec3::ZERO, 1);
        assert_eq!(objects()[&1].at.y, 1.0);
    }

    #[test]
    fn what_is_no_mesh_or_nowhere_is_the_rays() {
        let f = Flight::new();
        let (m, mut a_box) = (floor(4), floor(4));
        a_box.shape[shapes::SHAPE_TYPE] = 6;
        // A box, a body being made (no place yet), and one that turns into
        // a box while its bounds are remembered.
        let mut turns = floor(4);
        let nowhere = map_body(&m, Vec3::NAN);
        set_havok(&[Some(map_body(&a_box, Vec3::ZERO)), Some(nowhere), Some(map_body(&turns, Vec3::X * 500.0))]);
        f.frames(Vec3::ZERO, 1);
        turns.shape[shapes::SHAPE_TYPE] = 6;
        set_havok(&[Some(map_body(&a_box, Vec3::ZERO)), Some(nowhere), Some(map_body(&turns, Vec3::ZERO))]);
        f.frames(Vec3::ZERO, 20);
        assert!(objects().is_empty() && state().bodies.is_empty() && state().shapes.is_empty());
        // Once it has a place, it is there.
        set_havok(&[None, Some(map_body(&m, Vec3::ZERO))]);
        f.frames(Vec3::ZERO, 20);
        assert_eq!(objects().len(), 1);
    }

    #[test]
    fn a_mesh_freed_before_its_turn_to_be_copied_is_forgotten() {
        let f = Flight::new();
        let mut m = floor(4);
        // Its slot is one that isn't looked at again in the next frame.
        let mut slots = vec![None; SCAN as usize * 2];
        slots[SCAN as usize + 5] = Some(map_body(&m, Vec3::ZERO));
        set_havok(&slots);
        while state().bodies.is_empty() {
            f.frame(Vec3::ZERO);
        }
        // (As when the time to copy ran out before it.)
        while state().next != 0 {
            f.frame(Vec3::ZERO);
        }
        state().jobs.clear();
        state().shapes.values_mut().for_each(|s| *s = Shape::Wanted);
        m.shape[shapes::SHAPE_TYPE] = 0;
        f.frame(Vec3::ZERO);
        assert!(state().bodies.is_empty() && state().jobs.is_empty());
    }

    #[test]
    fn a_body_gone_before_its_mesh_is_decoded_or_asked_for_is_left_out() {
        let f = Flight::new();
        let m = floor(4);
        // Gone, and its mesh forgotten, before the worker decodes it.
        set_havok(&[Some(map_body(&m, Vec3::ZERO))]);
        f.frame(Vec3::ZERO);
        assert!(matches!(state().jobs.front(), Some(Job::Decode(..))));
        set_havok(&[None]);
        f.frame(Vec3::ZERO);
        pump(&f.api);
        assert!(state().shapes.is_empty() && objects().is_empty());
        // Gone after its piece was chosen, before it was asked for.
        let near = |n: usize| set_havok(&(0..10).map(|i| (i < n).then(|| map_body(&m, Vec3::X * 4.0 * i as f32))).collect::<Vec<_>>());
        near(10);
        while state().wanted.is_empty() {
            f.frames(Vec3::ZERO, 1);
        }
        near(1);
        f.frames(Vec3::ZERO, 2);
        assert!(state().wanted.is_empty() && state().asked == 0);
        assert_eq!(objects().len(), 1);
    }

    /// What libfpv has of the worker thread's making (the recording
    /// libfpv's objects are its thread's).
    static MADE: Mutex<Vec<u32>> = Mutex::new(Vec::new());

    #[test]
    #[ignore = "run by the_worker_is_a_thread_of_its_own"]
    fn alone_the_worker_thread_loads_and_takes_back() {
        unsafe extern "C" fn create(_: *const fpv_mesh, _: *const fpv_transform, id: *mut u32) -> fpv::fpv_result {
            static NEXT: AtomicU32 = AtomicU32::new(1);
            unsafe { *id = NEXT.fetch_add(1, Ordering::Relaxed) };
            assert_eq!(std::thread::current().name(), Some("libfpv-eldenring-mesh"));
            MADE.lock().unwrap().push(unsafe { *id });
            fpv::FPV_OK
        }
        unsafe extern "C" fn delete(id: u32) -> fpv::fpv_result {
            MADE.lock().unwrap().retain(|i| *i != id);
            fpv::FPV_OK
        }
        WORKER.store(true, Ordering::Relaxed);
        let mut f = Flight::new();
        (f.api.fpv_surface_object_create, f.api.fpv_surface_object_delete) = (create, delete);
        let m = floor(4);
        set_havok(&(0..20).map(|i| Some(map_body(&m, Vec3::X * i as f32))).collect::<Vec<_>>());
        let made = |n: usize, step: &dyn Fn()| {
            let from = Instant::now();
            while MADE.lock().unwrap().len() != n {
                assert!(from.elapsed() < Duration::from_secs(20), "{} of {n}", MADE.lock().unwrap().len());
                step();
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        // It sleeps between a flight and the next, and wakes up for each.
        for _ in 0..3 {
            made(20, &|| f.frame(Vec3::ZERO));
            clear();
            made(0, &|| {});
        }
    }

    #[test]
    fn without_a_worker_thread_the_rays_stay() {
        crate::testing::alone("mesh::tests::alone_no_worker_thread", &[]);
    }

    #[test]
    #[ignore = "in a process of its own: without_a_worker_thread_the_rays_stay"]
    fn alone_no_worker_thread() {
        WORKER.store(true, Ordering::Relaxed);
        crate::log::take_lines();
        crate::testing::faults::failing(&["CreateThread"], 0, || start_worker(Calls::of(&crate::fpv::Api::stub())));
        let log = crate::log::take_lines();
        assert!(log.len() == 1 && log[0].starts_with("mesh: no worker thread (") && log[0].ends_with("): the rays stay"), "{log:?}");
    }

    #[test]
    fn the_worker_is_a_thread_of_its_own() {
        crate::testing::alone("mesh::tests::alone_the_worker_thread_loads_and_takes_back", &[]);
    }
}
