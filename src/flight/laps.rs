//! Debug-tools: long flights that go round and round, to see what grows: over
//! the land (`cruise`) and to and fro on an acrobat's path (`fly laps`).
//! While they fly, the script's clock stands still.

use super::*;
use crate::acro::Gate;
use crate::{autotest, memory};

/// How far ahead the ground is looked at, metres.
const AHEAD: [f32; 10] = [0.0, 25.0, 50.0, 80.0, 120.0, 170.0, 230.0, 300.0, 400.0, 520.0];
/// So near a point it has been reached, metres (level).
const REACHED: f32 = 80.0;
/// How fast it climbs and comes down, m/s.
const CLIMB: f32 = 9.0;
/// Hardly moved for this long: stuck, seconds.
const STUCK: f64 = 12.0;
/// The wait at the end of a path before what is held is counted, seconds.
const SETTLE: f64 = 2.5;

pub(super) struct Laps {
    /// Overworld metres; of `cruise` the height is the least to fly at.
    points: Vec<Gate>,
    laps: u32,
    lap: u32,
    next: usize,
    memory: memory::Laps,
    kind: Kind,
}

enum Kind {
    Land(Land),
    /// The path is flown the other way next; since when it has been done.
    Path(bool, Option<f64>),
}

struct Land {
    clearance: f32,
    speed: f32,
    since: f64,
    flown: f32,
    last: Vec3,
    /// Where it was when it had last moved on, and when that was.
    moved: (Vec3, f64),
    stuck: u32,
    told: f64,
    hits: u32,
    /// Looks at the ground, those that found none, and the tiles passed.
    looks: (u32, u32),
    tiles: Vec<i32>,
}

impl Mod {
    /// `cruise`: over the land through `points`, `laps` times.
    pub(super) fn cruise(&mut self, points: &[Gate], clearance: f32, speed: f32, laps: u32) {
        let (Some(at), false) = (self.drone_global(), points.is_empty()) else {
            log!("autotest: cruise: no flight, or no points");
            return;
        };
        let now = log::elapsed();
        let hits = self.telemetry().impacts;
        let land = Land { clearance, speed, since: now, flown: 0.0, last: at, moved: (at, now), stuck: 0, told: now, hits, looks: (0, 0), tiles: Vec::new() };
        self.dbg.laps = Some(Laps { points: points.to_vec(), laps, lap: 1, next: 0, memory: memory::Laps::new(), kind: Kind::Land(land) });
        self.dbg.inspect.start();
        let around: f32 = (0..points.len()).map(|i| (points[(i + 1) % points.len()].at - points[i].at).length()).sum();
        log!("cruise: {laps} laps of {:.1} km through {} points, {clearance} m above the ground", around / 1e3, points.len());
        self.busy(true);
    }

    /// `fly laps`: the path has begun, and goes back and forth.
    pub(super) fn to_and_fro(&mut self, gates: &[Gate], laps: u32) {
        self.dbg.laps = Some(Laps { points: gates.to_vec(), laps, lap: 1, next: 1, memory: memory::Laps::new(), kind: Kind::Path(true, None) });
        self.busy(true);
    }

    fn busy(&mut self, on: bool) {
        if let Some(s) = &mut self.dbg.autotest {
            s.busy = on;
        }
    }

