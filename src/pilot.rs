//! The pilot at the launch spot (libfpv INTEGRATION.md, "The piloting
//! pose"): while the real character flies with the drone (invisible,
//! decision 7), a second character stands where the flight started, in the
//! player's armour, holding its hands in front as if holding a radio.
//!
//! The game makes it: WorldChrMan's debug character creator
//! (CSDebugChrCreator) builds a character from a model, NpcParam,
//! NpcThinkParam and CharaInitParam rows at a position, about 2 s after the
//! request. With its enemy type byte at 1 it is a PlayerIns (the human
//! model with equipment; an enemy-type c0000 is never drawn). The rows are
//! Varré's (a human NPC, team 26: enemies leave him alone), no AI, with the
//! CharaInitParam row's equipment swapped for the player's during the
//! request. One stand-in per game session: hidden after a landing, put back
//! at the next launch; made again when the game has dropped it (another
//! map, a load) or the player's armour changed.
//!
//! The pose: a gesture's animation (GestureParam) asked for through the
//! character's event module, held at one moment by the behaviour module's
//! animation speed at 0. Root motion is off and the position and facing are
//! written every frame, so the gesture can't walk it away.

use std::sync::atomic::{AtomicI32, Ordering};

use eldenring::cs::{ChrDebugSpawnRequest, ChrIns, PlayerIns};
use glam::{Quat, Vec3};

use crate::game;
use crate::log;

/// Varré's NpcParam and CharaInitParam rows (his part c0000_9000 in
/// m60_42_36).
const NPC_PARAM: i32 = 523010010;
const CHARA_INIT: u32 = 23010;
/// The unarmed "weapon": empty hands for the radio.
const UNARMED: i32 = 110000;
/// CSDebugChrCreatorInitData's enemy type byte (fromsoftware-rs keeps it
/// private): 1 makes a PlayerIns.
const ENEMY_TYPE_OFFSET: usize = 0xC8;

