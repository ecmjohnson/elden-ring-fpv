//! The test scripts' acrobat (debug-tools only): flies a path of points in
//! acro mode, with dives, banked turns, loops and rolls (`gate` and `fly` in
//! an `autotest.txt`).
//!
//! It knows the whole flight before it starts, as a pilot who has flown the
//! line before: the motion through the points with the least change of its
//! acceleration (so that the sticks move as little as they can), the camera
//! turning gradually from one thing to the next, and from both the drone's
//! attitude, its turn rates and the throttle at every moment. In the air the
//! sticks play that, with gentle corrections on top. They are those of the
//! default quad (`freestyler-5`) with its own rates; `acro_lab.rs` measured
//! them.

use glam::{Mat3, Quat, Vec3};

const G: f32 = 9.81;
/// Seconds between the motion's samples.
const STEP: f32 = 0.05;
/// How much of its place at a point the motion gives up for smoothness,
/// seconds: at 0.45 it cuts a corner by some tens of centimetres.
const EASE: f64 = 0.45;
/// How much it gives up for the fall in a roll.
const FALL: f64 = 0.002;
/// The drone's own turns are spread over this long.
const TURN: f32 = 0.16;
/// The camera's turns are spread over this long, and a roll takes this long.
const LOOK: f32 = 0.30;
const HEADING: f32 = 0.45;
/// How steep the camera looks at most, radians.
const DOWN: f32 = -1.15;
const UP: f32 = 0.8;
const ROLL: f32 = 0.95;

/// A point of the path.
#[derive(Debug, Clone, Copy, Default)]
pub struct Gate {
    pub at: Vec3,
    /// m/s through it.
    pub speed: f32,
    /// Turns rolled from here on (right positive).
    pub roll: f32,
    /// What the camera looks at up to the next point, instead of along the
    /// path.
    pub look: Option<Vec3>,
}

/// The drone as libfpv reports it (its frame: Y up, X east, Z north).
#[derive(Debug, Clone, Copy, Default)]
pub struct Drone {
    pub pos: Vec3,
    pub vel: Vec3,
    pub rot: Quat,
    /// The camera over the drone's nose, radians.
    pub uptilt: f32,
}

#[derive(Debug, Clone, Copy, Default)]
struct Sample {
    at: Vec3,
    vel: Vec3,
    acc: Vec3,
    view: Vec3,
    /// Rolled so far, radians.
    roll: f32,
    /// The push along the props, the air's share in it.
    push: Vec3,
    /// The attitude but for the roll; the turn rates with it, body axes.
    rot: Quat,
    rates: Vec3,
}

pub struct Pilot {
    /// The first point; all below is from there (16 km from the map's
    /// corner a float only knows its place to 2 mm: too coarse for a bend).
    origin: Vec3,
    way: Vec<Sample>,
    /// Where in time each point is.
    times: Vec<f32>,
    /// The camera's uptilt the attitudes are for.
    uptilt: Option<f32>,
    /// Where in the motion the drone is, seconds.
    now: f32,
    /// What carries the path, if anything does.
    pub carrier: Option<Carrier>,
    integral: Vec3,
    correction: Vec3,
    sticks: Option<[f32; 4]>,
    /// Seconds flown, the farthest off the path, the fastest.
    pub t: f32,
    pub worst: f32,
    pub fastest: f32,
    pub off: f32,
    /// From the drone to where the motion has it now.
    pub gap: Vec3,
}

/// A body that moves and takes a path along (the walking mausoleum),
/// smoothed: it rocks and sways as it walks, and only its way counts.
#[derive(Debug, Clone, Copy)]
pub struct Carrier {
    /// Where it is, and its heading (radians).
    at: [f32; 4],
    speed: [f32; 4],
}

impl Carrier {
    pub fn new(at: Vec3, rot: Quat) -> Carrier {
        Carrier { at: [at.x, at.y, at.z, heading(rot)], speed: [0.0; 4] }
    }

    /// Each frame: where it is now.
    pub fn frame(&mut self, at: Vec3, rot: Quat, dt: f32) {
        let turn = |a: f32| (a + std::f32::consts::PI).rem_euclid(std::f32::consts::TAU) - std::f32::consts::PI;
        let now = [at.x, at.y, at.z, self.at[3] + turn(heading(rot) - self.at[3])];
        for i in 0..4 {
            // (A step takes it 4 s, and it sways 15 degrees.)
            let (near, keep) = if i == 3 { (0.25, 0.0) } else { (1.2, 0.35) };
            self.at[i] += self.speed[i] * dt;
            let e = now[i] - self.at[i];
            self.at[i] += e * near * dt;
            self.speed[i] += e * keep * dt;
        }
    }

