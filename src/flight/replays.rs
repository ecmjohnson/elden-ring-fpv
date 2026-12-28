//! A replay in a flight (F8 > Replay; `crate::replay`): the recording's
//! frames take the drone's place. The character is carried with the replayed
//! drone, so that the land around it loads; the real drone stays where it is,
//! its simulation paused, and flies on once the replay is over and the land
//! around it is there again. Meanwhile the game's enemies hold still.

use std::sync::atomic::Ordering;

use glam::Vec3;

use eldenring::cs::BlockId;

use super::{CAM_JUMP, Flight, Mod, UP, dbg_flags, pilot_config, set_action_label};
use crate::fpv::{self, Api};
use crate::replay::{self, Around, Place, Wait};
use crate::shared::{FREE_CAMERA, REPLAY};
use crate::{game, legacy, log, log_every, maps, world};

/// A replay, and then the way back to the drone.
pub(super) struct Playback {
    /// The replay plays (or is paused); false: it is over, and the drone
    /// waits for the world around it.
    pub playing: bool,
    wait: Option<Wait>,
    /// The mod paused the replay, while it waits.
    held: bool,
    /// The replayed drone a frame ago (libfpv's coordinates, the flight's),
    /// and what was around it; None: not known yet, right after a jump.
    last: Vec3,
    then: Option<Around>,
    /// From the recording's coordinates to the flight's.
    pub shift: Vec3,
    before: Before,
}

/// The flight as the replay found it.
struct Before {
    at: Vec3,
    around: Around,
    last_ground: Vec3,
    who: Who,
    /// The player had the simulation paused.
    paused: bool,
    /// The game's enemies: (no attack, no move).
    still: Option<(bool, bool)>,
}

/// Where the character was.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Who {
    /// With the drone, standing in for it.
    AtTheDrone,
    /// Itself at the launch spot, the goggles on.
    AtHome,
    /// The player's (the pilot view), or on its way there.
    ThePlayers,
}

impl Playback {
    /// The world around the drone isn't there yet.
    pub fn loading(&self) -> bool {
        self.wait.is_some_and(|w| w.loading())
    }
}

impl Before {
    /// The simulation and the game's enemies as they were.
    fn put_back(&self, api: &Api) {
        unsafe { (api.fpv_set_paused)(self.paused as i32) };
        if let (Some(d), Some(was)) = (dbg_flags(), self.still) {
            (d.all_no_attack, d.all_no_move) = was;
        }
        REPLAY.store(false, Ordering::Relaxed);
        FREE_CAMERA.store(false, Ordering::Relaxed);
    }
}

/// What the game has around the drone now.
fn around(f: &Flight) -> Around {
    let floor = game::main_player().map_or(BlockId(-1), |p| maps::hit_block(maps::current_hit(p)));
    Around { floor, agl: f.agl }
}

impl Flight {
    /// The frames are a replay's.
    pub(super) fn replaying(&self) -> bool {
        self.playback.as_ref().is_some_and(|p| p.playing)
    }

    /// Where this flight is in the game. None: its map wasn't known.
    pub(super) fn place(&self) -> Option<Place> {
        let (map, local) = self.block0?;
        Some(Place::new(map, local, self.global_of(Vec3::ZERO).map(|at| (self.world(), at))))
    }

    /// The drone is somewhere else at once: what was under way for the place
    /// it was at is over.
    fn elsewhere(&mut self) {
        self.entry = None;
        self.touch_left = 0;
        self.touch_last = None;
        self.ground = None;
        self.carrier = None;
        self.no_ground = 0;
    }
}

impl Mod {
    /// Before a tick: where the flight is, for its recording.
    pub(super) fn record_place(&self, api: &Api) {
        let Some(f) = self.flight.as_ref().filter(|f| f.playback.is_none()) else { return };
        if let Some(p) = f.place() {
            replay::record(api, &p.at(world::to_fpv(f.drone_havok), around(f)));
        }
    }

    /// After a tick: a replay's frame is moved to where it was in the game; a
    /// replay that began or ended is noticed. False: nothing to do with this
    /// frame.
    pub(super) fn replay_tick(&mut self, api: &Api) -> bool {
        if self.frame.flags & fpv::FPV_DRONE_REPLAY == 0 {
            self.ghost(api);
            if self.flight.as_ref().is_some_and(|f| f.replaying()) {
                self.replay_over();
            }
            return true;
        }
        let Some(f) = &self.flight else { return false };
        let then = replay::recorded(api);
        let shift = match (&then, f.place()) {
            _ if f.returning.is_some() => Err("No replay on the way back".to_string()),
            (Some(then), Some(now)) => match then.to(&now).filter(|_| self.reaches(now.map(), then.map())) {
                Some(by) => Ok(by),
                None => {
                    log!("replay: flown in {}, which a flight from {} can't reach", maps::name(then.map()), maps::name(now.map()));
                    Err(format!("Not shown here. Flown in:\n{}", replay::level(then.map())))
                }
            },
            // Recorded before the mod noted it, or a launch on no known map:
            // right if the game started at the same place.
            _ => Ok(Vec3::ZERO),
        };
        let shift = match shift {
            Ok(by) => by,
            Err(why) => {
                log!("replay: not shown: {}", why.replace('\n', " "));
                self.replay_note = Some((why, log::elapsed() + NOTE_SECS));
                unsafe { (api.fpv_replay_stop)() };
                return false;
            }
        };
        replay::shift_frame(&mut self.frame, shift);
        let at = Vec3::from_array(self.frame.position);
        if !f.replaying() {
            self.replay_start(api, shift);
            if then.is_none() {
                log!("replay: the recording doesn't say where it was flown; shown at its own coordinates");
            }
        }
        let now = log::elapsed();
        let Some(p) = self.flight.as_mut().and_then(|f| f.playback.as_mut()) else { return false };
        p.shift = shift;
        p.then = then.map_or(Some(Around::UNKNOWN), |t| t.around(at - shift));
        let jump = (at - p.last).length();
        p.last = at;
        if jump > replay::JUMP {
            p.wait = Some(Wait::new(now, jump > CAM_JUMP));
            // (Another recording begins to play: no word from the player that
            // it shall go on.)
            p.held &= replay::state(api).0;
            log!("replay: the drone is {jump:.0} m from where it was a frame ago, at {at:.1?}");
        }
        true
    }

