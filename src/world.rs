//! One steady world frame for libfpv.
//!
//! The game works in Havok coordinates (metres, Y up, X east, Z north: a
//! left-handed frame), and re-bases them as the player moves around the map:
//! every Havok position jumps by the same amount (tens of metres and more)
//! between two frames, while nothing actually moved. libfpv's simulation
//! needs a frame that never jumps, so the mod keeps an offset:
//!
//!   libfpv position = Havok position + offset
//!
//! The shift happens between the end of one frame and the start of the next
//! (task groups BeginShiftWorldPosition ... EndShiftWorldPosition). The mod
//! samples the player's Havok position just before (SoundPlayLimitterUpdate)
//! and just after (GameMan); nothing else moves the character in between, so
//! the difference is the shift, and the offset takes it back out.

use std::sync::Mutex;

use glam::Vec3;

static OFFSET: Mutex<Vec3> = Mutex::new(Vec3::ZERO);

pub fn offset() -> Vec3 {
    *OFFSET.lock().unwrap()
}

pub fn to_fpv(havok: Vec3) -> Vec3 {
    havok + offset()
}

pub fn to_havok(fpv: Vec3) -> Vec3 {
    fpv - offset()
}

/// The world moved by `shift` (new Havok = old Havok + shift).
pub fn apply_shift(shift: Vec3) {
    let mut o = OFFSET.lock().unwrap();
    *o -= shift;
}

/// No shift yet (tests: each starts from the game's first frame).
#[cfg(test)]
pub fn reset() {
    *OFFSET.lock().unwrap() = Vec3::ZERO;
}

/// Shifts smaller than this are the character moving, not the world.
pub const MIN_SHIFT: f32 = 0.5;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::globals;

    /// Runs `f` with the offset at zero, and puts it back to zero after.
    fn at_zero(f: impl FnOnce()) {
        let _g = globals();
        *OFFSET.lock().unwrap() = Vec3::ZERO;
        f();
        *OFFSET.lock().unwrap() = Vec3::ZERO;
    }

    #[test]
    fn with_no_shift_both_frames_agree() {
        at_zero(|| {
            let p = Vec3::new(10.0, -2.0, 3.5);
            assert_eq!(to_fpv(p), p);
            assert_eq!(to_havok(p), p);
        });
    }

    #[test]
    fn conversions_are_inverses() {
        at_zero(|| {
            apply_shift(Vec3::new(37.0, -1.5, -250.0));
            for p in [Vec3::ZERO, Vec3::new(1.0, 2.0, 3.0), Vec3::new(-1000.0, 500.0, 12.5)] {
                assert!(to_havok(to_fpv(p)).abs_diff_eq(p, 1e-4));
                assert!(to_fpv(to_havok(p)).abs_diff_eq(p, 1e-4));
            }
        });
    }

    #[test]
    fn a_shift_keeps_libfpv_positions_steady() {
        at_zero(|| {
            let before = Vec3::new(5.0, 1.0, 5.0);
            let fpv = to_fpv(before);
            let shift = Vec3::new(-128.0, 0.0, 64.0);
            apply_shift(shift);
            // The same spot after the re-basing has new Havok coordinates.
            assert!(to_fpv(before + shift).abs_diff_eq(fpv, 1e-4));
        });
    }

    #[test]
    fn shifts_add_up() {
        at_zero(|| {
            apply_shift(Vec3::new(10.0, 0.0, 0.0));
            apply_shift(Vec3::new(0.0, 0.0, -20.0));
            assert!(offset().abs_diff_eq(Vec3::new(-10.0, 0.0, 20.0), 1e-5));
        });
    }

    #[test]
    fn small_moves_are_not_shifts() {
        assert!(MIN_SHIFT > 0.0 && MIN_SHIFT < 1.0);
    }
}