    /// A place from it, along its own axes (level), in the world.
    pub fn place(&self, p: Vec3) -> Vec3 {
        Vec3::new(self.at[0], self.at[1], self.at[2]) + self.turned() * p
    }

    pub fn turned(&self) -> Quat {
        Quat::from_rotation_y(self.at[3])
    }
}

fn heading(rot: Quat) -> f32 {
    let nose = rot * Vec3::Z;
    nose.x.atan2(nose.z)
}

/// The motion through `points` at these times with the least fourth
/// derivative: samples [`STEP`] apart. In a roll (from, for how long) it
/// falls: the props can't hold the drone while it is upside down, so it rises
/// a little before and is caught after, as a pilot does it.
/// With `stop` it ends at rest too.
fn motion(points: &[Vec3], times: &[f32], rolls: &[(f32, f32)], stop: bool) -> Vec<Vec3> {
    let n = (times[times.len() - 1] / STEP).ceil() as usize + 3;
    // The normal equations, a band 4 wide below the diagonal.
    let mut a = vec![[0.0f64; 5]; n];
    let mut b = vec![[0.0f64; 3]; n];
    let c = [1.0, -4.0, 6.0, -4.0, 1.0];
    let w = STEP as f64 * EASE.powi(7) / (STEP as f64).powi(8);
    for k in 0..n - 4 {
        for i in 0..5 {
            for j in 0..=i {
                a[k + i][i - j] += w * c[i] * c[j];
            }
        }
    }
    let mut pull = |t: f32, p: Vec3, weight: f64| {
        let x = (t / STEP) as f64;
        let i = (x as usize).min(n - 2);
        let f = x - i as f64;
        for (d, u) in [(0, 1.0 - f), (1, f)] {
            a[i + d][0] += weight * u * u;
            for k in 0..3 {
                b[i + d][k] += weight * u * p[k] as f64;
            }
        }
        a[i + 1][1] += weight * f * (1.0 - f);
    };
    for (p, t) in points.iter().zip(times) {
        pull(*t, *p, 1.0);
    }
    // It starts at rest.
    pull(STEP, points[0], 30.0);
    pull(0.0, points[0], 30.0);
    if let (true, Some(&t), Some(&p)) = (stop, times.last(), points.last()) {
        pull(t - STEP, p, 30.0);
        pull(t, p, 30.0);
    }
    for &(from, long) in rolls {
        for k in 1..n - 1 {
            let x = (k as f32 * STEP - from) / long;
            if !(0.0..=1.0).contains(&x) {
                continue;
            }
            // (Most of it in the middle, upside down.)
            let fall = -(G * (std::f32::consts::PI * x).sin()) as f64;
            let c = [1.0, -2.0, 1.0].map(|c| c / (STEP as f64).powi(2));
            for i in 0..3 {
                for j in 0..=i {
                    a[k - 1 + i][i - j] += FALL * c[i] * c[j];
                }
                b[k - 1 + i][1] += FALL * c[i] * fall;
            }
        }
    }
    // Cholesky, in the band.
    for i in 0..n {
        for j in i.saturating_sub(4)..=i {
            let mut s = a[i][i - j];
            for k in i.saturating_sub(4)..j {
                s -= a[i][i - k] * a[j][j - k];
            }
            a[i][i - j] = if i == j { s.max(1e-12).sqrt() } else { s / a[j][0] };
        }
    }
    for k in 0..3 {
        for i in 0..n {
            for j in i.saturating_sub(4)..i {
                b[i][k] -= a[i][i - j] * b[j][k];
            }
            b[i][k] /= a[i][0];
        }
        for i in (0..n).rev() {
            for j in i + 1..(i + 5).min(n) {
                b[i][k] -= a[j][j - i] * b[j][k];
            }
            b[i][k] /= a[i][0];
        }
    }
    b.iter().map(|p| Vec3::new(p[0] as f32, p[1] as f32, p[2] as f32)).collect()
}

