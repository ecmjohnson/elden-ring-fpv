//! State shared between the game's task threads (flight logic) and the
//! render thread (Present hook: overlay, OSD, lens, input).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};

use crate::fpv::fpv_frame;

pub struct Shared {
    /// libfpv initialised (fpv_global_init returned OK).
    pub fpv_ready: bool,
    /// A drone is out and its frames are valid: draw the lens and the OSD.
    pub fpv_view: bool,
    /// The last frame of the drone, for the OSD and the lens.
    pub frame: Box<fpv_frame>,
    /// log::elapsed() when the frame was ticked. A stale frame (loading
    /// screen, game paused) is not drawn.
    pub frame_time: f64,
    /// Draw the lens pass (config and FPV view).
    pub lens: bool,
    /// The view: 0 FPV (lens, OSD, video feed), 1 chase, 2 line of sight
    /// (libfpv's `fpv_view`).
    pub view: u32,
    /// The drone model and its shadow for this frame (game thread).
    pub scene3d: Option<Scene3d>,
}

/// What the renderer needs to draw the drone and its shadow over the
/// game's picture, all in libfpv's coordinates (X east, Y up, Z north).
#[derive(Clone, Copy, Debug, Default)]
pub struct Scene3d {
    /// The camera the game renders from this frame: position, axes, and
    /// its vertical FOV in radians as the game uses it.
    pub cam_pos: [f32; 3],
    pub right: [f32; 3],
    pub up: [f32; 3],
    pub forward: [f32; 3],
    pub fov_y: f32,
    /// The drone: its centre and rotation (frame.position, frame.rotation).
    pub pos: [f32; 3],
    pub rot: [f32; 4],
    pub rpm: [f32; 4],
    pub prop_damage: [f32; 4],
    /// Draw the model (chase and LOS views, the drone in sight).
    pub model: bool,
    /// The shadow: the ground under the drone (point, normal) and its
    /// darkness (0 = none).
    pub ground: [f32; 3],
    pub normal: [f32; 3],
    pub shadow: f32,
    /// A recorded drone flying along (F8 > Replay, "Fly with it"), in sight.
    pub ghost: Option<Ghost3d>,
}

/// A second drone, drawn as a ghost.
#[derive(Clone, Copy, Debug, Default)]
pub struct Ghost3d {
    pub pos: [f32; 3],
    pub rot: [f32; 4],
    pub rpm: [f32; 4],
    pub prop_damage: [f32; 4],
}

pub static SHARED: Mutex<Option<Shared>> = Mutex::new(None);

/// The state; still there after a panic while it was held (the game's
/// tasks and the renderer catch their panics and go on).
fn lock() -> std::sync::MutexGuard<'static, Option<Shared>> {
    SHARED.lock().unwrap_or_else(|p| p.into_inner())
}

pub fn with<R>(f: impl FnOnce(&mut Shared) -> R) -> Option<R> {
    lock().as_mut().map(f)
}

pub fn init() {
    let mut g = lock();
    if g.is_none() {
        *g = Some(Shared {
            fpv_ready: false,
            fpv_view: false,
            frame: fpv_frame::zeroed(),
            frame_time: -1.0,
            lens: true,
            view: 0,
            scene3d: None,
        });
    }
}