    /// Whether the character, carried from a flight launched in `from`, gets
    /// into `to`: the same map, or both reached from the overworld (a dungeon
    /// with doors into it, `legacy.rs`). The others the game only enters by
    /// warps and lifts of its own, out of them too.
    fn reaches(&self, from: BlockId, to: BlockId) -> bool {
        let open = |m: BlockId| maps::is_world(m.area()) || self.doors.list.iter().any(|d| d.leads_to(m));
        let open = |m: BlockId| open(m) || legacy::inner(m).is_some_and(|i| open(i.parent));
        from.0 == to.0 || open(from) && open(to)
    }

    /// The first frame of a replay: the flight is held as it is, and the
    /// character leaves for the replayed drone.
    fn replay_start(&mut self, api: &Api, shift: Vec3) {
        let Some(f) = &mut self.flight else { return };
        let last = world::to_fpv(f.drone_havok);
        let before = match f.playback.take() {
            // Another replay, before the drone had its surroundings back.
            Some(p) => p.before,
            None => {
                // The simulation is libfpv's to pause while the replay plays.
                // This holds it past the end, until the world is back.
                let paused = unsafe { (api.fpv_is_paused)() } != 0;
                unsafe { (api.fpv_set_paused)(1) };
                let still = dbg_flags().map(|d| {
                    let was = (d.all_no_attack, d.all_no_move);
                    (d.all_no_attack, d.all_no_move) = (true, true);
                    was
                });
                let who = match f.pilot {
                    None => Who::AtTheDrone,
                    Some(p) if p.goggles => Who::AtHome,
                    Some(_) => Who::ThePlayers,
                };
                Before { at: last, around: around(f), last_ground: f.last_ground, who, paused, still }
            }
        };
        let (_, _, secs) = replay::state(api);
        log!("replay: {secs:.1} s of a flight, moved by {shift:.1?}; the drone waits at {:.1?} (the character was {:?})", before.at, before.who);
        f.playback = Some(Playback {
            playing: true,
            wait: None,
            held: false,
            last,
            then: None,
            shift,
            before,
        });
        f.elsewhere();
        REPLAY.store(true, Ordering::Relaxed);
        // The goggles on, from the pilot view too (a replay is started from
        // the overlay whatever the game shows).
        if f.pilot_view() {
            self.back_to_the_drone(api);
        } else if f.pilot.is_some_and(|p| !p.goggles) {
            self.stand_in_start(0.0, "a replay");
        }
        set_action_label(api, true);
    }

    /// The first live frame after a replay: the drone where it was, its
    /// simulation still paused.
    fn replay_over(&mut self) {
        let at = Vec3::from_array(self.frame.position);
        let Some(f) = &mut self.flight else { return };
        let Some(p) = &mut f.playback else { return };
        let far = (at - p.last).length();
        p.playing = false;
        p.held = false;
        p.wait = (far > replay::JUMP).then(|| Wait::new(log::elapsed(), far > CAM_JUMP));
        #[cfg(feature = "debug-tools")]
        std::mem::take(&mut self.dbg.replay_seen).report();
        log!("replay: over; back to the drone at {at:.1?}, {far:.0} m away ({:.2} m from where it was)", (at - p.before.at).length());
        f.last_ground = p.before.last_ground;
        f.elsewhere();
        f.teleported(at);
        FREE_CAMERA.store(false, Ordering::Relaxed);
    }