/// `v` averaged over its neighbours, `width` seconds to a side (a bell).
fn eased(v: &[Vec3], width: f32) -> Vec<Vec3> {
    let r = (3.0 * width / STEP) as i32;
    let bell = |d: i32| (-0.5 * (d as f32 * STEP / width).powi(2)).exp();
    (0..v.len() as i32)
        .map(|i| (-r..=r).map(|d| v[(i + d).clamp(0, v.len() as i32 - 1) as usize] * bell(d)).sum::<Vec3>() / (-r..=r).map(bell).sum::<f32>())
        .collect()
}

/// The turn from `a` to `b` in `a`'s own axes.
fn turn(a: Quat, b: Quat) -> Vec3 {
    let q = a.inverse() * b;
    (if q.w < 0.0 { -q } else { q }).to_scaled_axis()
}

impl Pilot {
    /// None with fewer than two points.
    pub fn new(gates: &[Gate]) -> Option<Pilot> {
        Pilot::along(gates, false)
    }

    /// The same, at rest at the last point.
    pub fn stopping(gates: &[Gate]) -> Option<Pilot> {
        Pilot::along(gates, true)
    }

    fn along(gates: &[Gate], stop: bool) -> Option<Pilot> {
        if gates.len() < 2 {
            return None;
        }
        let origin = gates[0].at;
        let points: Vec<Vec3> = gates.iter().map(|g| g.at - origin).collect();
        // The time between two points: the way there at their speeds. The way
        // is a curve, which the times shape in turn.
        let mut long: Vec<f32> = points.windows(2).map(|w| (w[1] - w[0]).length().max(0.1)).collect();
        let mut times = Vec::new();
        let mut at = Vec::new();
        for _ in 0..4 {
            times = vec![0.0f32];
            for (i, l) in long.iter().enumerate() {
                let from = if i == 0 { 2.0 } else { gates[i].speed };
                times.push(times[i] + l / (0.5 * (from + gates[i + 1].speed)));
            }
            let rolls: Vec<_> = gates.iter().zip(&times).filter(|(g, _)| g.roll != 0.0).map(|(g, t)| (*t, ROLL * g.roll.abs())).collect();
            at = motion(&points, &times, &rolls, stop);
            for (i, l) in long.iter_mut().enumerate() {
                let (a, b) = ((times[i] / STEP) as usize, (times[i + 1] / STEP) as usize);
                *l = 0.5 * *l + 0.5 * at[a..=b.max(a + 1)].windows(2).map(|w| (w[1] - w[0]).length()).sum::<f32>().max(0.1);
            }
        }
        let n = at.len();
        let vel: Vec<Vec3> = (0..n).map(|i| (at[(i + 1).min(n - 1)] - at[i.saturating_sub(1)]) / ((((i + 1).min(n - 1)) - i.saturating_sub(1)) as f32 * STEP)).collect();
        let acc: Vec<Vec3> = (0..n).map(|i| { let i = i.clamp(1, n - 2); (at[i + 1] + at[i - 1] - 2.0 * at[i]) / (STEP * STEP) }).collect();
        let view: Vec<Vec3> = (0..n)
            .map(|i| {
                let gate = times.partition_point(|t| *t <= i as f32 * STEP).clamp(1, gates.len()) - 1;
                let ahead = |s: f32| at[(i + (s / STEP) as usize).min(n - 1)] - at[i];
                match gates[gate].look {
                    Some(l) => l - origin - at[i],
                    None => ahead(0.5) + vel[i] * 0.1,
                }
                .normalize_or(vel[i].normalize_or(Vec3::Z))
            })
            .collect();
        // Its heading and its pitch by themselves: straight up or down the way
        // has no heading, so what lies around that moment gives it. And never
        // quite straight: a pilot looks where the drone comes out of a dive.
        let level = eased(&view.iter().map(|v| Vec3::new(v.x, 0.0, v.z)).collect::<Vec<_>>(), HEADING);
        let steep = eased(&view.iter().map(|v| Vec3::Y * v.y.clamp(-1.0, 1.0).asin().clamp(DOWN, UP)).collect::<Vec<_>>(), LOOK);
        let view: Vec<Vec3> = level.iter().zip(&steep).map(|(l, p)| l.normalize_or(Vec3::Z) * p.y.cos() + Vec3::Y * p.y.sin()).collect();
        let rolled = |t: f32| -> f32 {
            let full = |(g, at): (&Gate, &f32)| {
                let x = ((t - at) / (ROLL * g.roll.abs()).max(0.1)).clamp(0.0, 1.0);
                g.roll * std::f32::consts::TAU * x * x * x * (x * (x * 6.0 - 15.0) + 10.0)
            };
            gates.iter().zip(&times).map(full).sum()
        };
        let way = (0..n).map(|i| Sample { at: at[i], vel: vel[i], acc: acc[i], view: view[i].normalize_or(Vec3::Z), roll: rolled(i as f32 * STEP), ..Default::default() }).collect();
        Some(Pilot { origin, way, times, uptilt: None, now: 0.0, carrier: None, integral: Vec3::ZERO, correction: Vec3::ZERO, sticks: None, t: 0.0, worst: 0.0, fastest: 0.0, off: 0.0, gap: Vec3::ZERO })
    }