/// The pose: the gesture animation and the moment it is held at (ms).
/// `set pose_anim` and `set pose_at` in test scripts change them.
pub static POSE_ANIM: AtomicI32 = AtomicI32::new(80020);
pub static POSE_AT_MS: AtomicI32 = AtomicI32::new(800);
/// A test script changed the pose: the stand-in's starts again.
#[cfg(feature = "debug-tools")]
static POSE_CHANGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(feature = "debug-tools")]
pub fn set_pose(anim: Option<i32>, at_ms: Option<i32>) {
    if let Some(a) = anim {
        POSE_ANIM.store(a, Ordering::Relaxed);
    }
    if let Some(t) = at_ms {
        POSE_AT_MS.store(t, Ordering::Relaxed);
    }
    POSE_CHANGED.store(true, Ordering::Relaxed);
    log!("pilot: pose now animation {} held at {} ms", POSE_ANIM.load(Ordering::Relaxed), POSE_AT_MS.load(Ordering::Relaxed));
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Pose {
    /// The game's own animation.
    Off,
    /// The gesture plays, since this time.
    Playing(f64),
    /// The gesture is held.
    Held,
}

struct Pending {
    since: f64,
    /// The creator's last character before the request.
    before: usize,
    /// The CharaInitParam row as it was, put back once the character is made.
    row: Vec<u8>,
}

#[derive(Default)]
pub struct StandIn {
    /// The character (a PlayerIns in WorldChrMan's debug character set).
    chr: Option<usize>,
    pending: Option<Pending>,
    /// The player's equipment it was made with.
    equipment: [i32; 22],
    pose: Option<Pose>,
    shown: bool,
    /// No new request before this time (after a failed one).
    retry_at: f64,
    /// Characters made this session (each one stays in the game until it
    /// drops them).
    made: u32,
}

impl StandIn {
    pub fn new() -> Self {
        Self { pose: Some(Pose::Off), ..Default::default() }
    }

    /// Every frame of a flight: the stand-in at `home` (Havok coordinates)
    /// facing `yaw` (radians, 0 = +Z), posed with `pose`; not drawn with
    /// `drawn` false (the LOS view: the camera is at its eyes).
    pub fn fly(&mut self, now: f64, home: Vec3, yaw: f32, pose: bool, drawn: bool) {
        self.check_alive();
        self.adopt(now);
        if let (Some(c), Some(e)) = (self.chr_mut(), player_equipment()) {
            if e != self.equipment && self.pending.is_none() {
                log!("pilot: the player's equipment changed; a new stand-in");
                hide(c);
                self.chr = None;
            }
        }
        if self.chr.is_none() && self.pending.is_none() && now >= self.retry_at {
            self.request(now, home);
        }
        let Some(c) = self.chr_mut() else { return };
        if !self.shown {
            log!("pilot: stand-in shown at {home:.1?}");
        }
        self.shown = true;
        place(c, home, yaw);
        c.chr_flags1c5.set_enable_render(drawn);
        self.pose_step(c, now, pose);
    }

    /// The flight is over: the stand-in hidden (it stays loaded).
    pub fn hide(&mut self) {
        self.check_alive();
        if let Some(c) = self.chr_mut() {
            if self.shown {
                log!("pilot: stand-in hidden");
            }
            release(c);
            hide(c);
        }
        self.pose = Some(Pose::Off);
        self.shown = false;
    }

    /// Each frame without a flight: one the game was still making as the last
    /// flight ended is taken over (what was changed for it goes back) and
    /// hidden.
    pub fn settle(&mut self, now: f64) {
        if self.pending.is_none() {
            return;
        }
        self.adopt(now);
        if self.pending.is_none() {
            self.hide();
        }
    }

    fn chr_mut(&self) -> Option<&'static mut ChrIns> {
        self.chr.map(|p| unsafe { &mut *(p as *mut ChrIns) })
    }

    /// Forget a character the game has dropped.
    fn check_alive(&mut self) {
        let Some(p) = self.chr else { return };
        let alive = game::world_chr_man()
            .map(|w| w.debug_chr_set.characters().any(|c| c as *mut ChrIns as usize == p))
            .unwrap_or(false);
        if !alive {
            log!("pilot: the stand-in is gone (the game dropped it)");
            self.chr = None;
            self.shown = false;
            self.pose = Some(Pose::Off);
        }
    }

    fn request(&mut self, now: f64, at: Vec3) {
        let Some(w) = game::world_chr_man() else { return };
        let Some(creator) = game::deref_owned(&w.debug_chr_creator) else { return };
        if creator.spawn {
            return;
        }
        let before = creator.last_created_chr.map_or(0, |p| p.as_ptr() as usize);
        let init = std::ptr::addr_of_mut!(creator.init_data) as usize;
        let Some(equipment) = player_equipment() else { return };
        let Some(row) = dress_row(&equipment) else {
            log!("pilot: no CharaInitParam row {CHARA_INIT}");
            self.retry_at = now + 60.0;
            return;
        };
        unsafe { *((init + ENEMY_TYPE_OFFSET) as *mut u8) = 1 };
        w.spawn_debug_character(&ChrDebugSpawnRequest {
            chr_id: 0,
            chara_init_param_id: CHARA_INIT as i32,
            npc_param_id: NPC_PARAM,
            npc_think_param_id: 0,
            event_entity_id: 0,
            talk_id: 0,
            pos_x: at.x,
            pos_y: at.y,
            pos_z: at.z,
        });
        self.equipment = equipment;
        self.pending = Some(Pending { since: now, before, row });
        log!("pilot: stand-in requested at {at:.1?}, armour {:?}", &equipment[12..16]);
    }

    /// The requested character, once the game has made it.
    fn adopt(&mut self, now: f64) {
        let Some(p) = &self.pending else { return };
        let Some(w) = game::world_chr_man() else { return };
        let Some(creator) = game::deref_owned(&w.debug_chr_creator) else { return };
        let last = creator.last_created_chr.map_or(0, |c| c.as_ptr() as usize);
        let Some(made) = adoption(creator.spawn, last, p.before, now - p.since) else { return };
        let p = self.pending.take().unwrap();
        restore_row(&p.row);
        let init = std::ptr::addr_of_mut!(creator.init_data) as usize;
        unsafe { *((init + ENEMY_TYPE_OFFSET) as *mut u8) = 0 };
        if !made {
            log!("pilot: the game made no stand-in in 10 s");
            self.retry_at = now + 30.0;
            return;
        }
        let c = unsafe { &mut *(last as *mut ChrIns) };
        if !is_player_ins(c) {
            log!("pilot: the game made a c{:04} that is no PlayerIns; not used", c.character_id);
            hide(c);
            self.retry_at = now + 60.0;
            return;
        }
        self.made += 1;
        copy_face(c);
        log!(
            "pilot: stand-in {last:#x} made in {:.1} s (team {}, #{} this session)",
            now - p.since,
            c.team_type,
            self.made
        );
        self.chr = Some(last);
        self.shown = false;
        self.pose = Some(Pose::Off);
    }

    fn pose_step(&mut self, c: &mut ChrIns, now: f64, want: bool) {
        #[cfg(feature = "debug-tools")]
        if POSE_CHANGED.swap(false, Ordering::Relaxed) {
            self.pose = Some(Pose::Off);
            release(c);
        }
        let pose = self.pose.unwrap_or(Pose::Off);
        let (next, action) = next_pose(pose, want, now, POSE_AT_MS.load(Ordering::Relaxed) as f64 / 1000.0);
        apply(c, action);
        if std::mem::discriminant(&next) != std::mem::discriminant(&pose) {
            log!("pilot: pose {:?} -> {:?}", pose, next);
        }
        self.pose = Some(next);
    }
}

/// The piloting pose on the player's own character, while it stands at the
/// launch spot as itself (the stand-in off, or the drone near: libfpv's
/// "Standing in for the drone"). The same gesture held at the same moment
/// as the stand-in's, so the hand-over between the two shows no jump. It
/// keeps going while the character is carried with the drone, so the
/// character comes back already posed.
#[derive(Default)]
pub struct Poser {
    pose: Option<Pose>,
    /// The character's idle animation before the gesture: the game makes
    /// the gesture the idle (`idle_anim_id`), and the player would stay in
    /// it, unable to walk (F35).
    idle: Option<i32>,
}

