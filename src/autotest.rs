//! Scripted test flights (INTEGRATION.md, "Testing without a human").
//!
//! The test harness writes `autotest.txt` next to the DLL before starting the
//! game. The mod renames it to `autotest.started` when it reads it, so a later
//! normal start never runs it again. Each line is `<seconds> <command>`,
//! timed from the first frame in game with libfpv ready:
//!
//! ```text
//! 3    launch                     ; same as F9
//! 3.5  preset Tiny Whoop          ; switch the quad
//! 4    ch 0 0 -1 0 1 1 -1 -1 -1 -1 ; roll pitch throttle yaw aux1..aux6, -1..1, held until changed
//! 12   release                    ; stop injecting sticks
//! 12   repair                     ; same as R
//! 13   end                        ; same as F9 in flight
//! 14   stop                       ; the script is over
//! 15   press F9 0.2               ; the test runner holds the key 0.2 s (a real key press)
//! 20   follow 40 0.5              ; hold 40 m above the ground, pitch stick 0.5 (armed, angle mode)
//! 20   follow 40 0.5 315          ; ... and turn to heading 315° (0 north, 90 east)
//! 20   altitude 400 0.5 315       ; hold 400 m in libfpv's frame instead (above everything)
//! 30   lift 50                    ; test recovery: the drone put 50 m higher, upright
//! 1    set force_block 0          ; flip a runtime switch (force_block, carry_ground)
//! 40   gate 12506 735 12151 15    ; a point of an acrobatic flight, 15 m/s through it
//! 41   fly                        ; that flight, in acro mode (src/acro.rs)
//! 50   replay play                ; F8 > Replay: the last flight (play 1: the one
//!                                 ; before); ghost, stop, seek 12, speed 2,
//!                                 ; pause 1, camera 2 (the free camera; 0: the goggles')
//! 41   fly laps 5                 ; there and back five times, the clock waiting for it
//! 41   cruise 60 30 4             ; or over the land through those points, 60 m
//!                                 ; above it at 30 m/s, four laps
//! ```
//!
//! `follow` flies by itself: throttle from the height above the ground (a
//! PID on the ray down from the drone), yaw toward the heading if given.
//!
//! Cleanup: injected sticks stop with the script, and a flight the script
//! launched is ended 20 s after the script's last line if no one took over.

use std::path::Path;

use crate::acro;
use crate::fpv::{Api, FPV_CHANNEL_COUNT};
use crate::log;

#[derive(Debug, Clone)]
pub enum Command {
    None,
    Launch,
    End,
    /// Y: the character back to the launch spot.
    Return,
    /// F8 > Replay: what, and its value.
    Replay(String, f32),
    /// A runtime switch (`set <key> <value>`).
    Set(String, f32),
    /// Test recovery: the drone put `m` metres higher, upright and still.
    Lift(f32),
    /// End even with no ground under the drone (the cleanup): the
    /// character goes to the last ground the drone flew over.
    ForceEnd,
    Preset(String),
    Repair,
    /// Test: the drone this far in front of the nearest wall, facing it.
    Ram(f32),
    /// Test: hold this height and pitch towards a legacy map (area number).
    Aim(u8, f32, f32),
    /// Test: the drone teleported this high above a legacy map's origin,
    /// and held there.
    Goto(u8, f32),
    /// Test: the drone teleported to this overworld position (metres:
    /// tile x * 256 + x, y, tile z * 256 + z), and held there.
    GotoAt([f32; 3]),
    /// Test: the drone teleported 1 m over a lift's plate, at the end the
    /// lift is at: x, the plate's height at the top and at the bottom, z
    /// (overworld metres).
    GotoLift([f32; 4]),
    /// Test: fly towards this overworld position at its height, pitch stick.
    AimAt([f32; 3], f32),
    /// Test: the path through these points in acro mode (overworld metres, or
    /// from the body `set over_mover` or `set pick_mover` chose).
    /// Laps there and back; 0: once, one way.
    Fly(Vec<acro::Gate>, bool, u32),
    /// Test: over the land through these points (overworld metres, the height
    /// the least to fly at), so high above the ground, so fast (m/s), so many
    /// laps.
    Cruise(Vec<acro::Gate>, f32, f32, u32),
    /// Test: the path from where the drone is through these points (overworld
    /// metres), if nothing is in the way.
    Go(Vec<acro::Gate>),
    /// Test: the same to one point, so far ahead, to the right and up (metres
    /// from the drone, along its heading), at this speed.
    Move([f32; 3], f32),
    /// Turn to face the launch spot, holding this height above it.
    FaceHome(f32),
    /// Test, on foot: the game's own warp to a site of grace
    /// (BonfireWarpParam row), with its loading screen.
    Warp(u32),
    /// Test: the game's debug character creator: chr id, NpcParam,
    /// NpcThinkParam, CharaInitParam, at (dx, dz) metres: in a flight east
    /// and north of the launch spot, on foot right and ahead of the game's
    /// camera (on the ground there).
    Spawn([i32; 4], [f32; 2]),
    /// Test: the drone put at the launch spot plus (dx, dy, dz) metres
    /// (east, up, north), facing the launch spot.
    GotoHome([f32; 3]),
    /// Test: the floor material (HitMtrlParam row) on a grid around the
    /// drone (radius, step, metres), the hidden character set down on each
    /// point for a few frames; points with a special material are logged.
    MaterialScan(f32, f32, f32, bool),
    /// Test, on foot: walk the character towards this overworld (x, z) at
    /// this speed (m/s), its height left to the game; 0 0 0 stops.
    Walk([f32; 2], f32),
    /// Test, on foot: the character put at this overworld position.
    Place([f32; 3]),
    /// Test: which game code writes the character's ChrIns.block_id.
    WatchChrBlock(f32),
    /// Test: the drone moved this far straight down without the mod's own
    /// bookkeeping, as if it went through the ground (the tunnel guard).
    Sink(f32),
    /// Test: open the save file for writing as the game does (held back
    /// during a flight).
    SaveProbe,
    /// Test: log which game code writes the player's block, for this long.
    WatchBlock(f32),
}

