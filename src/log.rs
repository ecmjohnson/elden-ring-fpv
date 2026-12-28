//! One log file for the mod and libfpv: libfpv_eldenring.log next to the DLL,
//! started afresh at each launch. The log is the main test oracle. Players
//! send it with bug reports, which anyone can read: the player's Windows user
//! name and Steam ID are left out of every line ([`anonymous`]).

use std::borrow::Cow;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use std::sync::OnceLock;

static LOG: OnceLock<Mutex<File>> = OnceLock::new();
static START: OnceLock<u64> = OnceLock::new();

fn ticks() -> u64 {
    unsafe { windows::Win32::System::SystemInformation::GetTickCount64() }
}

pub fn init(dir: &Path) {
    START.get_or_init(ticks);
    let path = dir.join("libfpv_eldenring.log");
    if let Ok(f) = File::create(&path) {
        let _ = LOG.set(Mutex::new(f));
    }
    std::panic::set_hook(Box::new(|info| {
        let bt = std::backtrace::Backtrace::force_capture();
        write_line(&format!("PANIC: {info}\n{bt}"));
    }));
}

/// Seconds since the mod started (GetTickCount64: the game process's
/// QueryPerformanceCounter clock was seen to jump by hours during boot).
pub fn elapsed() -> f64 {
    #[cfg(test)]
    return CLOCK.with(|c| c.get());
    #[cfg(not(test))]
    since_start()
}

fn since_start() -> f64 {
    START.get().map_or(0.0, |s| (ticks() - s) as f64 / 1000.0)
}

#[cfg(test)]
thread_local! {
    static CLOCK: std::cell::Cell<f64> = const { std::cell::Cell::new(0.0) };
}

/// Unit tests: the mod's clock on this thread (seconds), which they move on.
#[cfg(test)]
pub fn set_clock(t: f64) {
    CLOCK.with(|c| c.set(t));
}

/// For `map_err`: an error's text with what failed, "what: error".
pub fn err<E: std::fmt::Display>(what: impl std::fmt::Display) -> impl FnOnce(E) -> String {
    move |e| format!("{what}: {e}")
}

/// One log line: wall-clock time, seconds since start, thread id, message.
pub fn format_line((h, m, s, ms): (u16, u16, u16, u16), elapsed: f64, tid: u32, msg: &str) -> String {
    format!("{h:02}:{m:02}:{s:02}.{ms:03} [{elapsed:8.3}] [{tid:5}] {msg}")
}

/// `msg` without the names of users' folders (what follows `Users\` or, under
/// Proton, `home/`), folders that have a name of this player's (`own`, the
/// longest first), and Steam IDs: the game's save folder has both. (No spaces
/// in what stands for them: the flight plans take a path for one word.)
fn anonymous<'a>(msg: &'a str, own: &[String]) -> Cow<'a, str> {
    let sep = |c: char| c == '\\' || c == '/';
    if !msg.contains(sep) && !msg.contains(STEAM_ID) {
        return Cow::Borrowed(msg);
    }
    let mut out = String::with_capacity(msg.len());
    let mut rest = msg;
    while let Some(i) = rest.find(sep) {
        let folder = &rest[..i];
        // (A path in quotes from `{:?}` has two separators.)
        let next = rest[i..].trim_start_matches(sep);
        out.push_str(&rest[..rest.len() - next.len()]);
        let users = ["users", "home"].iter().any(|u| folder.eq_ignore_ascii_case(u));
        // (None of these can be in a folder's name.)
        let end = next.find(|c| sep(c) || "\"<>|:*?\r\n".contains(c)).unwrap_or(next.len());
        let name = if users && next[end..].starts_with(sep) {
            end
        } else if let Some(n) = own.iter().find(|n| starts_with_name(next, n)) {
            n.len()
        } else if users {
            next[..end].find([')', '\'', ',', ';']).unwrap_or(end)
        } else {
            0
        };
        if name > 0 {
            out.push_str("<user>");
        }
        rest = &next[name..];
    }
    out.push_str(rest);
    Cow::Owned(without_steam_ids(&out))
}