impl Poser {
    pub fn step(&mut self, c: &mut ChrIns, now: f64, want: bool) {
        let pose = self.pose.unwrap_or(Pose::Off);
        let (next, action) = next_pose(pose, want, now, POSE_AT_MS.load(Ordering::Relaxed) as f64 / 1000.0);
        if std::mem::discriminant(&next) != std::mem::discriminant(&pose) {
            log!("pilot: the character's pose {:?} -> {:?}", pose, next);
        }
        match action {
            PoseAction::Start => {
                // The character's own idle, not a gesture's left from before.
                self.idle = self.idle.or_else(|| event(c).map(|ev| ev.idle_anim_id));
                apply(c, action);
            }
            PoseAction::Release => self.let_go(c),
            _ => apply(c, action),
        }
        self.pose = Some(next);
    }

    /// The flight is over or the character is the player's: its own
    /// animations again.
    pub fn release(&mut self, c: &mut ChrIns) {
        if self.pose.is_some_and(|p| p != Pose::Off) {
            log!("pilot: the character's pose let go");
            self.let_go(c);
        }
        self.pose = Some(Pose::Off);
    }

    /// The animation runs again, and the idle from before the gesture is
    /// back and played at once.
    fn let_go(&mut self, c: &mut ChrIns) {
        release(c);
        if let (Some(idle), Some(ev)) = (self.idle.take(), event(c)) {
            if ev.idle_anim_id != idle {
                log!("pilot: the character's idle back to animation {idle} (was {})", ev.idle_anim_id);
            }
            ev.idle_anim_id = idle;
            ev.request_animation_id = idle;
        }
    }

    pub fn held(&self) -> bool {
        self.pose == Some(Pose::Held)
    }
}

fn event(c: &mut ChrIns) -> Option<&'static mut eldenring::cs::CSChrEventModule> {
    game::deref_owned(&c.modules).and_then(|m| game::deref_owned(&m.event))
}

/// Turns the character to face `yaw` (radians, 0 = +Z).
pub fn face(c: &mut ChrIns, yaw: f32) {
    if let Some(ph) = game::physics(c) {
        let q = Quat::from_rotation_y(yaw + std::f32::consts::PI);
        ph.orientation.0 = q.x;
        ph.orientation.1 = q.y;
        ph.orientation.2 = q.z;
        ph.orientation.3 = q.w;
        ph.interpolated_orientation = ph.orientation;
    }
}

fn apply(c: &mut ChrIns, action: PoseAction) {
    match action {
        PoseAction::Start => {
            let anim = POSE_ANIM.load(Ordering::Relaxed);
            if let Some(ev) = game::deref_owned(&c.modules).and_then(|m| game::deref_owned(&m.event)) {
                ev.request_animation_id = anim;
            }
            set_anim_speed(c, 1.0);
        }
        PoseAction::Hold => set_anim_speed(c, 0.0),
        // The gesture plays on to its end, then the game's idle.
        PoseAction::Release => release(c),
        PoseAction::None => {}
    }
}

/// A requested stand-in after `waited` s: made (Some(true)) once the
/// creator is done (`spawning` false) with a new last character; given up
/// (Some(false)) after 10 s; else still waiting (None).
fn adoption(spawning: bool, last: usize, before: usize, waited: f64) -> Option<bool> {
    let made = !spawning && last != 0 && last != before;
    if made {
        Some(true)
    } else if waited >= 10.0 {
        Some(false)
    } else {
        None
    }
}

/// What a pose step does to the character.
#[derive(Clone, Copy, PartialEq, Debug)]
enum PoseAction {
    None,
    /// Request the gesture, playing.
    Start,
    /// Stop the animation where it is.
    Hold,
    /// Let the animation play on.
    Release,
}

/// The pose's next state: the gesture starts when the pose is wanted (the
/// radio is active, the pose is on, the view isn't LOS), is held `hold_at`
/// seconds in, and is let go when it is no longer wanted.
fn next_pose(pose: Pose, want: bool, now: f64, hold_at: f64) -> (Pose, PoseAction) {
    match (pose, want) {
        (Pose::Off, true) => (Pose::Playing(now), PoseAction::Start),
        (Pose::Playing(t0), true) if now - t0 >= hold_at => (Pose::Held, PoseAction::Hold),
        (Pose::Playing(_), true) => (pose, PoseAction::None),
        (Pose::Held, true) => (Pose::Held, PoseAction::None),
        (Pose::Playing(_) | Pose::Held, false) => (Pose::Off, PoseAction::Release),
        (Pose::Off, false) => (Pose::Off, PoseAction::None),
    }
}

fn is_player_ins(c: &ChrIns) -> bool {
    let vt = unsafe { *(c as *const ChrIns as *const usize) };
    let main = game::main_player().map(|p| unsafe { *(p as *const PlayerIns as *const usize) }).unwrap_or(0);
    vt != 0 && vt == main
}

/// The player's equipment param ids (ChrAsmSlot order).
fn player_equipment() -> Option<[i32; 22]> {
    let p = game::main_player()?;
    let asm = game::deref_owned(&p.chr_asm)?;
    Some(asm.equipment_param_ids)
}