/// What the flight logic tells the script each frame.
#[derive(Debug, Clone, Copy, Default)]
pub struct Telemetry {
    /// Height above the ground (ray down), None when no ground within reach.
    pub agl: Option<f32>,
    /// Vertical speed, m/s, up positive.
    pub vy: f32,
    /// Heading in degrees, 0 north (+Z), 90 east (+X).
    pub heading: f32,
    /// The drone's height in libfpv's steady frame (metres).
    pub y: f32,
    /// Where it is (libfpv's frame) and its speed, for the log.
    pub pos: [f32; 3],
    pub speed: f32,
    /// For the acrobat: the drone, and where the body is that its path goes
    /// with (libfpv's frame).
    pub drone: acro::Drone,
    pub mover: Option<acro::Carrier>,
    /// Hits so far in this flight.
    pub impacts: u32,
}

#[derive(Debug, Clone, Copy)]
struct Follow {
    height: f32,
    pitch: f32,
    heading: Option<f32>,
    /// Hold this absolute height (libfpv frame) instead of a height above
    /// the ground.
    absolute: bool,
    /// And this place (libfpv frame, level).
    place: Option<[f32; 2]>,
}

#[derive(Debug, Clone)]
enum Op {
    Lift(f32),
    Ram(f32),
    Aim(u8, f32, f32),
    /// Test: the drone teleported this high above a legacy map's origin,
    /// and held there.
    Goto(u8, f32),
    GotoAt([f32; 3]),
    /// To a lift: x, the plate's height at the top and at the bottom, z.
    GotoLift([f32; 4]),
    AimAt([f32; 3], f32),
    Gate(acro::Gate),
    Fly(bool, u32),
    Cruise(f32, f32, u32),
    Go(Option<acro::Gate>),
    Move([f32; 3], f32),
    /// From here on the commands come from `live.txt`, until its `resume`.
    Live,
    Resume,
    /// Turn to this heading, holding the height.
    Face(f32),
    /// The runner films from here on (a name), or stops ("").
    Film(String),
    /// Turn to face the launch spot, holding this height above it.
    FaceHome(f32),
    Warp(u32),
    Spawn([i32; 4], [f32; 2]),
    GotoHome([f32; 3]),
    MaterialScan(f32, f32, f32, bool),
    Walk([f32; 2], f32),
    Place([f32; 3]),
    /// Test: which game code writes the character's ChrIns.block_id.
    WatchChrBlock(f32),
    /// Test: the drone moved this far straight down without the mod's own
    /// bookkeeping, as if it went through the ground (the tunnel guard).
    Sink(f32),
    WatchBlock(f32),
    SaveProbe,
    Set(String, f32),
    Follow(Follow),
    Launch,
    End,
    Return,
    Replay(String, f32),
    Preset(String),
    Repair,
    Channels([f32; FPV_CHANNEL_COUNT]),
    Release,
    Stop,
    /// Test: the runner (tools\systest.ps1) presses this key for real,
    /// held this long, when it reads the log line.
    Press(String, f32),
}