/// Whether `s` starts with the whole word `name`, in capitals or not.
fn starts_with_name(s: &str, name: &str) -> bool {
    !name.is_empty()
        && s.get(..name.len()).is_some_and(|p| p.to_lowercase() == name.to_lowercase())
        && !s[name.len()..].starts_with(|c: char| c.is_alphanumeric() || c == '_')
}

/// How the 17 digits of a player's Steam ID begin.
const STEAM_ID: &str = "7656119";

fn without_steam_ids(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find(STEAM_ID) {
        let digits = rest[i..].find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len() - i);
        out.push_str(&rest[..i]);
        out.push_str(if digits == 17 { "<steam-id>" } else { &rest[i..i + digits] });
        rest = &rest[i + digits..];
    }
    out + rest
}

/// This player's names: the Windows user name and the profile folder's, which
/// can be another (`name.PC`), the longest first.
fn own_names() -> &'static [String] {
    static NAMES: OnceLock<Vec<String>> = OnceLock::new();
    NAMES.get_or_init(|| names(std::env::var("USERNAME").ok(), std::env::var("USERPROFILE").ok()))
}

fn names(user: Option<String>, profile: Option<String>) -> Vec<String> {
    let folder = profile.and_then(|p| Path::new(&p).file_name().map(|n| n.to_string_lossy().into_owned()));
    let mut names: Vec<String> = user.into_iter().chain(folder).filter(|n| !n.is_empty()).collect();
    names.sort_by_key(|n| std::cmp::Reverse(n.len()));
    names
}

/// `log_every!`'s gate: whether a line is due at `now`, `secs` after the
/// last one (updated when it is).
pub fn due(last: &std::sync::Mutex<f64>, now: f64, secs: f64) -> bool {
    let mut last = last.lock().unwrap_or_else(|p| p.into_inner());
    if now - *last >= secs {
        *last = now;
        true
    } else {
        false
    }
}

#[cfg(test)]
thread_local! {
    static LINES: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The lines this test's thread logged since the last call (unit tests:
/// the log is their oracle too).
#[cfg(test)]
pub fn take_lines() -> Vec<String> {
    LINES.with(|l| std::mem::take(&mut *l.borrow_mut()))
}

pub fn write_line(msg: &str) {
    let msg = &*anonymous(msg, own_names());
    #[cfg(test)]
    LINES.with(|l| l.borrow_mut().push(msg.to_string()));
    if let Some(m) = LOG.get() {
        // A panic while the file was held (the panic hook writes here too)
        // leaves the log working.
        let mut f = m.lock().unwrap_or_else(|p| p.into_inner());
        let tid = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
        let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        let _ = writeln!(f, "{}", format_line((t.wHour, t.wMinute, t.wSecond, t.wMilliseconds), elapsed(), tid, msg));
        let _ = f.flush();
    }
}

#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => { $crate::log::write_line(&format!($($arg)*)) };
}

