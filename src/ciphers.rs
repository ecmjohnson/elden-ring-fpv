//! One thread at a time at the game's table of ciphers.
//!
//! The game's files are encrypted. For each one it opens, and for each part of
//! a save it writes, the game enters its cipher anew in OpenSSL's table of
//! names (`EVP_add_cipher`): a table for all threads, without a lock. The main
//! thread does that for the archives of the map as it loads, thousands of
//! times in a flight over the open world; a worker does it for the saves, also
//! while the drone flies and after its landing. When both are at it, the same
//! small block of memory can be freed twice, and the game crashes much later,
//! somewhere else.
//!
//! That is the game's own fault and happens without the mod too, but flying
//! loads far more than walking does. So the mod puts a lock on the one
//! function that writes to the table (OpenSSL's `OBJ_NAME_add`), before the
//! game opens its first file.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock, TryLockError};

use retour::GenericDetour;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;

use crate::log;
use crate::msb::rd;

/// `OBJ_NAME_add(name, type, data)` in eldenring.exe 2.7.2.0.
const ADD: usize = 0x244_6a60;
/// What it starts with; `ANY`: an address, another one in each version. No
/// other function of the game's starts so.
const STARTS: [i16; 42] = [
    0x48, 0x89, 0x6c, 0x24, 0x10, 0x48, 0x89, 0x74, 0x24, 0x18, 0x57, 0xb8, 0x20, 0, 0, 0, 0xe8, ANY, ANY, ANY, ANY, 0x48, 0x2b, 0xe0, 0x48, 0x83, 0x3d, ANY,
    ANY, ANY, ANY, 0, 0x49, 0x8b, 0xf0, 0x8b, 0xfa, 0x48, 0x8b, 0xe9, 0x75, 0x19,
];
const ANY: i16 = -1;

type Add = unsafe extern "system" fn(usize, usize, usize) -> usize;

static GAMES: OnceLock<GenericDetour<Add>> = OnceLock::new();
static ONE: Mutex<()> = Mutex::new(());
/// How often a thread had to wait for another one.
static WAITS: AtomicU32 = AtomicU32::new(0);

unsafe extern "system" fn add(name: usize, kind: usize, data: usize) -> usize {
    let (one, waited) = match ONE.try_lock() {
        Ok(one) => (one, false),
        Err(TryLockError::Poisoned(p)) => (p.into_inner(), false),
        Err(TryLockError::WouldBlock) => (ONE.lock().unwrap_or_else(|p| p.into_inner()), true),
    };
    let added = unsafe { GAMES.get().unwrap().call(name, kind, data) };
    drop(one);
    if waited {
        let n = WAITS.fetch_add(1, Ordering::Relaxed) + 1;
        log!("ciphers: two threads at once, one waited for the other (time {n})");
    }
    added
}

/// Puts the lock on the game's function.
pub fn install() {
    install_in(unsafe { GetModuleHandleW(None) }.map(|m| m.0 as usize).map_err(crate::log::err("no module")));
}

/// Puts it on the function in the program at `exe`.
fn install_in(exe: Result<usize, String>) {
    match exe.and_then(function).and_then(lock) {
        Ok(()) => log!("ciphers: one thread at a time at the game's table"),
        Err(e) => log!("ciphers: the game's table stays without a lock: {e}"),
    }
}

/// Where the function is in the program at `exe`.
fn function(exe: usize) -> Result<usize, String> {
    if rd::<[u8; STARTS.len()]>(exe + ADD).is_some_and(|c| is_it(&c)) {
        return Ok(exe + ADD);
    }
    // Another version of the game.
    let code = code(exe).ok_or("the game's code isn't where it should be")?;
    Ok(exe + CODE + find(code).ok_or("the function isn't in the game's code, or more than once")?)
}

fn is_it(code: &[u8]) -> bool {
    code.len() >= STARTS.len() && STARTS.iter().zip(code).all(|(s, c)| *s == ANY || *s == *c as i16)
}