impl Script {
    /// Hold `height` over the ground with this pitch stick, along `heading`
    /// (the flight works the heading out for `aim`).
    pub fn follow_heading(&mut self, height: f32, pitch: f32, heading: f32, absolute: bool) {
        self.follow = Some(Follow { height, pitch, heading: Some(heading), absolute, place: None });
        self.steering = None;
        self.channels = None;
        self.pilot = None;
    }

    /// At this speed (m/s, libfpv's frame) from here on, looking along `view`.
    pub fn steer(&mut self, speed: glam::Vec3, view: glam::Vec3) {
        let s = self.steering.get_or_insert_default();
        (s.speed, s.view) = (speed, view);
        self.follow = None;
        self.channels = None;
        self.pilot = None;
    }

    /// Flies `path` from here on.
    pub fn fly(&mut self, path: acro::Pilot) {
        self.follow = None;
        self.channels = None;
        self.pilot = Some((path, None, 0.0));
    }
}

pub struct Script {
    dir: std::path::PathBuf,
    ops: Vec<(f32, Op)>,
    /// `live`: the script's own commands after it, which wait, and when
    /// `live.txt` is looked for next.
    live: Option<(Vec<(f32, Op)>, f32)>,
    /// How many paths it has flown to their ends.
    pub flown: u32,
    next: usize,
    t: f32,
    channels: Option<[f32; FPV_CHANNEL_COUNT]>,
    follow: Option<Follow>,
    /// The points for the next `fly`; the acrobat, the hits when it started,
    /// and when it logs next.
    gates: Vec<acro::Gate>,
    pilot: Option<(acro::Pilot, Option<u32>, f32)>,
    steering: Option<acro::Steering>,
    integral: f32,
    done_at: Option<f32>,
    cleaned: bool,
    /// The script's clock waits (a `warp` until the character is at the
    /// start).
    held: bool,
    /// The same while the flight goes round and round (`src/flight/laps.rs`).
    pub busy: bool,
}

/// `gate x y z speed [roll <turns>] [look x y z]`, without its first word.
pub fn gate(rest: &[&str]) -> acro::Gate {
    let num = |i: usize| rest.get(i).and_then(|v| v.parse::<f32>().ok()).unwrap_or(0.0);
    let word = |w: &str| rest.iter().position(|r| *r == w);
    acro::Gate {
        at: glam::Vec3::new(num(0), num(1), num(2)),
        speed: num(3).max(1.0),
        roll: word("roll").map_or(0.0, |i| num(i + 1)),
        look: word("look").map(|i| glam::Vec3::new(num(i + 1), num(i + 2), num(i + 3))),
    }
}

impl Script {
    /// A script's text, taken: the file is renamed.
    fn take(dir: &Path, name: &str) -> Option<String> {
        let path = dir.join(name).with_extension("txt");
        let text = std::fs::read_to_string(&path).ok()?;
        std::fs::rename(&path, path.with_extension("started")).ok()?;
        Some(text)
    }