/// Logs at most once every `secs` seconds per call site.
#[macro_export]
macro_rules! log_every {
    ($secs:expr, $($arg:tt)*) => {{
        static LAST: std::sync::Mutex<f64> = std::sync::Mutex::new(-1.0e9);
        if $crate::log::due(&LAST, $crate::log::elapsed(), $secs) {
            $crate::log::write_line(&format!($($arg)*));
        }
    }};
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn however_a_line_is_put_together_the_players_name_and_steam_id_are_not_in_it() {
        let own = names(Some("Zoë".into()), Some(r"C:\Users\Zoë.PC".into()));
        let parts = [
            r"C:\Users\", "C:/Users/", r"\\?\C:\USERS\", "/home/", r"D:\", "Zoë", "zoë.pc", "ZOË", "Bob", r"\", "/", r"\\", "\"", "'", ")", " ", ": ", "é🐉",
            "76561190000000000", "7656119", "12345678901234567", "ER0000.sl2", "users", "home", ",", "\n",
        ];
        let mut dice = crate::testing::Dice::new(5);
        let sep = |c: char| c == '\\' || c == '/';
        for _ in 0..30_000 {
            let line: String = (0..dice.below(9)).map(|_| parts[dice.below(parts.len())]).collect();
            let out = anonymous(&line, &own);
            // (A name by itself is a word like any other: in a path it isn't.
            // One with digits after it is another name.)
            for f in out.replace("<steam-id>", "7").split(sep).skip(1) {
                let word: String = f.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
                assert_ne!(word.to_lowercase(), "zoë", "{line:?} -> {out:?}");
            }
            let digits = out.split(|c: char| !c.is_ascii_digit());
            assert!(!digits.into_iter().any(|d| d.len() == 17 && d.starts_with(STEAM_ID)), "{line:?} -> {out:?}");
        }
    }

    #[test]
    fn the_log_starts_afresh_and_panics_go_into_it() {
        let _g = crate::testing::globals();
        let dir = crate::testing::temp_dir("log-init");
        let file = dir.join("libfpv_eldenring.log");
        std::fs::write(&file, "the last session\n").unwrap();
        let before = std::panic::take_hook();
        init(&dir);
        assert!((0.0..3600.0).contains(&since_start()));
        let _ = std::panic::catch_unwind(|| panic!("a logged panic"));
        std::panic::set_hook(before);
        write_line("a line");
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(!text.contains("the last session") && text.contains("PANIC: ") && text.contains("a logged panic"), "{text}");
        assert!(text.lines().any(|l| l.ends_with("] a line")));
        assert!(ticks() > 0);
        // A panic while a line was being written: the log goes on.
        let _ = std::thread::spawn(|| {
            let _f = LOG.get().unwrap().lock().unwrap();
            panic!("poisons the log");
        })
        .join();
        write_line("after the panic");
        assert!(std::fs::read_to_string(&file).unwrap().lines().any(|l| l.ends_with("] after the panic")));
        // A folder that can't take the log: no file, no error.
        let before = std::panic::take_hook();
        init(&dir.join("no such folder"));
        std::panic::set_hook(before);
        assert!(!dir.join("no such folder").exists());
    }

    #[test]
    fn a_gate_poisoned_by_a_panic_still_works() {
        let last = std::sync::Arc::new(Mutex::new(0.0));
        let l2 = last.clone();
        let _ = std::thread::spawn(move || {
            let _held = l2.lock().unwrap();
            panic!("poisons the gate");
        })
        .join();
        assert!(last.is_poisoned() && due(&last, 10.0, 5.0) && !due(&last, 11.0, 5.0));
    }

    #[test]
    fn errors_say_what_failed() {
        let r: Result<(), String> = Err::<(), _>(std::fmt::Error).map_err(err("CreateFence"));
        assert_eq!(r.unwrap_err(), "CreateFence: an error occurred when formatting an argument");
        let i = 2;
        assert_eq!(err(format!("GetBuffer {i}"))("lost"), "GetBuffer 2: lost");
    }

    #[test]
    fn lines_have_time_elapsed_thread_and_message() {
        assert_eq!(format_line((9, 5, 7, 42), 12.3456, 321, "hello"), "09:05:07.042 [  12.346] [  321] hello");
    }

    #[test]
    fn a_line_does_not_say_whose_pc_it_is_from() {
        let own = names(Some("Bob".into()), Some(r"C:\Users\bob.PC-7".into()));
        assert_eq!(own, ["bob.PC-7", "Bob"]);
        let a = |s: &str| anonymous(s, &own).into_owned();
        for (line, without) in [
            // The save folder, as the game and as the mod write it.
            (
                r"saves: CopyFileW C:\Users\Bob\AppData\Roaming\EldenRing\76561190000000000\ER0000.sl2 -> C:\Users\Bob\x.bak",
                r"saves: CopyFileW C:\Users\<user>\AppData\Roaming\EldenRing\<steam-id>\ER0000.sl2 -> C:\Users\<user>\x.bak",
            ),
            (r"c:\users\bob\appdata\76561190000000000", r"c:\users\<user>\appdata\<steam-id>"),
            // Another's, with spaces, a short name, in quotes, with slashes.
            (r"C:\Users\Ann Lee (2)\Games", r"C:\Users\<user>\Games"),
            (r"C:\Users\ANNLEE~1\Games", r"C:\Users\<user>\Games"),
            (r#"at "C:\\Users\\Ann Lee\\Games""#, r#"at "C:\\Users\\<user>\\Games""#),
            ("Z:/home/deck/Games", "Z:/home/<user>/Games"),
            (r"C:\Users\bob.PC-7\Games", r"C:\Users\<user>\Games"),
            // Nothing after the name.
            (r"no folder (C:\Users\Ann Lee), 2 tries", r"no folder (C:\Users\<user>), 2 tries"),
            (r#""C:\Users\Ann Lee" is full"#, r#""C:\Users\<user>" is full"#),
            (r"C:\Users\Bob is full", r"C:\Users\<user> is full"),
            (r"C:\Users\Ann", r"C:\Users\<user>"),
            // The player's own name elsewhere, only as a whole folder's.
            (r"D:\bob\Bobsled\bob_2\Mods of Bob", r"D:\<user>\Bobsled\bob_2\Mods of Bob"),
            // In more than one line (a panic).
            ("a\n  at C:\\Users\\Ann\\a.rs\n  at b", "a\n  at C:\\Users\\<user>\\a.rs\n  at b"),
            ("player 76561190000000000.", "player <steam-id>."),
        ] {
            assert_eq!(a(line), without);
        }
        // All else stays: units, other numbers, names that aren't paths.
        for line in ["13.2 m/s, 48 km/h", "id 765611900000000001, 7656119", r"C:\Users\", r"E:\Games\ELDEN RING", "the users: Bob", "", "Zoë/né"] {
            assert_eq!(a(line), line);
        }
        assert!(matches!(anonymous("no path", &own), Cow::Borrowed(_)));
        assert!(names(None, None).is_empty() && names(Some(String::new()), Some(r"C:\".into())).is_empty());
        // Every line goes through it, libfpv's too.
        take_lines();
        crate::log!(r"C:\Users\Ann\EldenRing\{}", 76561190000000000u64);
        assert_eq!(take_lines(), [r"C:\Users\<user>\EldenRing\<steam-id>"]);
    }

    #[test]
    fn long_runs_and_big_thread_ids_still_fit() {
        let l = format_line((23, 59, 59, 999), 123456.789, 1234567, "x");
        assert_eq!(l, "23:59:59.999 [123456.789] [1234567] x");
    }

    #[test]
    fn the_first_rate_limited_line_is_due() {
        let last = Mutex::new(-1.0e9);
        assert!(due(&last, 0.0, 5.0));
    }

    #[test]
    fn rate_limited_lines_wait_their_interval() {
        let last = Mutex::new(-1.0e9);
        assert!(due(&last, 10.0, 5.0));
        assert!(!due(&last, 12.0, 5.0));
        assert!(!due(&last, 14.99, 5.0));
        assert!(due(&last, 15.0, 5.0));
        assert_eq!(*last.lock().unwrap(), 15.0);
    }

    #[test]
    fn without_init_the_clock_reads_zero_and_lines_go_nowhere() {
        // No test calls init (it would replace the panic hook).
        assert_eq!(elapsed(), 0.0);
        write_line("dropped");
        crate::log!("dropped too: {}", 1);
        crate::log_every!(1.0, "and this");
    }
}
