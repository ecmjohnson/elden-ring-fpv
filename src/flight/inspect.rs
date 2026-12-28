//! Debug-tools: how a test flight goes: the time each frame took, and the
//! rooms of the dungeon that were under the drone.

use std::collections::BTreeMap;
use std::time::Instant;

use glam::Vec3;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::core::{s, w};

use crate::msb::rd;
use crate::rooms::{Bits, Rooms};
use crate::{game, log, maps};

/// A frame that takes this long is seen as a stutter, milliseconds.
const SLOW: f32 = 50.0;
/// So many of them are logged for a path.
const LOGGED: u32 = 40;
/// The layer of what has only its coarse collision (`src/rooms.rs`).
const COARSE: u32 = 0x38;
/// In a building (HitGeom): its state, 4 with the detailed collision wanted,
/// and two bytes on whether there is one.
const STATE: usize = 0xd0;
/// So many bodies a frame are looked at for the rooms of the maps under the
/// drone (there are tens of thousands: all at once took 80 ms).
const PER_FRAME: u32 = 300;
/// The floor under the drone counts to here, metres.
const REACH: f32 = 60.0;

#[derive(Default)]
pub(super) struct Inspect {
    last: Option<Instant>,
    times: Vec<f32>,
    slow: u32,
    n: u32,
    /// The rooms that were under the drone, by map.
    rooms: BTreeMap<i32, Bits>,
    /// What is under the drone: the floor and its room (None: a body that is
    /// no floor of a dungeon's), its height (overworld).
    here: Option<(Option<(u64, Bits)>, f32)>,
    /// How often there was a floor under it, how often its detailed collision
    /// wasn't loaded, and how often it has none.
    floors: (u32, u32, u32),
    noted: Option<Instant>,
    /// The rooms of each map, as far as it was loaded.
    all: BTreeMap<i32, Bits>,
    /// The next body to look at for those.
    body: u32,
}

/// The numbers of the rooms in `b`.
pub fn numbers(b: Bits) -> Vec<u32> {
    (0..256).filter(|i| b[*i as usize / 32] >> (i % 32) & 1 != 0).collect()
}

fn add(to: &mut Bits, b: Bits) {
    to.iter_mut().zip(b).for_each(|(t, b)| *t |= b);
}

/// Whether a building (its object) has no detailed collision: its flags say
/// so, or it wants it and has none (the same models always do).
fn only_coarse(o: usize) -> bool {
    rd::<[u8; 3]>(o + STATE).is_some_and(|[state, _, flags]| flags & 8 != 0 || state == 4)
}

impl Inspect {
    /// A path begins: its frames only.
    pub fn start(&mut self) {
        self.times.clear();
        self.slow = 0;
        self.last = None;
    }

    /// Each frame of a flight, with the drone at `at` (overworld), `o` for
    /// Havok.
    pub fn frame(&mut self, at: Vec3, o: Vec3, rooms: &Rooms, on_path: bool) {
        let now = Instant::now();
        let ms = self.last.replace(now).map(|l| (now - l).as_secs_f32() * 1e3);
        if let Some(ms) = ms {
            self.times.push(ms);
            if ms > SLOW {
                self.slow += 1;
                if self.slow <= LOGGED {
                    log!("inspect: a frame of {ms:.0} ms at overworld {at:.0?}, over {}", self.here());
                }
            }
        }
        crate::frames::next(ms.filter(|ms| *ms > SLOW));
        self.n += 1;
        if let Some(bodies) = game::bodies().filter(|_| !self.rooms.is_empty()) {
            for _ in 0..PER_FRAME.min(bodies.count()) {
                let id = self.body % bodies.count();
                self.body = id + 1;
                let Some(f) = bodies.floor(id).filter(|f| self.rooms.contains_key(&maps::hit_block(*f).0)) else { continue };
                if let Some(b) = bodies.object(id).and_then(|o| rooms.own(f, o)) {
                    add(self.all.entry(maps::hit_block(f).0).or_default(), b);
                }
            }
        }
        if self.n % 6 != 0 {
            return;
        }
        self.here = game::cast_ray_body(o + Vec3::Y * 0.3, -Vec3::Y * REACH, game::RAY_FILTER_MAP).map(|hit| {
            let floor = game::bodies().and_then(|bodies| {
                let handle = bodies.floor(hit.body)?;
                if on_path {
                    self.floors.0 += 1;
                    if bodies.shape(hit.body).is_some_and(|b| b.layer == COARSE) {
                        let only = handle as u32 >> 28 == 8 && bodies.object(hit.body).is_some_and(only_coarse);
                        *(if only { &mut self.floors.2 } else { &mut self.floors.1 }) += 1;
                    }
                }
                Some((handle, rooms.own(handle, bodies.object(hit.body)?)?))
            });
            (floor, at.y + hit.point.y - o.y)
        });
        if let Some((Some((h, own)), _)) = self.here {
            add(self.rooms.entry(maps::hit_block(h).0).or_default(), own);
        }
        if on_path && self.noted.is_none_or(|n| (now - n).as_secs_f32() > 0.5) {
            self.noted = Some(now);
            log!("inspect: at overworld {at:.1?} over {}{}", self.here(), link());
        }
    }