/// The CharaInitParam row dressed in the player's armour, with empty hands;
/// returns the row's bytes as they were.
fn dress_row(e: &[i32; 22]) -> Option<Vec<u8>> {
    use eldenring::cs::{CharaInitParam, SoloParamRepository};
    let repo = crate::game::instance::<SoloParamRepository>()?;
    let row = repo.get_mut::<CharaInitParam>(CHARA_INIT)?;
    let size = std::mem::size_of_val(row);
    let ptr = row as *mut _ as *mut u8;
    let saved = unsafe { std::slice::from_raw_parts(ptr, size) }.to_vec();
    let sex = game::main_player().map(|p| unsafe { p.player_game_data.as_ref() }.gender);
    dress(row, e, sex);
    Some(saved)
}

/// The row as the stand-in wears it: the player's armour (ChrAsm slots
/// 12 to 15), empty hands, no ammunition, and the player's body type.
fn dress(row: &mut eldenring::param::CHARACTER_INIT_PARAM, e: &[i32; 22], sex: Option<u8>) {
    row.set_equip_wep_right(UNARMED);
    row.set_equip_wep_left(UNARMED);
    row.set_equip_subwep_right(-1);
    row.set_equip_subwep_left(-1);
    row.set_equip_subwep_right3(-1);
    row.set_equip_subwep_left3(-1);
    row.set_equip_arrow(-1);
    row.set_equip_bolt(-1);
    row.set_equip_sub_arrow(-1);
    row.set_equip_sub_bolt(-1);
    row.set_equip_helm(e[12]);
    row.set_equip_armer(e[13]);
    row.set_equip_gaunt(e[14]);
    row.set_equip_leg(e[15]);
    if let Some(sex) = sex {
        row.set_npc_player_sex(sex);
    }
}

fn restore_row(saved: &[u8]) {
    use eldenring::cs::{CharaInitParam, SoloParamRepository};
    let Some(repo) = crate::game::instance::<SoloParamRepository>() else { return };
    let Some(row) = repo.get_mut::<CharaInitParam>(CHARA_INIT) else { return };
    let size = std::mem::size_of_val(row);
    if size == saved.len() {
        unsafe { std::ptr::copy_nonoverlapping(saved.as_ptr(), row as *mut _ as *mut u8, size) };
    }
}

/// The player's face and body (character creation) on the stand-in.
fn copy_face(c: &mut ChrIns) {
    let Some(main) = game::main_player() else { return };
    let s = unsafe { &mut *(c as *mut ChrIns as *mut PlayerIns) };
    let from = unsafe { main.player_game_data.as_ref() };
    let to = unsafe { s.player_game_data.as_mut() };
    to.gender = from.gender;
    let (f, t) = (&from.face_data.face_data_buffer, &mut to.face_data.face_data_buffer);
    t.magic = f.magic;
    t.version = f.version;
    t.buffer_size = f.buffer_size;
    t.buffer = f.buffer;
}

/// Standing at `at`, facing `yaw`: drawn, not hit, not moved by the game.
fn place(c: &mut ChrIns, at: Vec3, yaw: f32) {
    c.chr_flags1c5.set_enable_render(true);
    c.chr_flags1c5.set_is_invincible(true);
    c.debug_flags.set_disabled_hit(true);
    c.chr_flags1c4.set_no_gravity(true);
    if let Some(ctrl) = game::deref_owned(&c.chr_ctrl) {
        ctrl.flags.set_disable_hit(true);
        ctrl.flags.set_disable_map_collision(true);
        ctrl.flags.set_disable_character_capsule_collision(true);
    }
    if let Some(ph) = game::physics(c) {
        // The model faces -Z at the identity.
        let q = Quat::from_rotation_y(yaw + std::f32::consts::PI);
        ph.position = game::to_hv(at);
        ph.chr_proxy_pos_update_requested = true;
        ph.orientation.0 = q.x;
        ph.orientation.1 = q.y;
        ph.orientation.2 = q.z;
        ph.orientation.3 = q.w;
        ph.interpolated_orientation = ph.orientation;
        ph.gravity_disabled = true;
        ph.gravity_multiplier = 0.0;
        ph.motion_multiplier = 0.0;
        ph.is_falling = false;
    }
}

fn hide(c: &mut ChrIns) {
    c.chr_flags1c5.set_enable_render(false);
}

/// The pose let go: the animation runs again.
fn release(c: &mut ChrIns) {
    set_anim_speed(c, 1.0);
}

fn set_anim_speed(c: &mut ChrIns, speed: f32) {
    if let Some(b) = game::deref_owned(&c.modules).and_then(|m| game::deref_owned(&m.behavior)) {
        b.animation_speed = speed;
    }
}

/// Test: the characters nearest the player (the game's own list).
#[cfg(feature = "debug-tools")]
pub fn dump_chrs(max: usize) {
    let Some(w) = game::world_chr_man() else { return };
    let list = &w.chr_inses_by_distance;
    log!("chrs: {} by distance", list.len());
    for e in list.iter().take(max) {
        let c = unsafe { e.chr_ins.as_ref() };
        let chr_type = unsafe { *(std::ptr::addr_of!(c.chr_type) as *const i32) };
        let pos = game::physics(c).map(|ph| game::hv(&ph.position));
        log!(
            "chr: c{:04} npc {} team {} type {chr_type} entity {} at {:.1} m, {:.1?}{}",
            c.character_id,
            c.npc_param_id,
            c.team_type,
            c.event_entity_id,
            e.distance,
            pos,
            if is_player_ins(c) { " (a PlayerIns)" } else { "" }
        );
    }
}