    /// The attitudes and turn rates all along the way, for this camera.
    fn prepare(&mut self, uptilt: f32) {
        self.uptilt = Some(uptilt);
        let mut hint = (Vec3::Y, Quat::from_rotation_arc(Vec3::Z, Vec3::new(self.way[0].view.x, 0.0, self.way[0].view.z).normalize_or(Vec3::Z)) * Vec3::Z);
        let mut asked = Vec::new();
        for s in &mut self.way {
            let (q, push) = attitude(s.acc + Vec3::Y * G, s.vel, s.view, hint, uptilt);
            hint = (q * Vec3::Y, q * Vec3::Z);
            s.push = push;
            asked.push(q);
        }
        // Eased: the moments that need the props decide, and what lies
        // between them (a dive, where any attitude does) goes over from one
        // to the other.
        let n = self.way.len() as i32;
        let r = (3.0 * TURN / STEP) as i32;
        for i in 0..n {
            let mut sum = glam::Vec4::ZERO;
            for d in -r..=r {
                let k = (i + d).clamp(0, n - 1) as usize;
                let q = glam::Vec4::from(asked[k]);
                let weight = (-0.5 * (d as f32 * STEP / TURN).powi(2)).exp() * (self.way[k].push.length() / G).clamp(0.08, 3.0);
                sum += q * if q.dot(glam::Vec4::from(asked[i as usize])) < 0.0 { -weight } else { weight };
            }
            self.way[i as usize].rot = Quat::from_vec4(sum.normalize());
        }
        let rolled = |s: &Sample| s.rot * Quat::from_rotation_z(-s.roll);
        let n = self.way.len();
        let rates: Vec<Vec3> = (0..n)
            .map(|i| {
                let (a, b) = (i.saturating_sub(1), (i + 1).min(n - 1));
                (turn(rolled(&self.way[a]), rolled(&self.way[i])) + turn(rolled(&self.way[i]), rolled(&self.way[b]))) / ((b - a) as f32 * STEP)
            })
            .collect();
        for (s, r) in self.way.iter_mut().zip(eased(&rates, 0.05)) {
            s.rates = r;
        }
    }

    pub fn length(&self) -> f32 {
        self.way.windows(2).map(|w| (w[1].at - w[0].at).length()).sum()
    }

    /// How long the motion takes.
    pub fn seconds(&self) -> f32 {
        self.times[self.times.len() - 1]
    }