    /// Once the ground under the drone is known: a replay waits after a jump
    /// until the world around it is the recording's, and the drone after a
    /// replay until its own is back.
    pub(super) fn replay_wait(&mut self, api: &Api) {
        let Some(f) = &mut self.flight else { return };
        let here = around(f);
        let away = f.pilot.is_some_and(|p| !p.goggles);
        let now = log::elapsed();
        let Some(p) = &mut f.playback else { return };
        if !p.playing {
            let done = match &mut p.wait {
                Some(w) => {
                    log_every!(1.0, "replay: the drone waits for its surroundings ({:.1} s): {here}; before: {}", w.waited(now), p.before.around);
                    // (In the pilot view nothing loads them; the drone is
                    // caught over ground that isn't there.)
                    w.step(&here, &p.before.around, now) || away
                }
                None => true,
            };
            if done {
                self.replay_done(api);
            }
            return;
        }
        // (A frame or two after a jump the recording knows what was there.)
        let Some(then) = p.then else { return };
        let (paused, at, _) = replay::state(api);
        #[cfg(feature = "debug-tools")]
        if p.wait.is_none() && !paused && !away {
            self.dbg.replay_seen.frame(&here, &then);
        }
        let Some(w) = &mut p.wait else { return };
        if p.held && !paused {
            log!("replay: the player lets it go on after {:.1} s", w.waited(now));
            (p.wait, p.held) = (None, false);
        } else if w.step(&here, &then, now) || away {
            log!(
                "replay: from {at:.1} s, the world there {} after {:.1} s ({here}; then {then})",
                if w.found { "loaded" } else { "not as it was" },
                w.waited(now)
            );
            if std::mem::take(&mut p.held) {
                unsafe { (api.fpv_replay_set_paused)(0) };
            }
            p.wait = None;
        } else if !paused {
            p.held = true;
            unsafe { (api.fpv_replay_set_paused)(1) };
        }
    }

    /// The drone flies on, and the character goes back to where it was.
    fn replay_done(&mut self, api: &Api) {
        let Some(f) = &mut self.flight else { return };
        let Some(p) = f.playback.take() else { return };
        let (waited, found) = p.wait.map_or((0.0, true), |w| (w.waited(log::elapsed()), w.found));
        p.before.put_back(api);
        log!("replay: the flight goes on after {waited:.1} s{}", if found { "" } else { " (the ground there is another)" });
        // (F in the replay took the character home: it stays there.)
        if f.standing_in() {
            let d = (Vec3::from_array(self.frame.position) - f.home).length();
            match p.before.who {
                Who::AtTheDrone => {}
                Who::AtHome => self.stand_in_end(d, &pilot_config(api)),
                Who::ThePlayers => self.request_pilot_view(),
            }
        }
        set_action_label(api, true);
    }

    /// F9 or Y in a replay (`key`): it stops, and the flight goes on.
    pub(super) fn replay_stop(&self, api: &Api, key: &str) {
        if self.flight.as_ref().is_some_and(|f| f.replaying()) {
            log!("{key}: the replay stops");
            unsafe { (api.fpv_replay_stop)() };
        } else {
            log!("{key}: not yet: the drone waits for its surroundings after the replay");
        }
    }

    /// The flight ends in a replay, or before the drone had its surroundings
    /// back.
    pub(super) fn replay_dropped(&mut self, api: &Api) {
        if let Some(p) = self.flight.as_mut().and_then(|f| f.playback.take()) {
            log!("replay: the flight ends with it");
            p.before.put_back(api);
        }
    }

    /// The recorded drone that flies along (F8 > Replay, "Fly with it"), moved
    /// to where it was in the game. Flown where this flight can't be: no
    /// ghost.
    fn ghost(&mut self, api: &Api) {
        if self.frame.ghost.active == 0 {
            return;
        }
        let here = self.flight.as_ref().and_then(|f| f.place());
        let by = match (replay::recorded(api), here) {
            (Some(then), Some(now)) => then.to(&now),
            _ => Some(Vec3::ZERO),
        };
        match by {
            Some(by) => self.frame.ghost.position = (Vec3::from_array(self.frame.ghost.position) + by).to_array(),
            None => {
                log_every!(10.0, "replay: the ghost isn't shown: flown in another world");
                self.frame.ghost.active = 0;
            }
        }
    }

    /// What the goggles say of a replay: that it waits for the world, or why
    /// it isn't shown.
    pub(super) fn replay_notes(&mut self) {
        let playback = self.flight.as_ref().and_then(|f| f.playback.as_ref());
        self.replay_note.take_if(|(_, until)| log::elapsed() > *until);
        let text = match (&self.replay_note, playback) {
            (Some((why, _)), _) => why,
            (None, Some(p)) if p.loading() => "Loading",
            _ => return,
        };
        let text = text.to_string();
        replay::note(&mut self.frame, &text);
    }
}

/// How long the goggles say why a replay isn't shown.
const NOTE_SECS: f64 = 8.0;

