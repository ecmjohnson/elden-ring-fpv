//! No prompts of the game's during a flight.
//!
//! What is near the character is offered along the bottom of the screen
//! ("Touch grace", "Retrieve lost runes", "Open"), with the HUD option off
//! too, and the hidden character passes all kinds of such things under the
//! drone. Each of them asks one function of the game's every frame, which
//! shows its prompt and tells whether the player has taken it. The game
//! itself has it show nothing and say no at times; the mod has it do that
//! while the player is at the drone. In the pilot view the character is the
//! player's, prompts and all.

use std::sync::OnceLock;

use retour::GenericDetour;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;

use crate::msb::rd;
use crate::{log, log_every, shared};

/// `CSActionButtonMan`'s function in eldenring.exe 2.7.2.0 and 2.7.2.1.
const SHOW: usize = 0xa6_4680;
/// What it starts with.
const STARTS: [u8; 35] = [
    0x48, 0x8b, 0xc4, 0x55, 0x41, 0x54, 0x41, 0x55, 0x41, 0x56, 0x41, 0x57, 0x48, 0x8d, 0x68, 0xc9, 0x48, 0x81, 0xec, 0xf0, 0, 0, 0, 0x48, 0xc7, 0x45, 0xb7, 0xfe,
    0xff, 0xff, 0xff, 0x48, 0x89, 0x58, 0x08,
];

/// The manager, the prompt's row in ActionButtonParam, and seven more that
/// are passed on as they come (the first of them a number in a register of
/// its own, the last five on the stack).
type Show = unsafe extern "system" fn(usize, i32, f32, usize, usize, usize, usize, usize, usize) -> u8;

static GAMES: OnceLock<GenericDetour<Show>> = OnceLock::new();

#[allow(clippy::too_many_arguments)]
unsafe extern "system" fn show(man: usize, row: i32, a: f32, b: usize, c: usize, d: usize, e: usize, f: usize, g: usize) -> u8 {
    if shared::at_the_drone() {
        log_every!(10.0, "prompts: the game's prompt {row} isn't shown in a flight");
        return 0;
    }
    unsafe { GAMES.get().unwrap().call(man, row, a, b, c, d, e, f, g) }
}

/// Holds the prompts back in flights from now on.
pub fn install() {
    install_in(unsafe { GetModuleHandleW(None) }.map(|m| m.0 as usize).map_err(crate::log::err("no module")));
}

/// The same in the program at `exe`.
fn install_in(exe: Result<usize, String>) {
    let done = exe.and_then(|exe| {
        if rd::<[u8; STARTS.len()]>(exe + SHOW) != Some(STARTS) {
            return Err("the function isn't where it should be".to_string());
        }
        hold(exe + SHOW)
    });
    match done {
        Ok(()) => log!("prompts: the game's are held back in flights"),
        Err(e) => log!("prompts: the game's show in flights too: {e}"),
    }
}

/// Puts the mod's function in front of the one at `at`.
fn hold(at: usize) -> Result<(), String> {
    let games = unsafe { GenericDetour::new(std::mem::transmute::<usize, Show>(at), show) }.map_err(crate::log::err("detour"))?;
    unsafe { GAMES.get_or_init(|| games).enable() }.map_err(crate::log::err("enable"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::{FLYING, PILOT_VIEW};
    use crate::testing::{globals, program};
    use std::sync::atomic::Ordering;

    /// Every argument, each in its own place of the result.
    #[allow(clippy::too_many_arguments)]
    unsafe extern "system" fn games(man: usize, row: i32, a: f32, b: usize, c: usize, d: usize, e: usize, f: usize, g: usize) -> u8 {
        (man == 1 && row == 2 && a == 3.5 && [b, c, d, e, f, g] == [4, 5, 6, 7, 8, 9]) as u8
    }

    /// Starts as the game's function does (what it puts on the stack is taken
    /// off again), then goes on to `games`.
    fn games_function() -> Vec<u8> {
        let mut f = STARTS.to_vec();
        // mov rbx, [rax+8]; add rsp, 0xf0; pop r15, r14, r13, r12, rbp; to `games`
        f.extend([0x48, 0x8b, 0x58, 0x08, 0x48, 0x81, 0xc4, 0xf0, 0, 0, 0, 0x41, 0x5f, 0x41, 0x5e, 0x41, 0x5d, 0x41, 0x5c, 0x5d, 0x48, 0xb8]);
        f.extend((games as *const () as usize).to_le_bytes());
        f.extend([0xff, 0xe0]);
        f
    }

    #[test]
    fn a_prompt_shows_on_foot_and_in_the_pilot_view_and_not_at_the_drone() {
        let _g = globals();
        let exe = program(&[(SHOW, &games_function())]);
        crate::log::take_lines();
        install_in(Ok(exe));
        assert_eq!(crate::log::take_lines(), ["prompts: the game's are held back in flights"]);
        let f = unsafe { std::mem::transmute::<usize, Show>(exe + SHOW) };
        let shown = || unsafe { f(1, 2, 3.5, 4, 5, 6, 7, 8, 9) } == 1;
        assert!(shown(), "on foot, with all it was given");
        FLYING.store(true, Ordering::Relaxed);
        assert!(!shown());
        assert!(crate::log::take_lines().iter().any(|l| l == "prompts: the game's prompt 2 isn't shown in a flight"));
        PILOT_VIEW.store(true, Ordering::Relaxed);
        assert!(shown());
        PILOT_VIEW.store(false, Ordering::Relaxed);
        FLYING.store(false, Ordering::Relaxed);
        assert!(shown());
    }

    #[test]
    fn another_program_keeps_its_prompts() {
        let told = |f: &dyn Fn()| {
            crate::log::take_lines();
            f();
            crate::log::take_lines().join(" ")
        };
        assert_eq!(told(&install), "prompts: the game's show in flights too: the function isn't where it should be");
        assert_eq!(told(&|| install_in(Err("no module".into()))), "prompts: the game's show in flights too: no module");
        // No code there to put anything in front of.
        let nothing = [0xffu8; 64];
        assert!(hold(nothing.as_ptr() as usize).unwrap_err().starts_with("detour: "));
    }
}