    /// Its commands in the order of their times.
    fn read(text: &str) -> Vec<(f32, Op)> {
        let mut ops = Vec::new();
        for (n, raw) in text.lines().enumerate() {
            let line = raw.split(';').next().unwrap_or("").trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut it = line.split_whitespace();
            let (Some(t), Some(cmd)) = (it.next().and_then(|t| t.parse::<f32>().ok()), it.next()) else {
                log!("autotest line {}: can't read '{raw}'", n + 1);
                continue;
            };
            let rest: Vec<&str> = it.collect();
            let op = match cmd {
                "launch" => Op::Launch,
                "end" => Op::End,
                "return" => Op::Return,
                "replay" => Op::Replay(rest.first().unwrap_or(&"").to_string(), rest.get(1).and_then(|v| v.parse().ok()).unwrap_or(0.0)),
                "repair" => Op::Repair,
                "release" => Op::Release,
                "stop" => Op::Stop,
                "preset" => Op::Preset(rest.join(" ")),
                "aim" => {
                    let num = |i: usize| rest.get(i).and_then(|v| v.parse::<f32>().ok());
                    Op::Aim(num(0).unwrap_or(10.0) as u8, num(1).unwrap_or(40.0), num(2).unwrap_or(0.5))
                }
                "goto" => {
                    let num = |i: usize| rest.get(i).and_then(|v| v.parse::<f32>().ok());
                    Op::Goto(num(0).unwrap_or(10.0) as u8, num(1).unwrap_or(100.0))
                }
                "goto_lift" => {
                    let num = |i: usize| rest.get(i).and_then(|v| v.parse::<f32>().ok()).unwrap_or(0.0);
                    Op::GotoLift([num(0), num(1), num(2), num(3)])
                }
                "goto_at" => {
                    let num = |i: usize| rest.get(i).and_then(|v| v.parse::<f32>().ok()).unwrap_or(0.0);
                    Op::GotoAt([num(0), num(1), num(2)])
                }
                "aim_at" => {
                    let num = |i: usize| rest.get(i).and_then(|v| v.parse::<f32>().ok());
                    Op::AimAt(
                        [num(0).unwrap_or(0.0), num(1).unwrap_or(0.0), num(2).unwrap_or(0.0)],
                        num(3).unwrap_or(0.5),
                    )
                }
                "gate" => Op::Gate(gate(&rest)),
                "fly" => {
                    let laps = rest.iter().position(|r| *r == "laps").and_then(|i| rest.get(i + 1)).and_then(|v| v.parse().ok());
                    Op::Fly(rest.first() == Some(&"mover"), laps.unwrap_or(0))
                }
                "cruise" => {
                    let num = |i: usize| rest.get(i).and_then(|v| v.parse::<f32>().ok());
                    Op::Cruise(num(0).unwrap_or(60.0), num(1).unwrap_or(25.0), num(2).unwrap_or(1.0).max(1.0) as u32)
                }
                "go" => Op::Go((!rest.is_empty()).then(|| gate(&rest))),
                "move" => {
                    let num = |i: usize| rest.get(i).and_then(|v| v.parse::<f32>().ok());
                    Op::Move([num(0).unwrap_or(0.0), num(1).unwrap_or(0.0), num(2).unwrap_or(0.0)], num(3).unwrap_or(5.0))
                }
                "live" => Op::Live,
                "resume" => Op::Resume,
                "film" => Op::Film(rest.join("-")),
                "face" => Op::Face(rest.first().and_then(|v| v.parse().ok()).unwrap_or(0.0)),
                "face_home" => Op::FaceHome(rest.first().and_then(|v| v.parse().ok()).unwrap_or(3.0)),
                "warp" => Op::Warp(rest.first().and_then(|v| v.parse().ok()).unwrap_or(0)),
                "goto_home" => {
                    let f = |k: usize| rest.get(k).and_then(|v| v.parse::<f32>().ok()).unwrap_or(0.0);
                    Op::GotoHome([f(0), f(1), f(2)])
                }
                "spawn" => {
                    let i = |k: usize| rest.get(k).and_then(|v| v.parse::<i32>().ok()).unwrap_or(-1);
                    let f = |k: usize| rest.get(k).and_then(|v| v.parse::<f32>().ok()).unwrap_or(0.0);
                    Op::Spawn([i(0), i(1), i(2), i(3)], [f(4), f(5)])
                }
                "material_scan" | "hit_scan" => {
                    let num = |i: usize| rest.get(i).and_then(|v| v.parse::<f32>().ok());
                    Op::MaterialScan(num(0).unwrap_or(200.0), num(1).unwrap_or(20.0), num(2).unwrap_or(300.0), cmd == "hit_scan")
                }
                "walk" => {
                    let num = |i: usize| rest.get(i).and_then(|v| v.parse::<f32>().ok()).unwrap_or(0.0);
                    Op::Walk([num(0), num(1)], num(2))
                }
                "place" => {
                    let num = |i: usize| rest.get(i).and_then(|v| v.parse::<f32>().ok()).unwrap_or(0.0);
                    Op::Place([num(0), num(1), num(2)])
                }
                "save_probe" => Op::SaveProbe,
                "press" => Op::Press(
                    rest.first().unwrap_or(&"").to_uppercase(),
                    rest.get(1).and_then(|v| v.parse().ok()).unwrap_or(0.2),
                ),
                "watch_block" => Op::WatchBlock(rest.first().and_then(|v| v.parse().ok()).unwrap_or(3.0)),
                "sink" => Op::Sink(rest.first().and_then(|v| v.parse().ok()).unwrap_or(2.0)),
                "watch_chr_block" => Op::WatchChrBlock(rest.first().and_then(|v| v.parse().ok()).unwrap_or(3.0)),
                "ram" => Op::Ram(rest.first().and_then(|v| v.parse().ok()).unwrap_or(10.0)),
                "lift" => Op::Lift(rest.first().and_then(|v| v.parse().ok()).unwrap_or(30.0)),
                "set" => Op::Set(rest.first().unwrap_or(&"").to_string(), rest.get(1).and_then(|v| v.parse().ok()).unwrap_or(0.0)),
                "follow" => {
                    let num = |i: usize| rest.get(i).and_then(|v| v.parse::<f32>().ok());
                    Op::Follow(Follow { height: num(0).unwrap_or(30.0), pitch: num(1).unwrap_or(0.0), heading: num(2), absolute: false, place: None })
                }
                "altitude" => {
                    let num = |i: usize| rest.get(i).and_then(|v| v.parse::<f32>().ok());
                    Op::Follow(Follow { height: num(0).unwrap_or(100.0), pitch: num(1).unwrap_or(0.0), heading: num(2), absolute: true, place: None })
                }
                "ch" => {
                    let mut c = [-1.0f32; FPV_CHANNEL_COUNT];
                    c[0] = 0.0;
                    c[1] = 0.0;
                    c[3] = 0.0;
                    for (i, v) in rest.iter().take(FPV_CHANNEL_COUNT).enumerate() {
                        c[i] = v.parse().unwrap_or(c[i]);
                    }
                    Op::Channels(c)
                }
                _ => {
                    log!("autotest line {}: unknown command '{cmd}'", n + 1);
                    continue;
                }
            };
            ops.push((t, op));
        }
        ops.sort_by(|a, b| a.0.total_cmp(&b.0));
        ops
    }