/// Where the function is in `code`, if it is there once.
fn find(code: &[u8]) -> Option<usize> {
    let mut there = (0..code.len()).filter(|i| code[*i] as i16 == STARTS[0] && is_it(&code[*i..]));
    let at = there.next()?;
    there.next().is_none().then_some(at)
}

/// Where a program's code starts: its first section.
const CODE: usize = 0x1000;

/// The code of the program at `exe`, by its header.
fn code(exe: usize) -> Option<&'static [u8]> {
    let pe = exe + rd::<u32>(exe + 0x3c)? as usize;
    let section = pe + 24 + rd::<u16>(pe + 20)? as usize;
    let (size, at) = (rd::<u32>(section + 8)?, rd::<u32>(section + 12)?);
    (at as usize == CODE).then(|| unsafe { std::slice::from_raw_parts((exe + CODE) as *const u8, size as usize) })
}

/// Puts the lock on the function at `at`.
fn lock(at: usize) -> Result<(), String> {
    let games = unsafe { GenericDetour::new(std::mem::transmute::<usize, Add>(at), add) }.map_err(crate::log::err("detour"))?;
    unsafe { GAMES.get_or_init(|| games).enable() }.map_err(crate::log::err("enable"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use crate::testing::program;

    static INSIDE: AtomicBool = AtomicBool::new(false);
    static MET: AtomicBool = AtomicBool::new(false);

    /// What the game's function does, slowly.
    unsafe extern "system" fn slowly(name: usize, kind: usize, data: usize) -> usize {
        if INSIDE.swap(true, Ordering::SeqCst) {
            MET.store(true, Ordering::SeqCst);
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
        INSIDE.store(false, Ordering::SeqCst);
        name * 100 + kind * 10 + data
    }

    /// The start of the game's function, as `find` takes it.
    fn starts() -> Vec<u8> {
        STARTS.iter().map(|s| if *s == ANY { 0x77 } else { *s as u8 }).collect()
    }

    /// The game's function, down to its first jump: its call goes to a `ret`,
    /// what it compares is 0 (no jump). Then all as it was, and to `slowly`.
    fn games_function() -> Vec<u8> {
        let mut f = starts();
        let (ret, zero) = (69, 72);
        f[17..21].copy_from_slice(&(ret as i32 - 21).to_le_bytes());
        f[27..31].copy_from_slice(&(zero as i32 - 32).to_le_bytes());
        f.extend([0x48, 0x83, 0xc4, 0x20, 0x5f, 0x48, 0x8b, 0x6c, 0x24, 0x10, 0x48, 0x8b, 0x74, 0x24, 0x18, 0x48, 0xb8]);
        f.extend((slowly as *const () as usize).to_le_bytes());
        f.extend([0xff, 0xe0]);
        assert_eq!(f.len(), ret);
        f.extend([0xc3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        f
    }

    /// A program's header with its first section's entry at `section`, `size`
    /// bytes long and at `code`.
    fn header(section: usize, size: u32, code: u32) -> Vec<u8> {
        let mut h = vec![0u8; 0x1000];
        let pe = 0x80;
        h[0x3c..0x40].copy_from_slice(&(pe as u32).to_le_bytes());
        h[pe + 20..pe + 22].copy_from_slice(&((section - pe - 24) as u16).to_le_bytes());
        for (at, v) in [(section + 8, size), (section + 12, code)] {
            if let Some(b) = h.get_mut(at..at + 4) {
                b.copy_from_slice(&v.to_le_bytes());
            }
        }
        h
    }

    #[test]
    fn two_threads_add_their_ciphers_one_after_the_other() {
        let exe = program(&[(ADD, &games_function())]);
        crate::log::take_lines();
        install_in(Ok(exe));
        assert_eq!(crate::log::take_lines(), ["ciphers: one thread at a time at the game's table"]);
        let f = unsafe { std::mem::transmute::<usize, Add>(exe + ADD) };
        let calls = || {
            crate::log::take_lines();
            for _ in 0..3 {
                assert_eq!(unsafe { f(1, 2, 3) }, 123, "the game's own function, with its arguments");
            }
            crate::log::take_lines()
        };
        let lines = std::thread::scope(|s| {
            let (a, b) = (s.spawn(calls), s.spawn(calls));
            [a.join().unwrap(), b.join().unwrap()].concat()
        });
        assert!(!MET.load(Ordering::SeqCst), "never two inside");
        assert!(lines.iter().any(|l| l.contains("two threads at once, one waited for the other")), "{lines:?}");
        // Alone nobody waits, also after a thread that ended with the lock.
        assert!(calls().is_empty());
        let _ = std::thread::spawn(|| {
            let _one = ONE.lock().unwrap();
            panic!("poisons the lock");
        })
        .join();
        assert!(calls().is_empty());
        // Nor is that one's end the end of another's wait.
        let held = std::sync::Barrier::new(2);
        let lines = std::thread::scope(|s| {
            s.spawn(|| {
                let _one = ONE.lock().unwrap_or_else(|p| p.into_inner());
                held.wait();
                std::thread::sleep(std::time::Duration::from_millis(50));
            });
            held.wait();
            calls()
        });
        assert_eq!(lines.len(), 1, "{lines:?}");
    }

    #[test]
    fn in_another_version_of_the_game_the_function_is_looked_for() {
        // In its usual place, whatever else is there.
        let exe = program(&[(ADD, &games_function())]);
        assert_eq!(function(exe), Ok(exe + ADD));
        // Not there: by the header, in the code.
        let code = [&[0x48u8; 0x123][..], &starts(), &[0xcc; 0x100]].concat();
        let exe = program(&[(0, &header(0x188, code.len() as u32, 0x1000)), (0x1000, &code)]);
        assert_eq!(function(exe), Ok(exe + 0x1123));
        // A header that isn't one, or only a part of one, or of a program
        // whose first section isn't at the usual place.
        let nowhere = Err("the game's code isn't where it should be".to_string());
        assert_eq!(function(program(&[])), nowhere);
        let mut cut = header(0x188, 0x100, 0x1000);
        cut[0x3c..0x40].copy_from_slice(&0xffcu32.to_le_bytes());
        for h in [cut, header(0x1100, 0x100, 0x1000), header(0xff4, 0x100, 0x1000), header(0x188, 0x100, 0x2000)] {
            assert_eq!(function(program(&[(0, &h)])), nowhere);
        }
    }

    #[test]
    fn the_function_is_found_by_its_start_where_it_is_only_once() {
        let (f, other) = (starts(), [0x48u8; 100]);
        assert_eq!(find(&other), None);
        assert_eq!(find(&[&other[..], &f, &other].concat()), Some(100));
        assert_eq!(find(&[&f[..], &other, &f].concat()), None, "which of the two?");
        // Cut off at the end of the code, and one with another start.
        assert_eq!(find(&[&other[..], &f[..41]].concat()), None);
        let mut off = f.clone();
        off[41] = 0x18;
        assert_eq!(find(&off), None);
        // The addresses in it may be any.
        let mut moved = f;
        moved[17] = 0x01;
        moved[30] = 0xfe;
        assert_eq!(find(&moved), Some(0));
    }

    #[test]
    fn another_program_is_left_alone() {
        // This one: its code is read, and nothing of the game's is in it.
        let exe = unsafe { GetModuleHandleW(None) }.unwrap().0 as usize;
        let here = lock as *const () as usize;
        assert!(code(exe).unwrap().as_ptr_range().contains(&(here as *const u8)));
        let told = |f: &dyn Fn()| {
            crate::log::take_lines();
            f();
            crate::log::take_lines().join(" ")
        };
        let line = told(&install);
        assert_eq!(line, "ciphers: the game's table stays without a lock: the function isn't in the game's code, or more than once");
        let line = told(&|| crate::testing::faults::failing(&["GetModuleHandleW"], 0, install).0);
        assert!(line.contains("without a lock: no module: "), "{line}");
        // Not a program at all, and no code to put a lock on.
        let nothing = [0u8; 0x400];
        assert!(code(nothing.as_ptr() as usize).is_none());
        assert!(lock(nothing.as_ptr() as usize).unwrap_err().starts_with("detour: "));
    }
}