/// The pilot's eyes in the LOS view of a replay: where they were in the
/// flight. (libfpv's own LOS camera is the pilot's head over the position the
/// mod gives, which is the eyes already.)
pub(super) fn recorded_eye(frame: &fpv::fpv_frame) -> Vec3 {
    Vec3::from_array(frame.los_camera.position) - UP * super::PILOT_EYE
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flight::tests::{InGame, in_game, player};
    use crate::flight::{HOST_FORWARD, PILOT_EYE, STAND_IN_DISTANCE, STAND_IN_RETURN};
    use crate::shared::{self, REQ_END_FLIGHT, REQ_NEXT_VIEW, REQ_PILOT_VIEW, REQ_TOGGLE_FLIGHT};
    use crate::testing::{blasts, damage, drone, floor, frame_at, listeners, pushes, replay as fake, set_pilot};

    /// The overworld point of the fake game's Havok origin at the launch
    /// (`in_game`: the middle of a corner of m60_42_36).
    const HERE: Vec3 = Vec3::new(42.0 * 256.0 + 128.0, 0.0, 36.0 * 256.0 + 128.0);

    fn tile() -> BlockId {
        BlockId::from_parts(60, 42, 36, 0)
    }

    /// A place whose libfpv origin is `off` from the present flight's, the
    /// ground `agl` under the drone. From another tile, so that it goes by
    /// the overworld.
    fn place(off: Vec3, agl: f32) -> Place {
        let map = BlockId::from_parts(60, 45, 36, 0);
        Place::new(map, Vec3::ZERO, Some((60, HERE + off))).at(Vec3::ZERO, Around { floor: tile(), agl: Some(agl) })
    }

    /// Plays a recording: its drone at `at` (its own coordinates).
    fn play(at: Vec3, place: Option<Place>) {
        fake(|r| {
            r.frame = Some(frame_at(at));
            r.place = place.map(|p| {
                let around = p.around(Vec3::ZERO).unwrap();
                p.at(at, around)
            });
            r.paused = false;
        });
    }

    fn stop() {
        fake(|r| r.frame = None);
    }

    /// The drone up in the air, moving nowhere.
    fn hovering(test: &str) -> InGame {
        let mut s = InGame::launched(test);
        s.fly(Vec3::Y * 5.0, 1.0);
        s
    }

    fn playback(s: &InGame) -> Option<&Playback> {
        s.m.flight.as_ref().and_then(|f| f.playback.as_ref())
    }

    fn camera(s: &InGame) -> Vec3 {
        s.m.flight.as_ref().unwrap().cam.expect("a camera").pos
    }

    #[test]
    fn a_replay_in_a_game_without_its_enemies_switches_plays_too() {
        let mut s = hovering("replay-no-switches");
        s.game.without::<eldenring::cs::WorldChrManDbgFlags>();
        play(Vec3::new(4.0, 5.0, 0.0), None);
        s.frames(5);
        assert!(s.m.flight.as_ref().unwrap().replaying() && fake(|r| r.sim_paused));
        stop();
        s.frames(60);
        assert!(playback(&s).is_none() && !fake(|r| r.sim_paused) && !REPLAY.load(Ordering::Relaxed), "{:#?}", s.log);
    }

    #[test]
    fn without_a_flight_or_a_replay_there_is_nothing_to_do() {
        let mut s = in_game("replay-nothing");
        let api = s.m.api.unwrap();
        let all = |m: &mut Mod| {
            m.replay_over();
            m.replay_wait(api);
            m.replay_done(api);
        };
        all(&mut s.m);
        s.m.replay_start(api, Vec3::ZERO);
        // libfpv tells of a replay, and no flight is there to show it.
        s.m.frame.flags |= fpv::FPV_DRONE_REPLAY;
        assert!(!s.m.replay_tick(api) && s.m.flight.is_none());
        // A flight without a replay goes on as it was.
        s.f9();
        s.frames(5);
        let at = s.drone_at();
        all(&mut s.m);
        assert!(playback(&s).is_none() && s.drone_at() == at && !REPLAY.load(Ordering::Relaxed));
        assert!(!crate::log::take_lines().iter().any(|l| l.starts_with("replay:")));
    }

    #[test]
    fn a_replay_elsewhere_takes_the_character_there_and_back_and_the_drone_waits() {
        let mut s = hovering("replay-far");
        let live = s.drone_at();
        // Flown 2 km east, in the coordinates of another start of the game.
        let off = Vec3::new(2000.0, 0.0, 100.0);
        s.world(&[]);
        play(Vec3::new(7.0, 6.0, 0.0), Some(place(off, 6.0)));
        s.frames(3);
        let there = off + Vec3::new(7.0, 6.0, 0.0);
        assert!(camera(&s).abs_diff_eq(there, 0.01), "{:?} is not {there:?}", camera(&s));
        assert!((s.feet() - there).length() < 5.0, "the character goes along: {:?}", s.feet());
        assert!(fake(|r| r.paused && r.sim_paused), "waits for the land there, the drone held");
        assert!(playback(&s).unwrap().loading());
        let d = dbg_flags().unwrap();
        assert!(d.all_no_attack && d.all_no_move);
        // The land comes: after a moment it plays.
        s.world(&[floor(0.0)]);
        s.frames(150);
        assert!(s.saw("the world there loaded") && !fake(|r| r.paused), "{:#?}", s.log);
        fake(|r| r.frame.as_mut().unwrap().velocity = [10.0, 0.0, 0.0]);
        s.frames(60);
        assert!((camera(&s).x - there.x - 10.0).abs() < 0.5, "{:?}", camera(&s));
        // Over: the drone where it was, held until its own land is back.
        s.world(&[]);
        stop();
        s.frames(30);
        assert!(!s.m.flight.as_ref().unwrap().replaying() && fake(|r| r.sim_paused));
        assert!(camera(&s).abs_diff_eq(live, 0.01), "{:?} is not {live:?}", camera(&s));
        s.world(&[floor(0.0)]);
        s.frames(150);
        assert!(playback(&s).is_none() && !fake(|r| r.sim_paused), "{:#?}", s.log);
        assert!(s.saw("the flight goes on") && s.drone_at().abs_diff_eq(live, 1e-3));
        let d = dbg_flags().unwrap();
        assert!(!d.all_no_attack && !d.all_no_move);
        assert!(s.flying() && !REPLAY.load(Ordering::Relaxed));
    }

    #[test]
    fn a_replay_nearby_plays_at_once_and_nothing_happens_to_the_drone() {
        let mut s = hovering("replay-near");
        let live = s.drone_at();
        let flown = s.m.flight.as_ref().unwrap().distance;
        (pushes(), damage(), blasts());
        play(live + Vec3::X * 3.0, Some(place(Vec3::ZERO, live.y)));
        fake(|r| {
            let f = r.frame.as_mut().unwrap();
            // Hard hits of the recording, through the floor.
            f.velocity = [0.0, -30.0, 0.0];
            f.impact_count = 3;
            f.impacts[0].speed = 40.0;
        });
        s.frames(40);
        assert!(!fake(|r| r.paused) && !s.saw("a frame ago"), "{:#?}", s.log);
        assert!(!s.saw("tunnel guard") && !s.saw("impact 40"));
        crate::testing::press(crate::flight::CONTROL_REPAIR);
        s.frame();
        assert!(!s.saw("repair:"), "R is the live drone's");
        stop();
        s.frames(3);
        assert!(s.saw("the flight goes on after 0.0 s") && playback(&s).is_none(), "{:#?}", s.log);
        assert_eq!((pushes().len(), damage().len(), blasts().len()), (0, 0, 0));
        assert_eq!(s.m.flight.as_ref().unwrap().distance, flown);
        assert!(s.drone_at().abs_diff_eq(live, 1e-3) && !s.saw("tunnel guard"));
    }

    #[test]
    fn f9_and_y_stop_a_replay_and_the_flight_goes_on() {
        let mut s = hovering("replay-keys");
        let live = s.drone_at();
        for (key, n) in [(&REQ_TOGGLE_FLIGHT, 1), (&REQ_END_FLIGHT, 2)] {
            play(live, Some(place(Vec3::ZERO, live.y)));
            s.frames(5);
            key.store(true, Ordering::Relaxed);
            s.frames(5);
            assert_eq!(fake(|r| r.stops), n);
            assert!(s.flying() && playback(&s).is_none());
        }
        // While the drone waits for its land they do nothing yet.
        play(live + Vec3::X * 500.0, Some(place(Vec3::ZERO, live.y)));
        s.frames(5);
        s.world(&[]);
        stop();
        s.frames(5);
        for key in [&REQ_TOGGLE_FLIGHT, &REQ_END_FLIGHT, &REQ_PILOT_VIEW, &REQ_NEXT_VIEW] {
            key.store(true, Ordering::Relaxed);
            s.frame();
        }
        assert!(s.saw("Y: not yet") && s.saw("F9: not yet") && fake(|r| r.stops) == 2);
        assert!(s.flying() && s.m.view == 0 && s.m.flight.as_ref().unwrap().pilot.is_none());
    }

    #[test]
    fn a_flight_this_one_cant_reach_isnt_shown_and_the_goggles_say_why() {
        let mut s = hovering("replay-refused");
        let shadow = BlockId::from_parts(61, 45, 40, 0);
        let farum = BlockId::from_parts(13, 0, 0, 0);
        let said = |s: &InGame, what: &str| String::from_utf8_lossy(&s.m.frame.osd).contains(what);
        for (map, world, name) in [(shadow, 61, "REALM OF SHADOW"), (farum, 60, "CRUMBLING FARUM AZULA")] {
            play(Vec3::ZERO, Some(Place::new(map, Vec3::ZERO, Some((world, HERE)))));
            s.frames(3);
            assert!(fake(|r| r.frame.is_none()) && playback(&s).is_none() && s.flying());
            assert!(said(&s, "NOT SHOWN HERE. FLOWN IN:") && said(&s, name), "{name}");
        }
        assert_eq!(fake(|r| (r.stops, r.sim_paused)), (2, false));
        s.frames(10 * 60);
        assert!(!said(&s, "FLOWN IN:"));
        // One it reaches, then the other without a stop between: back.
        play(s.drone_at(), Some(place(Vec3::ZERO, 5.0)));
        s.frames(5);
        assert!(playback(&s).is_some());
        fake(|r| r.place = Some(Place::new(farum, Vec3::ZERO, None)));
        s.frames(5);
        assert!(playback(&s).is_none() && !fake(|r| r.sim_paused));
    }

    #[test]
    fn dungeons_with_doors_are_reached_and_the_places_the_game_warps_to_only_from_themselves() {
        let s = in_game("replay-reach");
        let m = |a, b| BlockId::from_parts(a, b, 0, 0);
        assert!(s.m.reaches(tile(), m(10, 0)) && s.m.reaches(m(14, 0), tile()));
        assert!(s.m.reaches(m(10, 0), m(21, 1)), "the storehouse, through the keep around it");
        assert!(!s.m.reaches(tile(), m(13, 0)) && !s.m.reaches(m(31, 3), tile()));
        assert!(s.m.reaches(m(13, 0), m(13, 0)));
    }

    #[test]
    fn no_replay_on_the_way_back_to_the_launch_spot() {
        let mut s = hovering("replay-returning");
        s.world(&[]);
        REQ_END_FLIGHT.store(true, Ordering::Relaxed);
        s.frames(2);
        assert!(s.m.flight.as_ref().unwrap().returning.is_some());
        play(Vec3::ZERO, Some(place(Vec3::ZERO, 5.0)));
        s.frames(3);
        assert!(fake(|r| r.frame.is_none()) && playback(&s).is_none());
        assert!(s.saw("replay: not shown: No replay on the way back"));
    }

    /// The character stays itself at the launch spot near the drone.
    fn at_home(test: &str) -> InGame {
        let mut s = in_game(test);
        set_pilot(fpv::FPV_PILOT_STAND_IN, STAND_IN_DISTANCE, STAND_IN_RETURN);
        s.f9();
        s.frames(5);
        assert!(s.m.flight.as_ref().unwrap().goggles_home());
        s
    }

    #[test]
    fn a_character_at_the_launch_spot_goes_along_with_the_replay_and_is_back_there_after() {
        let mut s = at_home("replay-from-home");
        let home = s.feet();
        play(Vec3::new(50.0, 8.0, 0.0), Some(place(Vec3::ZERO, 8.0)));
        s.frames(60);
        assert!(s.saw("started (a replay)") && (s.feet().x - 50.0).abs() < 1.0, "{:?}", s.feet());
        stop();
        s.frames(120);
        let f = s.m.flight.as_ref().unwrap();
        assert!(f.goggles_home() && f.pilot_on(), "{:#?}", s.log);
        assert!((s.feet() - home).length() < 0.2);
    }

    #[test]
    fn a_replay_from_the_pilot_view_shows_the_drones_view_and_goes_back_to_it() {
        let mut s = hovering("replay-from-pilot-view");
        REQ_PILOT_VIEW.store(true, Ordering::Relaxed);
        s.frames(120);
        assert!(s.m.flight.as_ref().unwrap().pilot_view());
        // The character walked off a little.
        crate::game::physics(&player().chr_ins).unwrap().position = crate::game::to_hv(Vec3::new(4.0, 0.0, 1.0));
        s.frames(2);
        play(Vec3::new(60.0, 8.0, 0.0), Some(place(Vec3::ZERO, 8.0)));
        s.frames(60);
        assert!(!s.m.flight.as_ref().unwrap().pilot_view() && (s.feet().x - 60.0).abs() < 1.0);
        assert!((camera(&s).x - 60.0).abs() < 0.1);
        stop();
        s.frames(200);
        assert!(s.m.flight.as_ref().unwrap().pilot_view(), "{:#?}", s.log);
        assert!(s.feet().abs_diff_eq(Vec3::new(4.0, 0.0, 1.0), 0.3), "{:?}", s.feet());
        // And one started while F takes the character home.
        s.m.back_to_the_drone(s.m.api.unwrap());
        s.world(&[]);
        REQ_PILOT_VIEW.store(true, Ordering::Relaxed);
        s.frames(3);
        assert!(s.m.flight.as_ref().unwrap().pilot.is_some_and(|p| !p.on));
        play(Vec3::new(60.0, 8.0, 0.0), Some(place(Vec3::ZERO, 8.0)));
        s.frames(3);
        assert!(s.m.flight.as_ref().unwrap().standing_in());
        assert_eq!(playback(&s).unwrap().before.who, Who::ThePlayers);
    }

    #[test]
    fn f_in_a_replay_shows_the_recorded_drone_from_the_players_camera() {
        let mut s = hovering("replay-f");
        play(Vec3::new(60.0, 8.0, 0.0), Some(place(Vec3::ZERO, 8.0)));
        s.frames(60);
        REQ_PILOT_VIEW.store(true, Ordering::Relaxed);
        s.frames(120);
        let f = s.m.flight.as_ref().unwrap();
        assert!(f.pilot_view() && f.replaying(), "{:#?}", s.log);
        let scene = shared::with(|s| (s.view, s.scene3d)).unwrap();
        assert_eq!((scene.0, scene.1.unwrap().pos), (3, [60.0, 8.0, 0.0]));
        // A seek with the character at home: nothing there to wait for.
        fake(|r| r.frame.as_mut().unwrap().position = [900.0, 8.0, 0.0]);
        s.frames(5);
        assert!(!fake(|r| r.paused));
        // It ends: the character stays the player's.
        stop();
        s.frames(20);
        let f = s.m.flight.as_ref().unwrap();
        assert!(f.pilot_view() && f.playback.is_none() && !fake(|r| r.sim_paused));
    }

    #[test]
    fn the_free_camera_shows_the_drone_with_a_clean_picture_from_any_view() {
        let mut s = hovering("replay-free");
        play(Vec3::new(3.0, 5.0, 0.0), Some(place(Vec3::ZERO, 5.0)));
        fake(|r| {
            let f = r.frame.as_mut().unwrap();
            f.camera_kind = fpv::FPV_CAMERA_FREE;
            let c = &mut f.camera;
            (c.position, c.right, c.up, c.forward) = ([3.0, 6.0, -4.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0], HOST_FORWARD.to_array());
            c.fov_y_degrees = 75.0;
        });
        for _ in 0..2 {
            s.frames(2);
            listeners();
            s.frame();
            assert!(FREE_CAMERA.load(Ordering::Relaxed) && camera(&s).abs_diff_eq(Vec3::new(3.0, 6.0, -4.0), 1e-3));
            let (view, lens, model) = shared::with(|s| (s.view, s.lens, s.scene3d.unwrap().model)).unwrap();
            assert_eq!((view, lens, model), (1, false, true));
            assert!(listeners().is_empty(), "libfpv hears it from the camera itself");
            REQ_NEXT_VIEW.store(true, Ordering::Relaxed);
        }
        stop();
        s.frames(3);
        assert!(!FREE_CAMERA.load(Ordering::Relaxed));
    }

    #[test]
    fn the_line_of_sight_and_the_ear_are_where_the_flight_was() {
        let mut s = hovering("replay-los");
        let off = Vec3::new(10.0, 0.0, 0.0);
        play(Vec3::new(5.0, 5.0, 5.0), Some(place(off, 5.0)));
        // The pilot's eyes 1.6 m up at (-5, 0, 0) of the recording; libfpv's
        // LOS camera is a head's height over what it was given.
        fake(|r| r.frame.as_mut().unwrap().los_camera.position = [-5.0, 2.0 * PILOT_EYE, 0.0]);
        s.m.set_view(2);
        s.frames(3);
        assert!(camera(&s).abs_diff_eq(Vec3::new(5.0, PILOT_EYE, 0.0), 1e-3), "{:?}", camera(&s));
        let (at, _) = listeners().pop().unwrap().unwrap();
        assert!(Vec3::from_array(at).abs_diff_eq(Vec3::new(-5.0, PILOT_EYE, 0.0), 1e-3), "the recording's coordinates: {at:?}");
        // In FPV: the character's head where it is now.
        s.m.set_view(0);
        s.frames(2);
        let (at, _) = listeners().pop().unwrap().unwrap();
        let home = s.m.flight.as_ref().unwrap().home;
        assert!(Vec3::from_array(at).abs_diff_eq(home + UP * PILOT_EYE - off, 1e-3));
    }

    #[test]
    fn a_flight_that_ends_in_a_replay_leaves_nothing_held() {
        let mut s = hovering("replay-death");
        (dbg_flags().unwrap().all_no_attack, dbg_flags().unwrap().all_no_move) = (true, false);
        play(Vec3::new(60.0, 8.0, 0.0), Some(place(Vec3::ZERO, 8.0)));
        s.frames(5);
        assert!(fake(|r| r.sim_paused) && dbg_flags().unwrap().all_no_move);
        s.m.finish(s.m.api.unwrap(), "the character died");
        assert!(!s.flying() && !fake(|r| r.sim_paused) && !REPLAY.load(Ordering::Relaxed));
        let d = dbg_flags().unwrap();
        assert_eq!((d.all_no_attack, d.all_no_move), (true, false), "as they were");
    }

    #[test]
    fn a_drone_the_player_had_paused_stays_paused() {
        let mut s = hovering("replay-paused");
        fake(|r| r.sim_paused = true);
        play(s.drone_at(), Some(place(Vec3::ZERO, 5.0)));
        s.frames(5);
        stop();
        s.frames(5);
        assert!(playback(&s).is_none() && fake(|r| r.sim_paused));
    }

    #[test]
    fn a_second_replay_before_the_drone_is_back_ends_where_the_first_began() {
        let mut s = hovering("replay-again");
        let live = s.drone_at();
        play(Vec3::new(400.0, 5.0, 0.0), Some(place(Vec3::ZERO, 5.0)));
        s.frames(5);
        s.world(&[]);
        stop();
        s.frames(5);
        assert!(!playback(&s).unwrap().playing);
        play(Vec3::new(800.0, 5.0, 0.0), Some(place(Vec3::ZERO, 5.0)));
        s.frames(5);
        let p = playback(&s).unwrap();
        assert!(p.playing && !p.before.paused && p.before.at.abs_diff_eq(live, 0.01));
        s.world(&[floor(0.0)]);
        stop();
        s.frames(150);
        assert!(playback(&s).is_none() && !fake(|r| r.sim_paused) && s.drone_at().abs_diff_eq(live, 1e-3));
    }

    #[test]
    fn the_player_can_let_a_waiting_replay_go_on_or_pause_it_first() {
        let mut s = hovering("replay-impatient");
        s.world(&[]);
        play(Vec3::new(400.0, 5.0, 0.0), Some(place(Vec3::ZERO, 5.0)));
        s.frames(5);
        assert!(fake(|r| std::mem::take(&mut r.paused)));
        s.frames(5);
        assert!(s.saw("the player lets it go on") && !fake(|r| r.paused));
        // Paused by the player: a seek waits for no one.
        play(Vec3::new(900.0, 5.0, 0.0), Some(place(Vec3::ZERO, 5.0)));
        fake(|r| r.paused = true);
        s.frames(5);
        s.world(&[floor(0.0)]);
        s.frames(150);
        assert!(fake(|r| r.paused) && !playback(&s).unwrap().loading(), "still the player's pause");
    }

    #[test]
    fn another_recording_picked_while_one_waits_waits_too() {
        let mut s = hovering("replay-another");
        s.world(&[]);
        play(Vec3::new(400.0, 5.0, 0.0), Some(place(Vec3::ZERO, 5.0)));
        s.frames(5);
        assert!(fake(|r| r.paused));
        play(Vec3::new(900.0, 5.0, 0.0), Some(place(Vec3::ZERO, 5.0)));
        s.frames(5);
        assert!(fake(|r| r.paused) && playback(&s).unwrap().loading(), "{:#?}", s.log);
        s.world(&[floor(0.0)]);
        s.frames(150);
        assert!(!fake(|r| r.paused) && !s.saw("the player lets it go on"));
    }

    #[test]
    fn land_that_isnt_as_it_was_doesnt_hold_a_replay_for_good() {
        let mut s = hovering("replay-other-ground");
        play(Vec3::new(400.0, 50.0, 0.0), Some(place(Vec3::ZERO, 5.0)));
        s.frames(9 * 60);
        assert!(fake(|r| r.paused));
        s.frames(4 * 60);
        assert!(s.saw("not as it was") && !fake(|r| r.paused));
        s.world(&[]);
        stop();
        s.frames(25 * 60);
        assert!(s.saw("(the ground there is another)") && playback(&s).is_none());
    }

    #[test]
    fn a_jump_in_the_recording_itself_waits_for_what_was_around_the_drone_after_it() {
        let mut s = hovering("replay-jump");
        play(Vec3::new(400.0, 30.0, 0.0), Some(place(Vec3::ZERO, 30.0)));
        s.world(&[floor(0.0)]);
        s.frames(150);
        // Y in the flight: at home, but the note is still the one from before.
        fake(|r| r.frame.as_mut().unwrap().position = [0.0, 1.0, 0.0]);
        s.frames(2);
        assert!(!fake(|r| r.paused), "not on what isn't known");
        fake(|r| r.place = Some(place(Vec3::ZERO, 1.0)));
        s.frames(2);
        assert!(fake(|r| r.paused));
        s.frames(150);
        assert!(!fake(|r| r.paused) && !s.saw("not as it was"), "{:#?}", s.log);
    }

    #[test]
    fn an_older_recording_plays_at_its_own_coordinates() {
        let mut s = hovering("replay-old");
        play(Vec3::new(20.0, 5.0, 0.0), None);
        s.frames(5);
        assert!(s.saw("doesn't say where it was flown") && camera(&s).abs_diff_eq(Vec3::new(20.0, 5.0, 0.0), 1e-3));
    }

    #[test]
    fn a_replay_in_a_flights_first_moments_is_shown_whatever_its_clock() {
        let mut s = in_game("replay-first-frames");
        s.f9();
        play(Vec3::new(3.0, 5.0, 0.0), Some(place(Vec3::ZERO, 5.0)));
        s.frames(5);
        assert!(camera(&s).abs_diff_eq(Vec3::new(3.0, 5.0, 0.0), 1e-3));
        stop();
        s.frames(10);
        assert!(s.m.flight.as_ref().unwrap().valid && camera(&s).abs_diff_eq(s.drone_at(), 0.01));
    }

    #[test]
    fn each_flight_notes_where_it_is_for_its_recording() {
        let mut s = hovering("replay-record");
        let p = fake(|r| r.recorded).expect("noted");
        let around = p.around(s.drone_at()).expect("of the drone there");
        assert_eq!((p.map().0, around.floor.0), (tile().0, tile().0));
        assert!((around.agl.unwrap() - s.drone_at().y).abs() < 0.1);
        assert_eq!(p.to(&place(Vec3::ZERO, 0.0)), Some(Vec3::ZERO));
        assert_eq!(fake(|r| r.level.clone()), "The Lands Between");
        // Not a replay's drone.
        fake(|r| r.recorded = None);
        play(Vec3::new(3.0, 5.0, 0.0), Some(place(Vec3::ZERO, 5.0)));
        s.frames(1);
        fake(|r| r.recorded = None);
        s.frames(5);
        assert_eq!(fake(|r| r.recorded), None);
    }

    #[test]
    fn a_launch_on_no_known_map_notes_its_place_once_it_is_known() {
        let mut s = in_game("replay-unknown-map");
        player().current_block_id = BlockId(-1);
        s.f9();
        s.frames(5);
        assert_eq!((fake(|r| r.recorded), fake(|r| r.level.clone())), (None, String::new()));
        player().current_block_id = tile();
        s.frames(5);
        assert_eq!(fake(|r| r.recorded).map(|p| p.map().0), Some(tile().0));
    }

    #[test]
    fn a_ghost_flies_where_it_was_in_the_game_and_none_of_another_world() {
        let mut s = hovering("replay-ghost");
        let at = s.drone_at();
        drone(|f| (f.ghost.active, f.ghost.position) = (1, (at + Vec3::Z * 5.0).to_array()));
        fake(|r| r.place = Some(place(Vec3::X * 2.0, 5.0)));
        s.frames(2);
        let ghost = || shared::with(|s| s.scene3d.unwrap().ghost).unwrap();
        assert!(Vec3::from_array(ghost().unwrap().pos).abs_diff_eq(at + Vec3::new(2.0, 0.0, 5.0), 1e-3));
        assert!(playback(&s).is_none(), "the live drone flies");
        // Recorded with no place: as it is. Right on the camera: not drawn.
        fake(|r| r.place = None);
        s.frames(1);
        assert!(Vec3::from_array(ghost().unwrap().pos).abs_diff_eq(at + Vec3::Z * 5.0, 1e-3));
        drone(|f| f.ghost.position = (at + Vec3::Z * 0.3).to_array());
        s.frames(1);
        assert!(ghost().is_none());
        drone(|f| f.ghost.position = (at + Vec3::Z * 5.0).to_array());
        fake(|r| r.place = Some(Place::new(BlockId::from_parts(61, 45, 40, 0), Vec3::ZERO, Some((61, HERE)))));
        s.frames(1);
        assert!(ghost().is_none());
    }
}