    pub fn load(dir: &Path) -> Option<Self> {
        let ops = Self::read(&Self::take(dir, "autotest")?);
        log!("autotest: {} commands loaded from {}", ops.len(), dir.join("autotest.txt").display());
        Some(Self { dir: dir.to_path_buf(), ops, live: None, flown: 0, next: 0, t: 0.0, channels: None, follow: None, gates: Vec::new(), pilot: None, steering: None, integral: 0.0, done_at: None, cleaned: false, held: false, busy: false })
    }

    /// Stops the script's clock (a `warp` waits for the character to be at
    /// the start).
    pub fn hold(&mut self) {
        self.held = true;
    }

    /// Starts the clock again, 1 s before the next line: the wait the plan
    /// left for the warp's loading screen is already over.
    pub fn resume(&mut self) {
        self.held = false;
        if let Some((t, _)) = self.ops.get(self.next) {
            self.t = self.t.max(t - 1.0);
        }
    }

    /// Its commands come from `live.txt`.
    pub fn live(&self) -> bool {
        self.live.is_some()
    }

    /// It flies a path of points.
    pub fn on_path(&self) -> bool {
        self.pilot.is_some()
    }

    /// `live`: new commands instead of those still left of the last ones,
    /// their times from now on.
    fn poll_live(&mut self) {
        let Some((_, next)) = &mut self.live else { return };
        if self.t < *next {
            return;
        }
        // (Laps stop the clock: then as often as it gets here, and what comes
        // ends them.)
        *next = if self.busy { self.t } else { self.t + 0.1 };
        if let Some(text) = Self::take(&self.dir, "live") {
            self.busy = false;
            self.ops = Self::read(&text).into_iter().map(|(t, o)| (self.t + t, o)).collect();
            self.next = 0;
            log!("autotest: live: {} commands", self.ops.len());
        }
    }

    /// The script ran its last line and its cleanup time is over.
    pub fn finished(&self) -> bool {
        self.done_at.is_some_and(|d| self.t > d + 25.0)
    }