    /// The way itself, every `m` metres or so: its points and speeds there.
    pub fn points(&self, m: f32) -> impl Iterator<Item = (Vec3, f32)> + '_ {
        let every = (m * self.way.len() as f32 / self.length().max(1.0)).max(1.0) as usize;
        self.way.iter().step_by(every).map(|s| (s.at + self.origin, s.vel.length()))
    }

    /// The hardest push the motion asks for, m/s2, and the hardest downwards
    /// (more than nothing: it falls faster than a drone does).
    pub fn hardest(&self) -> (f32, f32) {
        let push = |s: &Sample| s.acc + Vec3::Y * G;
        (self.way.iter().map(|s| push(s).length()).fold(0.0, f32::max), self.way.iter().map(|s| -push(s).y).fold(0.0, f32::max))
    }

    /// The start: where, and which way the drone faces.
    pub fn start(&self) -> (Vec3, Quat) {
        let d = self.way[0].view;
        (self.origin + self.way[0].at, Quat::from_rotation_y(d.x.atan2(d.z)))
    }

    pub fn done(&self) -> bool {
        self.now >= self.seconds()
    }

    fn sample(&self, t: f32) -> Sample {
        let x = (t / STEP).clamp(0.0, (self.way.len() - 1) as f32);
        let i = (x as usize).min(self.way.len() - 2);
        let (a, b, f) = (&self.way[i], &self.way[i + 1], x - i as f32);
        Sample {
            at: a.at.lerp(b.at, f),
            vel: a.vel.lerp(b.vel, f),
            acc: a.acc.lerp(b.acc, f),
            view: a.view.lerp(b.view, f).normalize_or(a.view),
            roll: a.roll + (b.roll - a.roll) * f,
            push: a.push.lerp(b.push, f),
            rot: a.rot.slerp(b.rot, f),
            rates: a.rates.lerp(b.rates, f),
        }
    }

    /// The sticks for this frame (roll, pitch, throttle, yaw), and whether
    /// in angle mode (a moment at the start, for the props to come up).
    pub fn sticks(&mut self, d: &Drone, dt: f32) -> ([f32; 4], bool) {
        self.t += dt;
        if self.t < 0.2 {
            return ([0.0, 0.0, -0.55, 0.0], true);
        }
        if self.uptilt.is_none_or(|u| (u - d.uptilt).abs() > 0.01) {
            self.prepare(d.uptilt);
        }
        // The drone as seen from what carries the path; its sticks are the
        // same there.
        let (b, v) = self.carrier.map_or(([0.0; 4], [0.0; 4]), |c| (c.at, c.speed));
        let back = Quat::from_rotation_y(-b[3]);
        self.fastest = self.fastest.max(d.vel.length());
        let d = Drone {
            pos: back * (d.pos - Vec3::new(b[0], b[1], b[2])) - self.origin,
            vel: back * (d.vel - Vec3::new(v[0], v[1], v[2])),
            rot: back * d.rot,
            uptilt: d.uptilt,
        };
        // The motion waits a little for a drone behind it, and hurries before
        // one ahead.
        let here = self.sample(self.now);
        let along = here.vel.normalize_or_zero();
        let ahead = (d.pos - here.at).dot(along) / here.vel.length().max(4.0);
        self.now += dt * (1.0 + 0.8 * ahead).clamp(0.6, 1.3);
        let want = self.sample(self.now);
        let off = want.at - d.pos;
        self.gap = off;
        self.off = (off - along * off.dot(along)).length();
        self.worst = self.worst.max(self.off);

        // The corrections: slow and soft, the motion itself does the rest.
        self.integral = (self.integral + off * dt * 0.9).clamp_length_max(5.0);
        let pull = (off * 4.5 + (want.vel - d.vel) * 3.6).clamp_length_max(16.0) + self.integral;
        self.correction += (pull - self.correction) * (dt / 0.07).min(1.0);
        // (What the sticks ask now the drone does some frames later.)
        let soon = self.sample(self.now + 0.06);
        let push = soon.push + self.correction;
        // Tilted towards a correction to the side, a little; one along the
        // props is the throttle's.
        let props = soon.rot * Vec3::Y;
        let aside = (self.correction - props * self.correction.dot(props)) / soon.push.length().max(G);
        let tilt = Quat::from_rotation_arc(props, (props + aside.clamp_length_max(0.45)).normalize());
        let to = tilt * soon.rot * Quat::from_rotation_z(-soon.roll);
        let err = turn(d.rot, to);
        let rates = soon.rates + (err * Vec3::new(1.0, 0.8, 1.0) * 6.0).clamp_length_max(7.0);
        // Along the props as they are now (they push less against air that
        // comes at them).
        let up = d.rot * Vec3::Y;
        let thrust = push.dot(up).max(0.0) + 0.078 * d.vel.dot(up).max(0.0).powi(2);
        let s = [-rate(rates.z), rate(rates.x), throttle(thrust), rate(rates.y)];
        // Fingers, not switches.
        let was = self.sticks.unwrap_or(s);
        let s = std::array::from_fn(|i| was[i] + (s[i] - was[i]) * (dt / if i == 2 { 0.05 } else { 0.03 }).min(1.0));
        self.sticks = Some(s);
        (s, false)
    }
}

/// A flight by the speed wanted, instead of along a path known before.
#[derive(Debug, Clone, Copy, Default)]
pub struct Steering {
    /// m/s, and which way the camera looks.
    pub speed: Vec3,
    pub view: Vec3,
    /// What is missing after a while (wind, the props' real push), and the
    /// sticks as they are.
    integral: Vec3,
    sticks: Option<[f32; 4]>,
}