/// F9 was pressed (render thread → game thread).
pub static REQ_TOGGLE_FLIGHT: AtomicBool = AtomicBool::new(false);
/// Y was pressed during a flight: end it with the character put at the
/// drone, the key every libfpv game uses for that (render → game thread).
pub static REQ_END_FLIGHT: AtomicBool = AtomicBool::new(false);
/// F was pressed during a flight: the goggles off (the pilot view), or
/// back to the drone from it (render → game thread).
pub static REQ_PILOT_VIEW: AtomicBool = AtomicBool::new(false);
/// The pilot view: a flight is on, but the character is the player's
/// (the game's camera, controls and HUD) while the radio flies the drone
/// (game thread → render thread, DirectInput).
pub static PILOT_VIEW: AtomicBool = AtomicBool::new(false);
/// C was pressed during a flight: the next view, FPV, chase, line of sight
/// (render → game thread).
pub static REQ_NEXT_VIEW: AtomicBool = AtomicBool::new(false);
/// The overlay wants the mouse and keyboard (render thread → game thread).
pub static OVERLAY_WANTS_INPUT: AtomicBool = AtomicBool::new(false);
/// A key the game also reads is still held after the mod used it: keep the
/// game's input blocked until it is released (render thread).
pub static HOLD_INPUT_BLOCK: AtomicBool = AtomicBool::new(false);
/// A replay plays in the flight, or the drone waits for its surroundings
/// after one (game thread).
pub static REPLAY: AtomicBool = AtomicBool::new(false);
/// The picture is a replay's free camera, which the mouse turns (game thread
/// → render thread, DirectInput).
pub static FREE_CAMERA: AtomicBool = AtomicBool::new(false);
/// How far the mouse moved while it did, not given to libfpv yet: right and
/// down (DirectInput → render thread).
pub static MOUSE_LOOK: [AtomicI32; 2] = [AtomicI32::new(0), AtomicI32::new(0)];
/// A flight is in progress (game thread → render thread).
pub static FLYING: AtomicBool = AtomicBool::new(false);
/// Count of frames presented (render thread), for the log.
pub static PRESENTS: AtomicU32 = AtomicU32::new(0);

pub fn flying() -> bool {
    FLYING.load(Ordering::Relaxed)
}

/// Flying from the drone's views: the game gets no input (not in the
/// pilot view, where the character is the player's).
pub fn at_the_drone() -> bool {
    flying() && !PILOT_VIEW.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::globals;

    #[test]
    fn init_makes_the_state_with_defaults() {
        let _g = globals();
        *SHARED.lock().unwrap() = None;
        assert_eq!(with(|_| ()), None);
        init();
        let (ready, fpv_view, view, lens, time) = with(|s| (s.fpv_ready, s.fpv_view, s.view, s.lens, s.frame_time)).unwrap();
        assert_eq!((ready, fpv_view, view, lens), (false, false, 0, true));
        assert!(time < 0.0, "no frame drawn yet");
        assert!(with(|s| s.scene3d.is_none()).unwrap());
        let size = with(|s| s.frame.struct_size).unwrap();
        assert_eq!(size as usize, std::mem::size_of::<fpv_frame>());
    }

    #[test]
    fn the_state_outlives_a_panic_while_it_was_held() {
        let _g = globals();
        init();
        let _ = std::thread::spawn(|| with(|_| panic!("poisons the state"))).join();
        assert!(SHARED.is_poisoned());
        with(|s| s.view = 1);
        init();
        assert_eq!(with(|s| s.view), Some(1));
        with(|s| s.view = 0);
        SHARED.clear_poison();
    }

    #[test]
    fn init_twice_keeps_the_state() {
        let _g = globals();
        init();
        with(|s| s.view = 2);
        init();
        assert_eq!(with(|s| s.view), Some(2));
        with(|s| s.view = 0);
    }

    #[test]
    fn with_returns_what_the_closure_returns() {
        let _g = globals();
        init();
        assert_eq!(with(|_| 42), Some(42));
    }

    #[test]
    fn flying_follows_the_flag() {
        let _g = globals();
        FLYING.store(true, Ordering::Relaxed);
        assert!(flying() && at_the_drone());
        PILOT_VIEW.store(true, Ordering::Relaxed);
        assert!(flying() && !at_the_drone(), "the pilot view: flying, the character the player's");
        PILOT_VIEW.store(false, Ordering::Relaxed);
        FLYING.store(false, Ordering::Relaxed);
        assert!(!flying() && !at_the_drone());
    }

    #[test]
    fn an_empty_scene_draws_nothing() {
        let s = Scene3d::default();
        assert!(!s.model);
        assert_eq!(s.shadow, 0.0);
    }
}