    /// The floor under the drone, in words.
    pub fn here(&self) -> String {
        match self.here {
            Some((Some((h, own)), y)) => format!("{} at {y:.1}, room {:?}", maps::hit_name(h), numbers(own)),
            Some((None, y)) => format!("something without a room at {y:.1}, room []"),
            None => format!("nothing within {REACH:.0} m"),
        }
    }

    /// The log lines a test's `;! expect` looks for.
    pub fn report(&mut self, what: &str) {
        let mut t = std::mem::take(&mut self.times);
        if !t.is_empty() {
            t.sort_by(f32::total_cmp);
            let part = |p: f32| t[((t.len() - 1) as f32 * p) as usize];
            let over = |ms: f32| t.iter().filter(|x| **x > ms).count();
            log!(
                "inspect: {what}: {} frames in {:.1} s: median {:.1} ms, 95 % {:.1}, 99 % {:.1}, worst {:.0}; {} over 50 ms, {} over 100 ms",
                t.len(),
                t.iter().sum::<f32>() / 1e3,
                part(0.5),
                part(0.95),
                part(0.99),
                part(1.0),
                over(SLOW),
                over(100.0)
            );
        }
        if let (n @ 1.., coarse, only) = std::mem::take(&mut self.floors) {
            let part = |k: u32| k as f32 * 100.0 / n as f32;
            log!("inspect: {what}: {:.1} % of its floors without their detailed collision, {:.1} % have none", part(coarse), part(only));
        }
        for (m, r) in &self.rooms {
            let (r, all) = (numbers(*r), numbers(self.all.get(m).copied().unwrap_or_default()));
            if !all.is_empty() {
                log!("inspect: {what}: {} of the {} rooms of {} ({} %): {r:?}", r.len(), all.len(), maps::name(eldenring::cs::BlockId(*m)), r.len() * 100 / all.len());
            }
        }
    }

    /// No flight: the next one starts anew.
    pub fn flight_over(&mut self) {
        if self.n > 0 {
            self.report("the flight");
            *self = Default::default();
        }
    }
}

/// libfpv's simulated radio link, if the player has it on.
fn link() -> String {
    #[repr(C)]
    #[derive(Default)]
    struct State {
        size: u32,
        enabled: i32,
        connected: i32,
        quality: f32,
        rssi: f32,
        snr: f32,
        power: f32,
        sensitivity: f32,
        rate: f32,
    }
    let mut s = State { size: std::mem::size_of::<State>() as u32, ..Default::default() };
    let Some(get) = (unsafe { GetModuleHandleW(w!("libfpv.dll")).ok().and_then(|m| GetProcAddress(m, s!("fpv_rc_link_get_state"))) }) else {
        return String::new();
    };
    let get: unsafe extern "C" fn(*mut State) -> i32 = unsafe { std::mem::transmute(get) };
    unsafe { get(&mut s) };
    if s.enabled == 0 {
        return String::new();
    }
    format!("; radio link {:.0} % at {:.0} dBm, {}", s.quality, s.rssi, if s.connected != 0 { "connected" } else { "lost" })
}