    /// One frame of the laps; `flown`: a path has just been flown. What the
    /// script has to do next, if anything.
    pub(super) fn laps_step(&mut self, flown: bool) -> autotest::Command {
        let Some(mut l) = self.dbg.laps.take() else { return autotest::Command::None };
        if self.dbg.autotest.as_ref().is_none_or(|s| !s.busy) {
            log!("laps: given up in lap {}", l.lap);
            return autotest::Command::None;
        }
        let Some(at) = self.drone_global().filter(|_| self.flight.is_some()) else {
            log!("laps: the flight is over in lap {}", l.lap);
            self.busy(false);
            return autotest::Command::None;
        };
        let now = log::elapsed();
        let out = match &mut l.kind {
            Kind::Land(land) => {
                let (out, there) = self.over_land(land, l.points[l.next].at, at, now, l.lap);
                if there {
                    l.memory.at(l.next);
                    l.next += 1;
                    if l.next == l.points.len() {
                        self.dbg.inspect.report("the lap");
                        l.next = 0;
                        l.lap += 1;
                    }
                }
                out
            }
            Kind::Path(back, since) => {
                if flown {
                    *since = Some(now);
                }
                if since.is_some_and(|s| now - s > SETTLE) {
                    l.memory.at(l.next);
                    if l.next == 0 {
                        l.lap += 1;
                    }
                    l.next = 1 - l.next;
                    *since = None;
                    let mut path = l.points.clone();
                    if *back {
                        path.reverse();
                    }
                    *back = !*back;
                    if l.lap <= l.laps { autotest::Command::Fly(path, false, 0) } else { autotest::Command::None }
                } else {
                    autotest::Command::None
                }
            }
        };
        if l.lap <= l.laps {
            self.dbg.laps = Some(l);
            return out;
        }
        if let Kind::Land(land) = &l.kind {
            let hits = self.telemetry().impacts - land.hits;
            log!(
                "cruise: done: {} laps, {:.1} km in {:.0} s, through {} map tiles, {} hits, stuck {} times, {:.1} % without ground",
                l.laps,
                land.flown / 1e3,
                now - land.since,
                land.tiles.len(),
                hits,
                land.stuck,
                land.looks.1 as f32 * 100.0 / land.looks.0.max(1) as f32
            );
            let y = self.frame.position[1];
            let heading = self.telemetry().heading;
            if let Some(s) = &mut self.dbg.autotest {
                s.follow_heading(y, 0.0, heading, true);
            }
        }
        l.memory.report();
        self.busy(false);
        autotest::Command::None
    }

    /// One frame towards `to`; whether it is there.
    fn over_land(&mut self, l: &mut Land, to: Vec3, at: Vec3, now: f64, lap: u32) -> (autotest::Command, bool) {
        let Some(o) = self.flight.as_ref().map(|f| f.drone_havok) else { return (autotest::Command::None, false) };
        l.flown += (at - l.last).with_y(0.0).length();
        l.last = at;
        if let Some(b) = game::main_player().map(|p| p.current_block_id.0) {
            if l.tiles.last() != Some(&b) && !l.tiles.contains(&b) {
                l.tiles.push(b);
            }
        }
        let way = (to - at).with_y(0.0);
        let dir = way.normalize_or(Vec3::Z);
        let speed = Vec3::from_array(self.frame.velocity).with_y(0.0).length();
        // The ground along the way: how much higher it wants the drone, and
        // how fast it has to climb for that.
        let (mut up, mut climb, mut why) = (to.y - at.y, 0.0f32, None);
        let mut under = false;
        for d in AHEAD {
            let from = o + dir * d + Vec3::Y * 300.0;
            let ground = game::cast_ray(from, -Vec3::Y * 1500.0, game::RAY_FILTER_MAP);
            if d == 0.0 {
                l.looks.0 += 1;
                l.looks.1 += ground.is_none() as u32;
            }
            let Some(g) = ground else { continue };
            let more = g.y + l.clearance - o.y;
            under |= d == 0.0 && g.y > o.y + 1.0;
            up = up.max(more);
            let c = more / (d.max(10.0) / speed.max(8.0));
            if c > climb {
                (climb, why) = (c, Some((d, more)));
            }
        }
        // A wall that the looks from above missed.
        if let Some(h) = game::cast_ray(o, dir * 100.0, game::RAY_FILTER_MAP) {
            up = up.max(20.0);
            let c = 20.0 / ((h - o).length().max(5.0) / speed.max(8.0));
            if c > climb {
                (climb, why) = (c, Some(((h - o).length(), 20.0)));
            }
        }
        // Slower where it has to climb more than it can on the way; back out
        // from under a rock.
        let want = if under {
            -dir * 7.0
        } else {
            dir * l.speed * (0.8 * CLIMB / climb.max(0.1)).clamp(0.0, 1.0) + Vec3::Y * (up * 0.7).clamp(-CLIMB, CLIMB)
        };
        if let Some(s) = &mut self.dbg.autotest {
            s.steer(want, dir);
        }
        if now - l.told > 10.0 {
            l.told = now;
            let here = self.dbg.inspect.here();
            log!("cruise: lap {lap}, {:.1} km: at overworld {at:.0?}, {speed:.0} m/s, {:.0} m to go, over {here}; {up:.0} m up for {why:.0?}", l.flown / 1e3, way.length());
        }
        if (at - l.moved.0).length() > 15.0 {
            l.moved = (at, now);
        } else if now - l.moved.1 > STUCK {
            l.moved = (at, now);
            l.stuck += 1;
            log!("cruise: stuck at overworld {at:.1?} (time {}), put higher", l.stuck);
            return (autotest::Command::Lift(60.0), false);
        }
        (autotest::Command::None, way.length() < REACHED)
    }
}