    /// Advances the script by `dt`; returns what the flight logic must do.
    pub fn step(&mut self, dt: f32, flying: bool, tel: Telemetry, api: &Api) -> Command {
        if self.held {
            return Command::None;
        }
        if !self.busy {
            self.t += dt;
        }
        self.poll_live();
        let mut out = Command::None;
        while self.next < self.ops.len() && self.ops[self.next].0 <= self.t {
            let (t, op) = self.ops[self.next].clone();
            self.next += 1;
            log!(
                "autotest t={:.2} (script {t:.2}): {op:?}; drone at ({:.2}, {:.2}, {:.2}) {:.1} m/s",
                self.t,
                tel.pos[0],
                tel.pos[1],
                tel.pos[2],
                tel.speed
            );
            match op {
                Op::Launch => out = Command::Launch,
                Op::End => out = Command::End,
                Op::Return => out = Command::Return,
                Op::Replay(what, v) => out = Command::Replay(what, v),
                Op::Repair => out = Command::Repair,
                Op::Preset(p) => out = Command::Preset(p),
                Op::Set(k, v) => out = Command::Set(k, v),
                Op::Lift(m) => out = Command::Lift(m),
                Op::Ram(m) => out = Command::Ram(m),
                Op::Aim(a, h, p) => out = Command::Aim(a, h, p),
                Op::Goto(a, h) => out = Command::Goto(a, h),
                Op::GotoAt(p) => out = Command::GotoAt(p),
                Op::GotoLift(p) => out = Command::GotoLift(p),
                Op::AimAt(p, pitch) => out = Command::AimAt(p, pitch),
                Op::Gate(g) => self.gates.push(g),
                Op::Fly(mover, laps) => out = Command::Fly(std::mem::take(&mut self.gates), mover, laps),
                Op::Cruise(h, v, laps) => out = Command::Cruise(std::mem::take(&mut self.gates), h, v, laps),
                Op::Go(g) => {
                    self.gates.extend(g);
                    out = Command::Go(std::mem::take(&mut self.gates));
                }
                Op::Move(d, v) => out = Command::Move(d, v),
                Op::Live => {
                    let rest = self.ops.split_off(self.next);
                    self.live = Some((rest.into_iter().map(|(at, o)| (at - t, o)).collect(), 0.0));
                }
                Op::Resume => {
                    if let Some((rest, _)) = self.live.take() {
                        self.ops = rest.into_iter().map(|(at, o)| (at + self.t, o)).collect();
                        self.next = 0;
                    }
                }
                Op::Face(h) => self.follow_heading(tel.y, 0.0, h, true),
                Op::Film(name) => log!("autotest: film {}", if name.is_empty() { "-" } else { name.as_str() }),
                Op::FaceHome(h) => out = Command::FaceHome(h),
                Op::Warp(g) => out = Command::Warp(g),
                Op::Spawn(ids, d) => out = Command::Spawn(ids, d),
                Op::GotoHome(d) => out = Command::GotoHome(d),
                Op::MaterialScan(r, step, top, hits) => out = Command::MaterialScan(r, step, top, hits),
                Op::Walk(p, v) => out = Command::Walk(p, v),
                Op::Place(p) => out = Command::Place(p),
                Op::WatchChrBlock(t) => out = Command::WatchChrBlock(t),
                Op::Sink(m) => out = Command::Sink(m),
                Op::WatchBlock(t) => out = Command::WatchBlock(t),
                Op::SaveProbe => out = Command::SaveProbe,
                Op::Channels(c) => {
                    self.channels = Some(c);
                    self.pilot = None;
                    self.follow = None;
                }
                Op::Follow(f) => {
                    self.follow = Some(f);
                    self.pilot = None;
                    self.channels = None;
                }
                Op::Release => {
                    self.pilot = None;
                    self.channels = None;
                    self.follow = None;
                    unsafe { (api.fpv_input_clear_channels)() };
                }
                Op::Stop => {
                    self.next = self.ops.len();
                }
                Op::Press(key, hold) => log!("autotest: press {key} {hold:.2}"),
            }
            if !matches!(out, Command::None) {
                break;
            }
        }
        if let Some(s) = self.steering.as_mut().filter(|_| flying) {
            let s = s.sticks(&tel.drone, dt);
            let c = [s[0], s[1], s[2], s[3], 1.0, -1.0, -1.0, -1.0, -1.0, -1.0f32];
            unsafe { (api.fpv_input_set_channels)(c.as_ptr(), c.len().min(FPV_CHANNEL_COUNT) as u32) };
        } else if self.pilot.is_some() {
            self.acrobat(dt, flying, &tel, api);
        } else if let Some(f) = self.follow {
            // Height hold: hover is about -0.56 for a 5" in angle mode; the
            // integral finds the rest (tilt, other quads).
            let err = if f.absolute {
                (f.height - tel.y).clamp(-15.0, 15.0)
            } else {
                match tel.agl {
                    Some(h) => (f.height - h).clamp(-15.0, 15.0),
                    // no ground found: hold the height (the vertical speed damps it)
                    None => 0.0,
                }
            };
            self.integral = (self.integral + err * dt).clamp(-20.0, 20.0);
            let mut thr = (-0.5 + 0.06 * err - 0.10 * tel.vy + 0.015 * self.integral).clamp(-0.95, 0.9);
            // Take off gently and level: full throttle from the ground, or
            // tilting while still near it, trips Betaflight's runaway
            // takeoff protection on a slope.
            let low = tel.agl.is_some_and(|h| h < 8.0);
            if low {
                thr = thr.min(-0.15);
            }
            let yaw = match f.heading {
                Some(h) => {
                    let d = ((h - tel.heading + 540.0) % 360.0) - 180.0;
                    (d / 60.0).clamp(-0.6, 0.6)
                }
                None => 0.0,
            };
            let mut c = [-1.0f32; FPV_CHANNEL_COUNT];
            c[0] = 0.0;
            c[1] = if low { 0.0 } else { f.pitch };
            c[2] = thr;
            c[3] = yaw;
            if let Some([x, z]) = f.place {
                // It leans against its speed and towards the place.
                let (s, co) = tel.heading.to_radians().sin_cos();
                let (dx, dz, v) = (x - tel.pos[0], z - tel.pos[2], tel.drone.vel);
                let lean = |x: f32, z: f32| (0.06 * (dx * x + dz * z) - 0.12 * (v.x * x + v.z * z)).clamp(-0.6, 0.6);
                c[0] = lean(co, -s);
                c[1] = lean(s, co);
            }
            c[4] = 1.0; // arm
            c[5] = 1.0; // angle mode
            unsafe { (api.fpv_input_set_channels)(c.as_ptr(), FPV_CHANNEL_COUNT as u32) };
        } else if let Some(c) = &self.channels {
            unsafe { (api.fpv_input_set_channels)(c.as_ptr(), FPV_CHANNEL_COUNT as u32) };
        }
        if self.next >= self.ops.len() && self.done_at.is_none() && self.live.is_none() {
            self.done_at = Some(self.t);
            self.pilot = None;
            self.steering = None;
            self.channels = None;
            self.follow = None;
            unsafe { (api.fpv_input_clear_channels)() };
            log!("autotest: script finished at t={:.2}", self.t);
        }
        if let Some(d) = self.done_at {
            if flying && !self.cleaned && self.t > d + 20.0 {
                self.cleaned = true;
                log!("autotest: cleanup timeout, ending the flight the script left");
                return Command::ForceEnd;
            }
        }
        out
    }