/// Test: every GestureParam row (gesture item, its animation).
#[cfg(feature = "debug-tools")]
pub fn dump_gestures() {
    use eldenring::cs::{GestureParam, SoloParamRepository};
    let Some(repo) = crate::game::instance::<SoloParamRepository>() else { return };
    for (id, r) in repo.rows::<GestureParam>() {
        log!("gesture {id}: item {} anim {}", r.item_id(), r.msg_anim_id());
    }
}

/// Test (`spawn` in scripts): the debug creator asked for any character
/// (`c{chr_id:04}`, as an enemy) at `at` (Havok coordinates).
#[cfg(feature = "debug-tools")]
pub fn spawn(chr_id: i32, npc: i32, think: i32, chara_init: i32, at: Vec3) {
    let Some(w) = game::world_chr_man() else { return };
    w.spawn_debug_character(&ChrDebugSpawnRequest {
        chr_id,
        chara_init_param_id: chara_init,
        npc_param_id: npc,
        npc_think_param_id: think,
        event_entity_id: 0,
        talk_id: 0,
        pos_x: at.x,
        pos_y: at.y,
        pos_z: at.z,
    });
    log!("pilot: spawn requested: c{chr_id:04} npc {npc} think {think} chara init {chara_init} at {at:.1?}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{FakeGame, link};
    use eldenring::cs::{
        CSChrBehaviorModule, CSChrEventModule, CSChrPhysicsModule, CSDebugChrCreator, ChrAsm, ChrCtrl, ChrInsModuleContainer, ChrSetEntry,
        PlayerGameData,
    };

    /// A fake game with the debug character creator, and a character the
    /// game "made": a PlayerIns (the main player's vtable) with physics,
    /// behaviour and event modules.
    fn with_creator() -> (FakeGame, &'static mut CSDebugChrCreator, &'static mut PlayerIns) {
        let mut g = FakeGame::in_game(Vec3::ZERO, 500);
        let w = game::world_chr_man().unwrap();
        let creator = g.zeroed::<CSDebugChrCreator>();
        link(&mut w.debug_chr_creator, creator);
        let main = game::main_player().unwrap();
        unsafe { *(main as *mut PlayerIns as *mut usize) = 0x1400_0000 };
        link(&mut main.chr_asm, g.zeroed::<ChrAsm>());
        let made = g.zeroed::<PlayerIns>();
        unsafe { *(made as *mut PlayerIns as *mut usize) = 0x1400_0000 };
        link(&mut made.player_game_data, g.zeroed::<PlayerGameData>());
        let m = g.zeroed::<ChrInsModuleContainer>();
        link(&mut made.chr_ins.modules, m);
        link(&mut m.physics, g.zeroed::<CSChrPhysicsModule>());
        link(&mut m.behavior, g.zeroed::<CSChrBehaviorModule>());
        link(&mut m.event, g.zeroed::<CSChrEventModule>());
        link(&mut made.chr_ins.chr_ctrl, g.zeroed::<ChrCtrl>());
        (g, creator, made)
    }

    /// The game made `c`: the creator's last character, in the debug set.
    fn made_by_the_game(g: &mut FakeGame, creator: &mut CSDebugChrCreator, c: &mut PlayerIns) {
        let c = &mut c.chr_ins;
        unsafe { *(&mut creator.last_created_chr as *mut _ as *mut usize) = c as *mut ChrIns as usize };
        let set = &mut game::world_chr_man().unwrap().debug_chr_set;
        let entry = g.zeroed::<ChrSetEntry<ChrIns>>();
        link(&mut entry.chr_ins, c);
        link(&mut set.entries, entry);
        set.capacity = 1;
    }

    #[test]
    fn the_characters_own_idle_is_back_when_its_pose_is_let_go() {
        let _g = crate::testing::globals();
        let (_game, _creator, made) = with_creator();
        let c = &mut made.chr_ins;
        event(c).unwrap().idle_anim_id = 1000;
        let mut p = Poser::default();
        p.step(c, 0.0, true);
        assert_eq!(event(c).unwrap().request_animation_id, POSE_ANIM.load(Ordering::Relaxed));
        // The game makes the gesture the idle.
        event(c).unwrap().idle_anim_id = POSE_ANIM.load(Ordering::Relaxed);
        p.step(c, 5.0, true);
        assert!(p.held());
        // Not wanted any more (the stand-in started): the idle is back.
        p.step(c, 6.0, false);
        let ev = event(c).unwrap();
        assert_eq!((ev.idle_anim_id, ev.request_animation_id), (1000, 1000));
        // Posed again, then the pilot view: the same.
        p.step(c, 7.0, true);
        event(c).unwrap().idle_anim_id = POSE_ANIM.load(Ordering::Relaxed);
        event(c).unwrap().request_animation_id = -1;
        p.release(c);
        let ev = event(c).unwrap();
        assert_eq!((ev.idle_anim_id, ev.request_animation_id), (1000, 1000));
        assert!(crate::log::take_lines().iter().any(|l| l.contains("the character's idle back to animation 1000")));
    }

    #[test]
    fn a_character_without_its_modules_is_placed_and_posed_without_them() {
        let _g = crate::testing::globals();
        let mut g = FakeGame::new();
        let c = &mut g.zeroed::<PlayerIns>().chr_ins;
        place(c, Vec3::ONE, 0.0);
        face(c, 1.0);
        assert!(c.chr_flags1c5.enable_render() && c.chr_flags1c5.is_invincible());
        for a in [PoseAction::Start, PoseAction::Hold, PoseAction::Release, PoseAction::None] {
            apply(c, a);
        }
        let mut p = Poser::default();
        p.step(c, 0.0, true);
        p.step(c, 5.0, true);
        p.step(c, 6.0, false);
        p.release(c);
        assert!(!p.held());
        // A stand-in hidden twice says so once.
        let (mut game, creator, made) = with_creator();
        made_by_the_game(&mut game, creator, made);
        let mut st = StandIn::new();
        st.chr = Some(&mut made.chr_ins as *mut ChrIns as usize);
        st.shown = true;
        crate::log::take_lines();
        st.hide();
        st.hide();
        assert_eq!(crate::log::take_lines().iter().filter(|l| l.contains("stand-in hidden")).count(), 1);
    }

    #[test]
    fn a_stand_in_waits_for_the_creator_the_player_and_their_armour() {
        use eldenring::cs::{CharaInitParam, WorldChrMan};
        let _g = crate::testing::globals();
        let home = Vec3::ONE;
        // No character manager, then no creator: nothing asked for.
        let mut g = FakeGame::new();
        let mut st = StandIn::new();
        st.pending = Some(Pending { since: 0.0, before: 0, row: Vec::new() });
        st.fly(0.0, home, 0.0, false, true);
        assert!(st.pending.is_some(), "nothing to adopt from");
        st.pending = None;
        st.fly(0.0, home, 0.0, false, true);
        let w = g.singleton::<WorldChrMan>();
        st.pending = Some(Pending { since: 0.0, before: 0, row: Vec::new() });
        st.fly(0.0, home, 0.0, false, true);
        st.pending = None;
        st.fly(0.0, home, 0.0, false, true);
        // A creator, but no player: no armour to dress in.
        let creator = g.zeroed::<CSDebugChrCreator>();
        link(&mut w.debug_chr_creator, creator);
        crate::log::take_lines();
        st.fly(0.0, home, 0.0, false, true);
        assert!(st.pending.is_none() && crate::log::take_lines().is_empty());
        // The game busy making another character: asked for later.
        creator.spawn = true;
        st.fly(0.0, home, 0.0, false, true);
        assert!(st.pending.is_none() && crate::log::take_lines().is_empty());
        assert_eq!(player_equipment(), None);
        drop(g);
        // A player without equipment: none either.
        let (mut g, _creator, _made) = with_creator();
        unsafe { *(&mut game::main_player().unwrap().chr_asm as *mut _ as *mut usize) = 0 };
        assert_eq!(player_equipment(), None);
        // The param holds no stand-in row: none dressed, none put back.
        g.set_param::<CharaInitParam>(&[CHARA_INIT + 1]);
        assert_eq!(dress_row(&[0; 22]), None);
        restore_row(&[0; 4]);
        // Saved bytes of another size are not written back.
        let row = g.set_param::<CharaInitParam>(&[CHARA_INIT]).pop().unwrap();
        row.set_equip_helm(77);
        restore_row(&[0; 4]);
        assert_eq!(row.equip_helm(), 77);
    }

    #[test]
    fn the_face_needs_the_player_and_an_idle_never_changed_is_left_alone() {
        let _g = crate::testing::globals();
        let mut g = FakeGame::new();
        let c = &mut g.zeroed::<PlayerIns>().chr_ins;
        copy_face(c);
        let (_game, _creator, made) = with_creator();
        let c = &mut made.chr_ins;
        event(c).unwrap().idle_anim_id = 1000;
        let mut p = Poser::default();
        p.step(c, 0.0, true);
        // Let go before the game made the gesture the idle.
        crate::log::take_lines();
        p.step(c, 0.1, false);
        assert_eq!(event(c).unwrap().idle_anim_id, 1000);
        assert!(!crate::log::take_lines().join("\n").contains("idle back"));
    }

    #[test]
    fn the_stand_in_is_made_posed_at_the_launch_spot_and_hidden() {
        let _g = crate::testing::globals();
        let (mut g, creator, made) = with_creator();
        crate::log::take_lines();
        let mut st = StandIn::new();
        let home = Vec3::new(1.0, 2.0, 3.0);
        // No params in the fake game: no row to dress, tried again later.
        st.fly(0.0, home, 0.0, false, true);
        assert!(crate::log::take_lines().iter().any(|l| l.contains("pilot: no CharaInitParam row 23010")));
        assert!(st.pending.is_none() && st.retry_at == 60.0);
        // As if the request went out: the game makes the character.
        st.pending = Some(Pending { since: 0.0, before: 0, row: Vec::new() });
        made_by_the_game(&mut g, creator, made);
        st.fly(1.0, home, 0.5, false, true);
        let log = crate::log::take_lines();
        assert!(log.iter().any(|l| l.contains("made in 1.0 s")) && log.iter().any(|l| l.contains("pilot: stand-in shown")), "{log:?}");
        let ph = game::physics(&made.chr_ins).unwrap();
        assert_eq!(game::hv(&ph.position), home);
        assert!(made.chr_ins.chr_flags1c5.enable_render() && ph.gravity_disabled);
        // The pose: the gesture starts, is held, is let go.
        st.fly(2.0, home, 0.5, true, true);
        let ev = game::deref_owned(&game::deref_owned(&made.chr_ins.modules).unwrap().event).unwrap();
        assert_eq!(ev.request_animation_id, POSE_ANIM.load(Ordering::Relaxed));
        st.fly(3.0, home, 0.5, true, true);
        let b = game::deref_owned(&game::deref_owned(&made.chr_ins.modules).unwrap().behavior).unwrap();
        assert_eq!(b.animation_speed, 0.0, "held");
        st.fly(4.0, home, 0.5, false, false);
        assert_eq!(b.animation_speed, 1.0, "let go");
        assert!(!made.chr_ins.chr_flags1c5.enable_render(), "not drawn in the LOS view");
        st.hide();
        assert!(crate::log::take_lines().iter().any(|l| l.contains("pilot: stand-in hidden")));
        // The player changes armour: a new stand-in is asked for.
        game::deref_owned(&game::main_player().unwrap().chr_asm).unwrap().equipment_param_ids[13] = 1000;
        st.fly(70.0, home, 0.5, false, true);
        assert!(crate::log::take_lines().iter().any(|l| l.contains("the player's equipment changed")));
        assert!(st.chr.is_none());
    }

    #[test]
    fn the_stand_in_is_requested_dressed_and_its_row_put_back_once_made() {
        use eldenring::cs::CharaInitParam;
        let _g = crate::testing::globals();
        let (mut g, creator, made) = with_creator();
        let row = g.set_param::<CharaInitParam>(&[CHARA_INIT]).pop().unwrap();
        row.set_equip_helm(111);
        row.set_equip_wep_right(222);
        let asm = game::deref_owned(&game::main_player().unwrap().chr_asm).unwrap();
        asm.equipment_param_ids[12] = 1000;
        asm.equipment_param_ids[15] = 1300;
        crate::log::take_lines();
        let mut st = StandIn::new();
        let home = Vec3::new(1.0, 2.0, 3.0);
        st.fly(0.0, home, 0.0, false, true);
        let log = crate::log::take_lines();
        assert!(log.iter().any(|l| l.contains("pilot: stand-in requested at Vec3(1.0, 2.0, 3.0), armour [1000, 0, 0, 1300]")), "{log:?}");
        // The request: Varré's rows at the launch spot, made as a PlayerIns,
        // from the row dressed in the player's armour with empty hands.
        assert!(creator.spawn);
        let init = &creator.init_data;
        assert_eq!((init.chara_init_param_id, init.npc_param_id, init.npc_think_param_id), (CHARA_INIT as i32, NPC_PARAM, 0));
        assert_eq!((init.spawn_position.0, init.spawn_position.1, init.spawn_position.2), (1.0, 2.0, 3.0));
        assert_eq!(unsafe { *((&creator.init_data as *const _ as *const u8).add(ENEMY_TYPE_OFFSET)) }, 1);
        assert_eq!((row.equip_helm(), row.equip_leg(), row.equip_wep_right()), (1000, 1300, UNARMED));
        // While the game is at it, no second request.
        st.fly(0.5, home, 0.0, false, true);
        assert!(!crate::log::take_lines().join("\n").contains("requested"));
        // Made: the row is the game's own again.
        creator.spawn = false;
        made_by_the_game(&mut g, creator, made);
        st.fly(1.0, home, 0.0, false, true);
        assert!(st.chr.is_some());
        assert_eq!((row.equip_helm(), row.equip_wep_right()), (111, 222));
    }

    #[test]
    fn a_stand_in_the_game_drops_or_never_makes_is_let_go() {
        let _g = crate::testing::globals();
        let (mut g, creator, made) = with_creator();
        crate::log::take_lines();
        let mut st = StandIn::new();
        st.pending = Some(Pending { since: 0.0, before: 0, row: Vec::new() });
        made_by_the_game(&mut g, creator, made);
        st.fly(0.5, Vec3::ZERO, 0.0, false, true);
        assert!(st.chr.is_some());
        // Dropped: no longer in the debug set.
        game::world_chr_man().unwrap().debug_chr_set.capacity = 0;
        st.hide();
        assert!(crate::log::take_lines().iter().any(|l| l.contains("the stand-in is gone")));
        // Made, but no PlayerIns: not used.
        unsafe { *(made as *mut PlayerIns as *mut usize) = 0x1500_0000 };
        st.pending = Some(Pending { since: 0.0, before: 0, row: Vec::new() });
        st.fly(1.0, Vec3::ZERO, 0.0, false, true);
        assert!(crate::log::take_lines().iter().any(|l| l.contains("that is no PlayerIns; not used")));
        // Nothing made in 10 s: given up for 30 s.
        st.pending = Some(Pending { since: 0.0, before: made as *mut PlayerIns as usize, row: Vec::new() });
        st.retry_at = 100.0;
        st.fly(11.0, Vec3::ZERO, 0.0, false, true);
        assert!(crate::log::take_lines().iter().any(|l| l.contains("the game made no stand-in in 10 s")));
        assert_eq!(st.retry_at, 41.0);
    }

    #[test]
    fn a_stand_in_made_after_its_flight_is_hidden_and_the_games_row_goes_back() {
        use eldenring::cs::CharaInitParam;
        let _g = crate::testing::globals();
        let (mut g, creator, made) = with_creator();
        let row = g.set_param::<CharaInitParam>(&[CHARA_INIT]).pop().unwrap();
        row.set_equip_helm(111);
        let mut st = StandIn::new();
        st.settle(0.0);
        assert!(st.pending.is_none() && st.chr.is_none(), "nothing asked for");
        st.fly(0.0, Vec3::ZERO, 0.0, false, true);
        assert!(creator.spawn && row.equip_helm() != 111);
        // The flight ends before the game has made it.
        st.hide();
        st.settle(0.1);
        assert!(st.pending.is_some() && row.equip_helm() != 111, "the game is still at it");
        creator.spawn = false;
        made.chr_ins.chr_flags1c5.set_enable_render(true);
        made_by_the_game(&mut g, creator, made);
        st.settle(0.2);
        assert!(!made.chr_ins.chr_flags1c5.enable_render(), "no twin at the launch spot");
        assert_eq!(row.equip_helm(), 111);
        assert_eq!(unsafe { *((&creator.init_data as *const _ as *const u8).add(ENEMY_TYPE_OFFSET)) }, 0);
        // The next flight has it at once.
        st.fly(5.0, Vec3::ZERO, 0.0, false, true);
        assert!(made.chr_ins.chr_flags1c5.enable_render() && !creator.spawn);
    }

    const HOLD: f64 = 0.8;

    #[test]
    fn a_wanted_pose_starts_the_gesture() {
        assert_eq!(next_pose(Pose::Off, true, 5.0, HOLD), (Pose::Playing(5.0), PoseAction::Start));
    }

    #[test]
    fn the_gesture_plays_until_its_hold_time() {
        assert_eq!(next_pose(Pose::Playing(5.0), true, 5.5, HOLD), (Pose::Playing(5.0), PoseAction::None));
        assert_eq!(next_pose(Pose::Playing(5.0), true, 5.81, HOLD), (Pose::Held, PoseAction::Hold));
    }

    #[test]
    fn a_held_pose_stays_held() {
        assert_eq!(next_pose(Pose::Held, true, 100.0, HOLD), (Pose::Held, PoseAction::None));
    }

    #[test]
    fn an_unwanted_pose_is_released() {
        assert_eq!(next_pose(Pose::Held, false, 9.0, HOLD), (Pose::Off, PoseAction::Release));
        assert_eq!(next_pose(Pose::Playing(5.0), false, 5.1, HOLD), (Pose::Off, PoseAction::Release));
        assert_eq!(next_pose(Pose::Off, false, 9.0, HOLD), (Pose::Off, PoseAction::None));
    }

    #[test]
    fn the_stand_in_wears_the_players_armour_and_empty_hands() {
        let mut row: eldenring::param::CHARACTER_INIT_PARAM = unsafe { std::mem::zeroed() };
        let mut e = [0i32; 22];
        e[12..16].copy_from_slice(&[10000, 470100, 470200, 470300]);
        e[0] = 2_000_000; // a weapon in the player's hand: not copied
        dress(&mut row, &e, Some(1));
        assert_eq!((row.equip_helm(), row.equip_armer(), row.equip_gaunt(), row.equip_leg()), (10000, 470100, 470200, 470300));
        assert_eq!((row.equip_wep_right(), row.equip_wep_left()), (UNARMED, UNARMED));
        assert_eq!((row.equip_arrow(), row.equip_bolt()), (-1, -1));
        assert_eq!(row.npc_player_sex(), 1);
    }

    #[test]
    fn without_a_player_the_body_type_is_left_as_it_is() {
        let mut row: eldenring::param::CHARACTER_INIT_PARAM = unsafe { std::mem::zeroed() };
        row.set_npc_player_sex(0);
        dress(&mut row, &[0; 22], None);
        assert_eq!(row.npc_player_sex(), 0);
    }

    #[test]
    fn a_new_stand_in_is_unmade_and_unposed() {
        let s = StandIn::new();
        assert!(s.chr.is_none() && s.pending.is_none());
        assert_eq!(s.pose, Some(Pose::Off));
        assert_eq!(s.made, 0);
    }

    #[test]
    fn a_stand_in_is_adopted_once_the_creator_made_a_new_character() {
        assert_eq!(adoption(true, 0x2000, 0x1000, 1.0), None, "still spawning");
        assert_eq!(adoption(false, 0x1000, 0x1000, 1.0), None, "the old one");
        assert_eq!(adoption(false, 0, 0, 1.0), None, "none yet");
        assert_eq!(adoption(false, 0x2000, 0x1000, 0.1), Some(true));
        assert_eq!(adoption(false, 0x2000, 0, 0.1), Some(true), "the first of the session");
    }

    #[test]
    fn a_stand_in_request_is_given_up_after_10_s() {
        assert_eq!(adoption(true, 0, 0, 9.9), None);
        assert_eq!(adoption(true, 0, 0, 10.0), Some(false));
        assert_eq!(adoption(false, 0x1000, 0x1000, 30.0), Some(false));
        // Made late still counts.
        assert_eq!(adoption(false, 0x2000, 0x1000, 30.0), Some(true));
    }
}