impl Steering {
    /// The sticks for this frame (roll, pitch, throttle, yaw), in acro mode.
    pub fn sticks(&mut self, d: &Drone, dt: f32) -> [f32; 4] {
        let off = self.speed - d.vel;
        self.integral = (self.integral + off.clamp_length_max(6.0) * dt * 0.4).clamp_length_max(12.0);
        // (The air's share about as it is at 20 m/s.)
        let mut push = (off * 1.2).clamp_length_max(10.0) + self.integral + d.vel * 0.3 + Vec3::Y * G;
        // Never steeper than 70 degrees.
        push.y = push.y.max(2.0);
        let flat = push.with_y(0.0);
        push = flat.clamp_length_max(push.y * 2.7) + Vec3::Y * push.y;
        let top = push.normalize();
        let nose = (self.view - top * self.view.dot(top)).normalize_or(d.rot * Vec3::Z);
        let to = Quat::from_mat3(&Mat3::from_cols(top.cross(nose), top, nose));
        let up = d.rot * Vec3::Y;
        let rates = (turn(d.rot, to) * Vec3::new(1.0, 0.6, 1.0) * 5.0).clamp_length_max(5.0);
        // (Capped: with more it holds itself at full throttle. And none on the
        // way down.)
        let air = 0.078 * d.vel.dot(up).clamp(0.0, 15.0).powi(2);
        let thrust = push.dot(up).max(0.0) + air * (push.y / G).clamp(0.0, 1.0);
        let s = [-rate(rates.z), rate(rates.x), throttle(thrust), rate(rates.y)];
        let was = self.sticks.unwrap_or(s);
        let s = std::array::from_fn(|i| was[i] + (s[i] - was[i]) * (dt / 0.05).min(1.0));
        self.sticks = Some(s);
        s
    }
}

/// The attitude for a push (m/s², gravity's share in it, the air's not yet)
/// at this speed, the camera towards `view`; and the push with the air's
/// share. `was`: the way the props push and the nose now.
fn attitude(push: Vec3, vel: Vec3, view: Vec3, (up, nose): (Vec3, Vec3), uptilt: f32) -> (Quat, Vec3) {
    // With hardly any push any attitude does: the camera's. And the faster it
    // falls the more: flat, the air would hold the drone up.
    let falling = smooth((-vel.y - 5.0) / 9.0) * 9.0;
    let over = (up - view * up.dot(view)).normalize_or(Vec3::Y);
    let looking = over * uptilt.cos() + view * uptilt.sin();
    let mut top = push.normalize_or(up);
    let mut all = push;
    // (A little at a time: at 20 m/s it would jump to and fro.)
    for _ in 0..16 {
        // The air holds back what moves across the props.
        let across = vel - top * vel.dot(top);
        all = push + across * (0.10 + 0.125 * all.length().sqrt() + 0.004 * across.length());
        let next = (all + looking * (6.0 * (-all.length() / 3.0).exp() + falling)).normalize_or(up);
        top = top.lerp(next, 0.22).normalize_or(next);
    }
    let flat = |v: Vec3| v - top * v.dot(top);
    // (Seen from right over or under it, it has no direction.)
    let ahead = flat(view);
    let nose = (ahead * smooth(ahead.length() / 0.3) + flat(nose) * 0.05).normalize_or(nose);
    (Quat::from_mat3(&Mat3::from_cols(top.cross(nose), top, nose)), all)
}

fn smooth(x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

/// The stick for a turn rate, rad/s (Betaflight's "actual" rates: 70 deg/s
/// around the middle, 670 at the end, no expo).
fn rate(r: f32) -> f32 {
    let d = r.to_degrees().abs().min(670.0);
    ((-70.0 + (70.0f32 * 70.0 + 4.0 * 600.0 * d).sqrt()) / 1200.0).min(1.0) * r.signum()
}

/// The throttle stick for a push along the props' axis, m/s².
fn throttle(a: f32) -> f32 {
    const T: [(f32, f32); 9] = [(0.7, -1.0), (2.1, -0.8), (8.0, -0.6), (16.8, -0.4), (27.4, -0.2), (38.8, 0.0), (56.5, 0.3), (73.2, 0.6), (93.0, 1.0)];
    let i = T.partition_point(|t| t.0 <= a).clamp(1, T.len() - 1);
    let ((a0, s0), (a1, s1)) = (T[i - 1], T[i]);
    (s0 + (s1 - s0) * (a - a0) / (a1 - a0)).clamp(-0.98, 1.0)
}