    /// One frame of `fly`; at its end the drone holds its height there.
    fn acrobat(&mut self, dt: f32, flying: bool, tel: &Telemetry, api: &Api) {
        let Some((p, from, log_next)) = &mut self.pilot else { return };
        if !flying {
            self.pilot = None;
            return;
        }
        let hits = tel.impacts - *from.get_or_insert(tel.impacts);
        p.carrier = tel.mover;
        let (s, angle) = p.sticks(&tel.drone, dt);
        if p.t >= *log_next {
            *log_next = p.t + 0.5;
            log!("autotest: fly {:.1} s: at {:.1?}, {:.1} m/s, {:.2} m off the path", p.t, tel.drone.pos, tel.speed, p.off);
        }
        if p.done() {
            log!("autotest: fly: done: {:.0} m in {:.1} s, at most {:.2} m off the path and {:.0} m/s fast, {hits} hits, {:.1} m from its end", p.length(), p.t, p.worst, p.fastest, p.gap.length());
            self.flown += 1;
            self.follow_heading(tel.y, 0.0, tel.heading, true);
            // After a slow path (indoors) it stays where that ended.
            if let Some(f) = self.follow.as_mut().filter(|_| tel.speed < 12.0) {
                f.place = Some([tel.pos[0], tel.pos[2]]);
            }
            return;
        }
        let c = [s[0], s[1], s[2], s[3], 1.0, if angle { 1.0 } else { -1.0 }, -1.0, -1.0, -1.0, -1.0f32];
        unsafe { (api.fpv_input_set_channels)(c.as_ptr(), c.len().min(FPV_CHANNEL_COUNT) as u32) };
    }
}
