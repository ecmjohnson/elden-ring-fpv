//! No saves during a flight.
//!
//! The game saves on its own (autosaves) and after many events; during a
//! flight that would record the character where the drone carried it, so a
//! game stopped mid-flight would load it there (in the air, in a wall, in a
//! dungeon it never walked into). The mod keeps the save file as it was at
//! launch instead: while a flight runs, the game's writes to its save files
//! (in its EldenRing folder: `*.sl2`, and whatever is in an account's own
//! folder, as Mod Engine 3's `savefile` can give the save any name) go to a
//! scratch file next to the mod, and renaming, copying or deleting them is
//! skipped (reported as done). The first save after the landing writes the
//! real file again.
//!
//! Done at the Windows file API (KernelBase's CreateFileW, CreateFile2,
//! MoveFileExW, ReplaceFileW, CopyFileW, DeleteFileW), the one place every
//! save goes through whatever code in the game asks for it. Mod Engine 3 and
//! 2 detour some of them too, before the mod is loaded: the mod's detours
//! come first, theirs get what the mod passes on. Every call on a file in
//! the save folder is logged (the first 200), flight or not.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

use retour::GenericDetour;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::core::{BOOL, PCWSTR, s, w};

use crate::log;
use crate::shared::FLYING;

type CreateFileWFn = unsafe extern "system" fn(PCWSTR, u32, u32, *const SECURITY_ATTRIBUTES, u32, u32, HANDLE) -> HANDLE;
type CreateFile2Fn = unsafe extern "system" fn(PCWSTR, u32, u32, u32, *const core::ffi::c_void) -> HANDLE;
type MoveFileExWFn = unsafe extern "system" fn(PCWSTR, PCWSTR, u32) -> BOOL;
type ReplaceFileWFn = unsafe extern "system" fn(PCWSTR, PCWSTR, PCWSTR, u32, *const core::ffi::c_void, *const core::ffi::c_void) -> BOOL;
type CopyFileWFn = unsafe extern "system" fn(PCWSTR, PCWSTR, BOOL) -> BOOL;
type DeleteFileWFn = unsafe extern "system" fn(PCWSTR) -> BOOL;

struct Hooks {
    create: GenericDetour<CreateFileWFn>,
    create2: GenericDetour<CreateFile2Fn>,
    mov: GenericDetour<MoveFileExWFn>,
    replace: GenericDetour<ReplaceFileWFn>,
    copy: GenericDetour<CopyFileWFn>,
    delete: GenericDetour<DeleteFileWFn>,
    /// The scratch file flights' saves go to (UTF-16, NUL-terminated).
    scratch: Vec<u16>,
}

unsafe impl Sync for Hooks {}
unsafe impl Send for Hooks {}

static HOOKS: OnceLock<Hooks> = OnceLock::new();
/// The game's save folder, `%APPDATA%\EldenRing\`, lower case UTF-16.
static FOLDER: OnceLock<Vec<u16>> = OnceLock::new();

thread_local! {
    /// In a hook already (the log opens files too): pass calls through.
    static BUSY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
static LOGGED: AtomicU32 = AtomicU32::new(0);
/// Saves kept out of the save file during flights (for the log).
pub static HELD: AtomicU32 = AtomicU32::new(0);

const GENERIC_WRITE: u32 = 0x4000_0000;
const FILE_WRITE_DATA: u32 = 0x2;
const FILE_APPEND_DATA: u32 = 0x4;
const DELETE: u32 = 0x1_0000;

fn path(p: PCWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    unsafe { p.to_string() }.unwrap_or_default()
}

/// The path starts with the save folder (checked on the wide string, with
/// no allocation: CreateFileW is called for every file the game streams).
fn starts_in_folder(p: PCWSTR) -> bool {
    FOLDER.get().is_some_and(|f| starts_in(f, p))
}

/// `p` starts with the folder `f` (lower case, backslashes), ignoring case
/// and slashes.
fn starts_in(f: &[u16], p: PCWSTR) -> bool {
    if p.is_null() {
        return false;
    }
    for (i, want) in f.iter().enumerate() {
        let c = unsafe { *p.0.add(i) };
        if c == 0 {
            return false;
        }
        let c = if (b'A' as u16..=b'Z' as u16).contains(&c) { c + 32 } else if c == b'/' as u16 { b'\\' as u16 } else { c };
        if c != *want {
            return false;
        }
    }
    true
}

fn in_folder(f: &[u16], p: &str) -> bool {
    let l: Vec<u16> = p.to_ascii_lowercase().replace('/', "\\").encode_utf16().collect();
    l.starts_with(f)
}

/// The save folder from `%APPDATA%`: lower case, backslashes, a trailing
/// backslash.
fn folder_of(appdata: &str) -> String {
    format!("{}\\eldenring\\", appdata.trim_end_matches('\\')).to_ascii_lowercase().replace('/', "\\")
}

/// An access mask that writes or deletes.
fn writes(access: u32) -> bool {
    access & (GENERIC_WRITE | FILE_WRITE_DATA | FILE_APPEND_DATA | DELETE) != 0
}

/// Runs `f` with the guard set; None when already in a hook, or when `f`
/// panicked (the game's call goes on as it came: a panic must not leave a
/// hook, nor the guard set for good).
fn guarded<T>(f: impl FnOnce() -> T) -> Option<T> {
    if BUSY.with(|b| b.replace(true)) {
        return None;
    }
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    BUSY.with(|b| b.set(false));
    r.ok()
}

/// One of the game's save files.
fn is_save(p: &str) -> bool {
    FOLDER.get().is_some_and(|f| is_save_in(f, p))
}

/// A save file in the folder `f`: `.sl2`, a copy of one (`.sl2.bak`), or any
/// file of an account's folder (`<Steam id>\`), where the game keeps only
/// its saves (Steam its own note about them).
fn is_save_in(f: &[u16], p: &str) -> bool {
    if !in_folder(f, p) {
        return false;
    }
    let l = p.to_ascii_lowercase().replace('/', "\\");
    if l.ends_with(".sl2") || l.contains(".sl2.") {
        return true;
    }
    let mut parts = l.rsplit('\\');
    let (file, folder) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let account = !folder.is_empty() && folder.bytes().all(|b| b.is_ascii_digit());
    account && !file.is_empty() && file != "steam_autocloud.vdf"
}

/// Test (`save_probe` in a script): opens the game's save file for writing
/// through CreateFileW, as the game's own saves do, and closes it at once
/// with nothing written (OPEN_EXISTING: nothing truncated either way).
/// During a flight the detour must send it to the scratch file (the log
/// says "held back"); on foot it opens the save itself.
#[cfg(feature = "debug-tools")]
pub fn probe_write() {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_GENERIC_WRITE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    let Some(folder) = FOLDER.get() else {
        log!("saves: probe: no save folder");
        return;
    };
    let dir = PathBuf::from(String::from_utf16_lossy(folder));
    // The save is in the account's subfolder: %APPDATA%\EldenRing\<id>\ER0000.sl2.
    let save = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .flat_map(|e| std::fs::read_dir(e.path()).into_iter().flatten().flatten())
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("sl2")));
    let Some(save) = save else {
        log!("saves: probe: no .sl2 under {}", dir.display());
        return;
    };
    let wide: Vec<u16> = save.as_os_str().to_string_lossy().encode_utf16().chain([0]).collect();
    let r = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    };
    match r {
        Ok(h) => {
            let _ = unsafe { CloseHandle(h) };
            log!("saves: probe: opened {} for writing and closed it", save.display());
        }
        Err(e) => log!("saves: probe: {}: {e}", save.display()),
    }
}

/// Logs a file call on the save folder: the first 200 of a game session,
/// and every one held back or that writes a save (they are few, and the
/// system tests look for them in long sessions).
fn note(what: &str, p: &str, extra: String, held: bool, write: bool) {
    if logs(LOGGED.fetch_add(1, Ordering::Relaxed), held, write && is_save(p)) {
        log!("saves: {what} {p}{extra}{}", if held { " (flight: held back)" } else { "" });
    }
}

/// Whether a file call is logged: the first 200 of a game session, and
/// every one held back or that writes a save.
fn logs(count: u32, held: bool, writes_save: bool) -> bool {
    count < 200 || held || writes_save
}

/// A file opened (CreateFileW, CreateFile2) in a flight with `access`:
/// held back (sent to the scratch file) when it writes a save in `f`.
fn holds_create(f: &[u16], p: &str, access: u32, flying: bool) -> bool {
    flying && writes(access) && is_save_in(f, p)
}

/// A call on two paths (MoveFileExW, ReplaceFileW, CopyFileW): whether it
/// is about the save folder `f` (logged), and held back in a flight
/// (reported done, nothing changes): when either path is a save, or for a
/// copy (`to_only`), when the second is.
fn holds_pair(f: &[u16], a: &str, b: &str, to_only: bool, flying: bool) -> (bool, bool) {
    let mine = in_folder(f, a) || in_folder(f, b);
    let save = if to_only { is_save_in(f, b) } else { is_save_in(f, a) || is_save_in(f, b) };
    (mine, mine && save && flying)
}

unsafe extern "system" fn create_hook(
    name: PCWSTR,
    access: u32,
    share: u32,
    sa: *const SECURITY_ATTRIBUTES,
    disposition: u32,
    flags: u32,
    template: HANDLE,
) -> HANDLE {
    let h = HOOKS.get().unwrap();
    #[cfg(feature = "debug-tools")]
    if !name.is_null() && unsafe { *name.0 } == b'\\' as u16 {
        let _ = guarded(|| crate::dinput::probe::hid_open(&path(name)));
    }
    let held = starts_in_folder(name)
        && guarded(|| {
            let p = path(name);
            let writes = writes(access);
            let held = FOLDER.get().is_some_and(|f| holds_create(f, &p, access, FLYING.load(Ordering::Relaxed)));
            note("CreateFileW", &p, format!(" access {access:#x} disposition {disposition}"), held, writes);
            held
        })
        .unwrap_or(false);
    if held {
        HELD.fetch_add(1, Ordering::Relaxed);
        return unsafe { h.create.call(PCWSTR(h.scratch.as_ptr()), access, share, sa, 2 /* CREATE_ALWAYS */, flags, template) };
    }
    unsafe { h.create.call(name, access, share, sa, disposition, flags, template) }
}

unsafe extern "system" fn create2_hook(name: PCWSTR, access: u32, share: u32, disposition: u32, params: *const core::ffi::c_void) -> HANDLE {
    let h = HOOKS.get().unwrap();
    let held = starts_in_folder(name)
        && guarded(|| {
            let p = path(name);
            let writes = writes(access);
            let held = FOLDER.get().is_some_and(|f| holds_create(f, &p, access, FLYING.load(Ordering::Relaxed)));
            note("CreateFile2", &p, format!(" access {access:#x} disposition {disposition}"), held, writes);
            held
        })
        .unwrap_or(false);
    if held {
        HELD.fetch_add(1, Ordering::Relaxed);
        return unsafe { h.create2.call(PCWSTR(h.scratch.as_ptr()), access, share, 2, params) };
    }
    unsafe { h.create2.call(name, access, share, disposition, params) }
}

unsafe extern "system" fn move_hook(from: PCWSTR, to: PCWSTR, flags: u32) -> BOOL {
    let h = HOOKS.get().unwrap();
    let held = guarded(|| {
        let (a, b) = (path(from), path(to));
        let (mine, held) = FOLDER.get().map_or((false, false), |f| holds_pair(f, &a, &b, false, FLYING.load(Ordering::Relaxed)));
        if mine {
            note("MoveFileExW", &a, format!(" -> {b}"), held, true);
        }
        held
    })
    .unwrap_or(false);
    if held {
        HELD.fetch_add(1, Ordering::Relaxed);
        return BOOL(1);
    }
    unsafe { h.mov.call(from, to, flags) }
}

unsafe extern "system" fn replace_hook(
    replaced: PCWSTR,
    replacement: PCWSTR,
    backup: PCWSTR,
    flags: u32,
    a: *const core::ffi::c_void,
    b: *const core::ffi::c_void,
) -> BOOL {
    let h = HOOKS.get().unwrap();
    let held = guarded(|| {
        let (x, y) = (path(replaced), path(replacement));
        let (mine, held) = FOLDER.get().map_or((false, false), |f| holds_pair(f, &x, &y, false, FLYING.load(Ordering::Relaxed)));
        if mine {
            note("ReplaceFileW", &x, format!(" with {y}"), held, true);
        }
        held
    })
    .unwrap_or(false);
    if held {
        HELD.fetch_add(1, Ordering::Relaxed);
        return BOOL(1);
    }
    unsafe { h.replace.call(replaced, replacement, backup, flags, a, b) }
}

unsafe extern "system" fn copy_hook(from: PCWSTR, to: PCWSTR, fail: BOOL) -> BOOL {
    let h = HOOKS.get().unwrap();
    let held = guarded(|| {
        let (a, b) = (path(from), path(to));
        let (mine, held) = FOLDER.get().map_or((false, false), |f| holds_pair(f, &a, &b, true, FLYING.load(Ordering::Relaxed)));
        if mine {
            note("CopyFileW", &a, format!(" -> {b}"), held, true);
        }
        held
    })
    .unwrap_or(false);
    if held {
        HELD.fetch_add(1, Ordering::Relaxed);
        return BOOL(1);
    }
    unsafe { h.copy.call(from, to, fail) }
}

unsafe extern "system" fn delete_hook(name: PCWSTR) -> BOOL {
    let h = HOOKS.get().unwrap();
    let held = starts_in_folder(name)
        && guarded(|| {
            let p = path(name);
            let held = FOLDER.get().is_some_and(|f| is_save_in(f, &p)) && FLYING.load(Ordering::Relaxed);
            note("DeleteFileW", &p, String::new(), held, true);
            held
        })
        .unwrap_or(false);
    if held {
        HELD.fetch_add(1, Ordering::Relaxed);
        return BOOL(1);
    }
    unsafe { h.delete.call(name) }
}

/// Detours the file calls; `dir` is the mod's folder (the scratch file's).
/// All of them or none: with a write held back and the renaming after it not,
/// the game could put a file that was never written in the save's place.
pub fn install(dir: &std::path::Path) -> Result<(), String> {
    let appdata = std::env::var("APPDATA").map_err(crate::log::err("no APPDATA"))?;
    let hooks = prepare(&folder_of(&appdata), dir)?;
    turn(hooks, true).inspect_err(|_| {
        if let Err(e) = turn(hooks, false) {
            log!("saves: {e}");
        }
    })
}

/// Turns every detour on or off; the first that couldn't be.
fn turn(h: &Hooks, on: bool) -> Result<(), String> {
    macro_rules! each {
        ($($name:literal $hook:ident),*) => {
            [$(($name, unsafe { if on { h.$hook.enable() } else { h.$hook.disable() } })),*]
        };
    }
    let done = each!("CreateFileW" create, "CreateFile2" create2, "MoveFileExW" mov, "ReplaceFileW" replace, "CopyFileW" copy, "DeleteFileW" delete);
    for (name, r) in done {
        r.map_err(crate::log::err(format!("{} {name}", if on { "enable" } else { "disable" })))?;
    }
    Ok(())
}

/// A KernelBase export.
unsafe fn export(kb: windows::Win32::Foundation::HMODULE, name: windows::core::PCSTR) -> Result<unsafe extern "system" fn() -> isize, String> {
    unsafe { GetProcAddress(kb, name) }.ok_or(format!("no {}", unsafe { name.to_string() }.unwrap_or_default()))
}

/// The save folder `folder` (lower case, a trailing backslash), the
/// scratch file in `dir`, and the detours (not enabled yet: their `call`
/// is the original).
fn prepare(folder: &str, dir: &std::path::Path) -> Result<&'static Hooks, String> {
    let _ = FOLDER.set(folder.encode_utf16().collect());
    log!("saves: the game's save folder is {folder}; saves are held back during flights");
    let scratch: PathBuf = dir.join("libfpv_eldenring_flight.sl2");
    let mut wide: Vec<u16> = scratch.as_os_str().to_string_lossy().encode_utf16().collect();
    wide.push(0);
    unsafe {
        let kb = GetModuleHandleW(w!("kernelbase.dll")).map_err(crate::log::err("kernelbase"))?;
        let get = |n: windows::core::PCSTR| export(kb, n);
        let hooks = Hooks {
            create: GenericDetour::new(std::mem::transmute::<_, CreateFileWFn>(get(s!("CreateFileW"))?), create_hook)
                .map_err(crate::log::err("CreateFileW detour"))?,
            create2: GenericDetour::new(std::mem::transmute::<_, CreateFile2Fn>(get(s!("CreateFile2"))?), create2_hook)
                .map_err(crate::log::err("CreateFile2 detour"))?,
            mov: GenericDetour::new(std::mem::transmute::<_, MoveFileExWFn>(get(s!("MoveFileExW"))?), move_hook)
                .map_err(crate::log::err("MoveFileExW detour"))?,
            replace: GenericDetour::new(std::mem::transmute::<_, ReplaceFileWFn>(get(s!("ReplaceFileW"))?), replace_hook)
                .map_err(crate::log::err("ReplaceFileW detour"))?,
            copy: GenericDetour::new(std::mem::transmute::<_, CopyFileWFn>(get(s!("CopyFileW"))?), copy_hook)
                .map_err(crate::log::err("CopyFileW detour"))?,
            delete: GenericDetour::new(std::mem::transmute::<_, DeleteFileWFn>(get(s!("DeleteFileW"))?), delete_hook)
                .map_err(crate::log::err("DeleteFileW detour"))?,
            scratch: wide,
        };
        Ok(HOOKS.get_or_init(|| hooks))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};

    fn wz(p: &std::path::Path) -> Vec<u16> {
        p.as_os_str().to_string_lossy().encode_utf16().chain([0]).collect()
    }

    /// The hooks' bodies, called as the game would call the file API (the
    /// detours are made but not enabled: nothing else in the test process
    /// goes through them). The save folder is a test folder.
    #[test]
    fn in_a_flight_saves_go_to_the_scratch_file_and_nothing_else_changes() {
        let _g = crate::testing::globals();
        let root = crate::testing::temp_dir("saves-hooks");
        let folder = folder_of(&root.to_string_lossy());
        let account = std::path::PathBuf::from(&folder).join("76561190000000000");
        std::fs::create_dir_all(&account).unwrap();
        let save = account.join("ER0000.sl2");
        let backup = account.join("ER0000.sl2.bak");
        std::fs::write(&save, b"the save").unwrap();
        prepare(&folder, &root).unwrap();
        let scratch = root.join("libfpv_eldenring_flight.sl2");
        let (s, b) = (wz(&save), wz(&backup));
        let (sp, bp) = (PCWSTR(s.as_ptr()), PCWSTR(b.as_ptr()));
        let open = |flying: bool, two: bool| unsafe {
            FLYING.store(flying, Ordering::Relaxed);
            let h = if two {
                create2_hook(sp, GENERIC_WRITE, 0, 4 /* OPEN_ALWAYS */, std::ptr::null())
            } else {
                create_hook(sp, GENERIC_WRITE, 0, std::ptr::null(), 4, 0, HANDLE::default())
            };
            assert!(h != INVALID_HANDLE_VALUE && !h.is_invalid());
            let _ = CloseHandle(h);
        };
        crate::log::take_lines();
        let held = HELD.load(Ordering::Relaxed);
        for two in [false, true] {
            open(true, two);
            assert!(scratch.exists(), "the flight's save went to the scratch file");
            std::fs::remove_file(&scratch).unwrap();
            open(false, two);
        }
        assert_eq!(std::fs::read(&save).unwrap(), b"the save", "opened, never truncated");
        unsafe {
            FLYING.store(true, Ordering::Relaxed);
            assert!(move_hook(sp, bp, 0).as_bool() && copy_hook(sp, bp, BOOL(0)).as_bool());
            assert!(replace_hook(sp, bp, PCWSTR::null(), 0, std::ptr::null(), std::ptr::null()).as_bool());
            assert!(delete_hook(sp).as_bool());
            assert!(save.exists() && !backup.exists(), "held back: reported done, nothing changed");
            assert_eq!(HELD.load(Ordering::Relaxed) - held, 6);
            FLYING.store(false, Ordering::Relaxed);
            assert!(copy_hook(sp, bp, BOOL(0)).as_bool() && backup.exists());
            assert!(replace_hook(sp, bp, PCWSTR::null(), 0, std::ptr::null(), std::ptr::null()).as_bool());
            assert!(move_hook(sp, bp, 1 /* MOVEFILE_REPLACE_EXISTING */).as_bool() && !save.exists());
            assert!(delete_hook(bp).as_bool() && !backup.exists());
            // Files elsewhere pass straight through, unlogged.
            let other = wz(&root.join("other.txt"));
            let h = create_hook(PCWSTR(other.as_ptr()), GENERIC_WRITE, 0, std::ptr::null(), 4, 0, HANDLE::default());
            let _ = CloseHandle(h);
            assert!(delete_hook(PCWSTR(other.as_ptr())).as_bool());
            // Moves, copies and replaces elsewhere too, in a flight.
            FLYING.store(true, Ordering::Relaxed);
            let (a, b) = (root.join("a.txt"), root.join("b.txt"));
            std::fs::write(&a, b"a").unwrap();
            let (aw, bw) = (wz(&a), wz(&b));
            let (ap, bp) = (PCWSTR(aw.as_ptr()), PCWSTR(bw.as_ptr()));
            assert!(copy_hook(ap, bp, BOOL(0)).as_bool() && b.exists());
            assert!(replace_hook(bp, ap, PCWSTR::null(), 0, std::ptr::null(), std::ptr::null()).as_bool() && !a.exists());
            assert!(move_hook(bp, ap, 0).as_bool() && a.exists() && !b.exists());
            FLYING.store(false, Ordering::Relaxed);
        }
        let log = crate::log::take_lines();
        assert!(log.iter().any(|l| l.contains("saves: CreateFileW") && l.contains("(flight: held back)")), "{log:#?}");
        assert!(log.iter().any(|l| l.contains("saves: MoveFileExW")) && !log.iter().any(|l| l.contains("other.txt") || l.contains("a.txt")));
        // Past the first 200 calls: only those that matter.
        let logged = LOGGED.swap(500, Ordering::Relaxed);
        let sl2 = save.to_string_lossy();
        note("CreateFileW", &sl2, String::new(), false, false);
        note("CreateFileW", &sl2, String::new(), false, true);
        LOGGED.store(logged, Ordering::Relaxed);
        assert_eq!(crate::log::take_lines().len(), 1);
        // In a hook already (the log's own files): passed through.
        BUSY.with(|b| b.set(true));
        assert!(guarded(|| ()).is_none());
        BUSY.with(|b| b.set(false));
        assert!(unsafe { export(GetModuleHandleW(w!("kernelbase.dll")).unwrap(), s!("NoSuchExport")) }.unwrap_err().contains("no NoSuchExport"));
    }

    #[test]
    fn the_detours_keep_the_save_file_through_a_flight() {
        let root = crate::testing::temp_dir("saves-installed");
        crate::testing::alone("saves::tests::alone_with_the_detours_on", &[("APPDATA", &root)]);
    }

    /// The game's own calls, through the detours as they are in the game.
    #[test]
    #[ignore = "in a process of its own: the_detours_keep_the_save_file_through_a_flight"]
    fn alone_with_the_detours_on() {
        use windows::Win32::Storage::FileSystem::{CopyFileW, DeleteFileW, MOVE_FILE_FLAGS, MoveFileExW, REPLACE_FILE_FLAGS, ReplaceFileW};
        let root = std::path::PathBuf::from(std::env::var("APPDATA").unwrap());
        // (Never the player's own saves.)
        assert!(root.to_string_lossy().contains("elden-ring-fpv-test"), "{}", root.display());
        let account = root.join("EldenRing").join("76561190000000000");
        std::fs::create_dir_all(&account).unwrap();
        let (save, backup, settings) = (account.join("ER0000.sl2"), account.join("ER0000.sl2.bak"), root.join("EldenRing").join("GraphicsConfig.xml"));
        std::fs::write(&save, "before the mod").unwrap();
        install(&root).unwrap();
        let read = |p: &std::path::Path| std::fs::read_to_string(p).unwrap();
        let (s, b) = (wz(&save), wz(&backup));
        let (sp, bp) = (PCWSTR(s.as_ptr()), PCWSTR(b.as_ptr()));
        // On foot: the game saves as ever.
        std::fs::write(&save, "on foot").unwrap();
        assert_eq!(read(&save), "on foot");
        unsafe { CopyFileW(sp, bp, false) }.unwrap();
        // In a flight: every way to change the save says it is done, and
        // the file stays as it was at the launch.
        FLYING.store(true, Ordering::Relaxed);
        std::fs::write(&save, "in the air").unwrap();
        std::fs::OpenOptions::new().append(true).open(&save).map(|mut f| std::io::Write::write_all(&mut f, b" and more")).unwrap().unwrap();
        unsafe {
            CopyFileW(bp, sp, false).unwrap();
            MoveFileExW(bp, sp, MOVE_FILE_FLAGS(1)).unwrap();
            ReplaceFileW(sp, bp, PCWSTR::null(), REPLACE_FILE_FLAGS(0), None, None).unwrap();
            DeleteFileW(sp).unwrap();
            DeleteFileW(bp).unwrap();
        }
        assert_eq!((read(&save).as_str(), read(&backup).as_str()), ("on foot", "on foot"));
        assert_eq!(read(&root.join("libfpv_eldenring_flight.sl2")), " and more", "the scratch file: the last open's");
        // The game's other files are written.
        std::fs::write(&settings, "<config/>").unwrap();
        assert_eq!(read(&settings), "<config/>");
        // Landed: the next save is the real one's.
        FLYING.store(false, Ordering::Relaxed);
        std::fs::write(&save, "landed").unwrap();
        assert_eq!(read(&save), "landed");
        unsafe { DeleteFileW(bp) }.unwrap();
        assert!(!backup.exists() && HELD.load(Ordering::Relaxed) == 7, "{}", HELD.load(Ordering::Relaxed));
        whatever_the_game_does_in_a_flight_the_saves_stay(&account);
    }

    /// Many flights, and in each the calls a game could make on its saves, in
    /// any order and from three threads at once.
    fn whatever_the_game_does_in_a_flight_the_saves_stay(account: &std::path::Path) {
        use windows::Win32::Storage::FileSystem::{CopyFileW, DeleteFileW, MOVE_FILE_FLAGS, MoveFileExW, REPLACE_FILE_FLAGS, ReplaceFileW};
        let saves: Vec<_> = ["ER0000.sl2", "ER0000.sl2.bak", "ER0000.co2"].iter().map(|n| account.join(n)).collect();
        // (A file the game made elsewhere, to put in a save's place.)
        let made = account.parent().unwrap().join("made.tmp");
        let mut dice = crate::testing::Dice::new(1);
        for flight in 0..30 {
            // On foot every save is written, whichever it is.
            let before: Vec<String> = (0..saves.len()).map(|i| format!("{flight}, {i}: {}", dice.roll())).collect();
            for (save, text) in saves.iter().zip(&before) {
                std::fs::write(save, text).unwrap();
            }
            FLYING.store(true, Ordering::Relaxed);
            std::thread::scope(|s| {
                for thread in 0..3 {
                    let (saves, made) = (&saves, &made);
                    s.spawn(move || {
                        let mut dice = crate::testing::Dice::new(flight * 3 + thread);
                        for _ in 0..40 {
                            let (a, b) = (dice.below(saves.len()), dice.below(saves.len()));
                            let (x, y, m) = (wz(&saves[a]), wz(&saves[b]), wz(made));
                            let (x, y, m) = (PCWSTR(x.as_ptr()), PCWSTR(y.as_ptr()), PCWSTR(m.as_ptr()));
                            // (Any of them may fail where nothing is: what counts is what it leaves.)
                            unsafe {
                                match dice.below(9) {
                                    0 => drop(std::fs::write(&saves[a], "in the air")),
                                    1 => drop(std::fs::File::create(&saves[a])),
                                    2 => drop(std::fs::OpenOptions::new().append(true).open(&saves[a]).map(|mut f| std::io::Write::write_all(&mut f, b"more"))),
                                    3 => drop(MoveFileExW(x, y, MOVE_FILE_FLAGS(1))),
                                    4 => drop(MoveFileExW(m, x, MOVE_FILE_FLAGS(1))),
                                    5 => drop(ReplaceFileW(x, y, None, REPLACE_FILE_FLAGS(0), None, None)),
                                    6 => drop(CopyFileW(m, x, false)),
                                    7 => drop(DeleteFileW(x)),
                                    _ => drop(std::fs::write(made, "made in the air")),
                                }
                            }
                        }
                    });
                }
            });
            FLYING.store(false, Ordering::Relaxed);
            let after: Vec<String> = saves.iter().map(|p| std::fs::read_to_string(p).unwrap()).collect();
            assert_eq!(after, before, "flight {flight}");
        }
    }

    #[test]
    fn save_detours_that_cant_be_made_say_which() {
        let root = crate::testing::temp_dir("saves-failing");
        crate::testing::alone("saves::tests::alone_the_detours_fail_in_turn", &[("APPDATA", &root)]);
    }

    #[test]
    #[ignore = "in a process of its own: save_detours_that_cant_be_made_say_which"]
    fn alone_the_detours_fail_in_turn() {
        let root = std::path::PathBuf::from(std::env::var("APPDATA").unwrap());
        assert!(root.to_string_lossy().contains("elden-ring-fpv-test"), "{}", root.display());
        let calls = ["CreateFileW", "CreateFile2", "MoveFileExW", "ReplaceFileW", "CopyFileW", "DeleteFileW"];
        // Each that can't be put on (it takes two changes of the memory's
        // protection) takes the others off again.
        let _ = prepare(&folder_of(&root.to_string_lossy()), &root).unwrap();
        for (i, call) in calls.iter().enumerate() {
            let (r, _) = crate::testing::faults::failing(&["VirtualProtect"], i * 2, || install(&root));
            assert!(r.unwrap_err().starts_with(&format!("enable {call}: ")), "{call}");
            let h = HOOKS.get().unwrap();
            let on = [h.create.is_enabled(), h.create2.is_enabled(), h.mov.is_enabled(), h.replace.is_enabled(), h.copy.is_enabled(), h.delete.is_enabled()];
            assert_eq!(on, [false; 6], "{call}: all or none");
        }
        let errors = crate::testing::faults::each_failure(|| install(&root));
        let of_calls = calls.iter().flat_map(|c| [format!("no {c}"), format!("{c} detour: ")]);
        for want in of_calls.chain(["kernelbase: ".to_string()]) {
            assert!(errors.iter().any(|e| e.starts_with(&want)), "{want}: {errors:#?}");
        }
        // One that can't be put on, and those before it not taken off: said.
        assert!(turn(HOOKS.get().unwrap(), false).is_ok());
        crate::log::take_lines();
        let r = crate::testing::faults::all_failing(&["VirtualProtect"], 2, || install(&root));
        assert!(r.unwrap_err().starts_with("enable CreateFile2: "));
        assert!(crate::log::take_lines().iter().any(|l| l.starts_with("saves: disable CreateFileW: ")));
        // (This process's own.)
        unsafe { std::env::remove_var("APPDATA") };
        assert!(install(&root).unwrap_err().starts_with("no APPDATA: "));
    }

    #[test]
    fn a_save_another_loader_renames_is_kept_through_a_flight_too() {
        let root = crate::testing::temp_dir("saves-me3");
        crate::testing::alone("saves::tests::alone_over_another_loaders_detours", &[("APPDATA", &root)]);
    }

    /// Mod Engine 3 as it is in the game: its own detour on CreateFileW,
    /// made before the mod's with the same library, and the game opening the
    /// file the profile's `savefile` names instead of ER0000.sl2.
    #[test]
    #[ignore = "in a process of its own: a_save_another_loader_renames_is_kept_through_a_flight_too"]
    fn alone_over_another_loaders_detours() {
        static THEIRS: OnceLock<GenericDetour<CreateFileWFn>> = OnceLock::new();
        static SEEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        unsafe extern "system" fn theirs(n: PCWSTR, a: u32, s: u32, sa: *const SECURITY_ATTRIBUTES, d: u32, f: u32, t: HANDLE) -> HANDLE {
            let p = path(n);
            // An asset override: one file for another, as a package's.
            let to = p.ends_with("asset.bin").then(|| wide(&p.replace("asset.bin", "override.bin")));
            SEEN.lock().unwrap().push(p);
            let n = to.as_ref().map_or(n, |w| PCWSTR(w.as_ptr()));
            unsafe { THEIRS.get().unwrap().call(n, a, s, sa, d, f, t) }
        }
        let root = std::path::PathBuf::from(std::env::var("APPDATA").unwrap());
        assert!(root.to_string_lossy().contains("elden-ring-fpv-test"), "{}", root.display());
        let account = root.join("EldenRing").join("76561190000000000");
        std::fs::create_dir_all(&account).unwrap();
        std::fs::write(root.join("override.bin"), "the package's").unwrap();
        unsafe {
            let kb = GetModuleHandleW(w!("kernelbase.dll")).unwrap();
            let f = std::mem::transmute::<_, CreateFileWFn>(export(kb, s!("CreateFileW")).unwrap());
            THEIRS.get_or_init(|| GenericDetour::new(f, theirs).unwrap()).enable().unwrap();
        }
        install(&root).unwrap();
        let read = |p: &std::path::Path| std::fs::read_to_string(p).unwrap();
        for name in ["Drone.sl2", "ER0000.modded"] {
            let save = account.join(name);
            let kept = account.join(format!("{name}.bak"));
            std::fs::write(&save, "on foot").unwrap();
            std::fs::copy(&save, &kept).unwrap();
            FLYING.store(true, Ordering::Relaxed);
            SEEN.lock().unwrap().clear();
            std::fs::write(&save, "in the air").unwrap();
            std::fs::write(&kept, "in the air").unwrap();
            std::fs::remove_file(&save).unwrap();
            assert_eq!((read(&save).as_str(), read(&kept).as_str()), ("on foot", "on foot"), "{name}");
            // Theirs was given the scratch file, never the save, to write.
            assert!(SEEN.lock().unwrap()[..2].iter().all(|p| p.ends_with("libfpv_eldenring_flight.sl2")), "{:?}", SEEN.lock().unwrap());
            // Its asset overrides work on, in a flight and out of it.
            assert_eq!(read(&root.join("asset.bin")), "the package's");
            FLYING.store(false, Ordering::Relaxed);
            std::fs::write(&save, "landed").unwrap();
            assert_eq!(read(&save), "landed");
            assert_eq!(read(&root.join("asset.bin")), "the package's");
        }
    }

    #[test]
    fn whatever_the_save_is_called_an_accounts_folder_is_the_saves() {
        let f = folder();
        let dir = r"C:\Users\Pilot\AppData\Roaming\EldenRing\76561190000000000";
        for save in ["ER0000.modded", "MyRun", "ER0000.co2", "ER0000.co2.bak", "drone.SL2"] {
            assert!(is_save_in(&f, &format!("{dir}\\{save}")), "{save}");
            assert!(is_save_in(&f, &format!("{}/{save}", dir.replace('\\', "/"))), "{save}");
        }
        // Steam's note, the folder itself, and the game's settings are not.
        assert!(!is_save_in(&f, &format!("{dir}\\steam_autocloud.vdf")));
        assert!(!is_save_in(&f, &format!("{dir}\\")) && !is_save_in(&f, dir));
        assert!(!is_save_in(&f, r"C:\Users\Pilot\AppData\Roaming\EldenRing\GraphicsConfig.xml"));
        assert!(!is_save_in(&f, r"D:\Backups\76561190000000000\MyRun"));
    }

    fn folder() -> Vec<u16> {
        folder_of(r"C:\Users\Pilot\AppData\Roaming").encode_utf16().collect()
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    #[test]
    fn the_save_folder_is_lower_case_with_a_trailing_backslash() {
        assert_eq!(folder_of(r"C:\Users\Pilot\AppData\Roaming\"), r"c:\users\pilot\appdata\roaming\eldenring\");
        assert_eq!(folder_of("C:/Data"), r"c:\data\eldenring\");
    }

    #[test]
    fn wide_paths_match_the_folder_ignoring_case_and_slashes() {
        let f = folder();
        let a = wide(r"C:\USERS\Pilot\AppData\Roaming\EldenRing\7656\ER0000.sl2");
        let b = wide("c:/users/pilot/appdata/roaming/eldenring/7656/ER0000.sl2");
        assert!(starts_in(&f, PCWSTR(a.as_ptr())));
        assert!(starts_in(&f, PCWSTR(b.as_ptr())));
    }

    #[test]
    fn other_and_short_paths_are_not_in_the_folder() {
        let f = folder();
        let other = wide(r"C:\Games\ELDEN RING\Game\data0.bdt");
        let short = wide(r"C:\Users");
        assert!(!starts_in(&f, PCWSTR(other.as_ptr())));
        assert!(!starts_in(&f, PCWSTR(short.as_ptr())));
        assert!(!starts_in(&f, PCWSTR::null()));
    }

    #[test]
    fn saves_are_sl2_files_and_their_copies() {
        let f = folder();
        let dir = r"C:\Users\Pilot\AppData\Roaming\EldenRing\7656\";
        assert!(is_save_in(&f, &format!("{dir}ER0000.sl2")));
        assert!(is_save_in(&f, &format!("{dir}ER0000.SL2.bak")));
        assert!(!is_save_in(&f, r"C:\Users\Pilot\AppData\Roaming\EldenRing\GraphicsConfig.xml"));
        assert!(!is_save_in(&f, r"D:\Backups\ER0000.sl2"), "not in the save folder");
        assert!(in_folder(&f, &format!("{dir}steam_autocloud.vdf")));
    }

    #[test]
    fn only_writing_access_counts() {
        assert!(writes(GENERIC_WRITE));
        assert!(writes(FILE_APPEND_DATA | 0x8000_0000));
        assert!(writes(DELETE));
        assert!(!writes(0x8000_0000)); // GENERIC_READ
        assert!(!writes(0));
    }

    #[test]
    fn null_paths_read_as_empty() {
        assert_eq!(path(PCWSTR::null()), "");
        let w = wide("ER0000.sl2");
        assert_eq!(path(PCWSTR(w.as_ptr())), "ER0000.sl2");
    }

    #[test]
    fn hooks_called_from_a_hook_pass_through() {
        let call = || guarded(|| 1);
        assert_eq!((guarded(call), call()), (Some(None), Some(1)));
    }

    const DIR: &str = r"C:\Users\Pilot\AppData\Roaming\EldenRing\76561190000000000\";

    #[test]
    fn opening_a_save_to_write_is_held_back_only_in_flight() {
        let f = folder();
        let save = format!("{DIR}ER0000.sl2");
        assert!(holds_create(&f, &save, GENERIC_WRITE, true));
        assert!(!holds_create(&f, &save, GENERIC_WRITE, false));
        assert!(!holds_create(&f, &save, 0x8000_0000, true), "reading");
        assert!(!holds_create(&f, &format!("{DIR}steam_autocloud.vdf"), GENERIC_WRITE, true));
        assert!(holds_create(&f, &format!("{DIR}ER0000.sl2.bak"), FILE_WRITE_DATA, true));
    }

    #[test]
    fn moves_and_replaces_of_a_save_are_held_back_either_way() {
        let f = folder();
        let (save, tmp) = (format!("{DIR}ER0000.sl2"), format!("{DIR}ER0000.tmp"));
        assert_eq!(holds_pair(&f, &tmp, &save, false, true), (true, true));
        assert_eq!(holds_pair(&f, &save, &tmp, false, true), (true, true));
        assert_eq!(holds_pair(&f, &tmp, &save, false, false), (true, false));
        // Moves elsewhere are none of the mod's business.
        assert_eq!(holds_pair(&f, r"C:\a.txt", r"C:\b.txt", false, true), (false, false));
        // Moving a save out of the folder (a backup tool) is still held.
        assert_eq!(holds_pair(&f, &save, r"D:\Backups\ER0000.sl2", false, true), (true, true));
    }

    #[test]
    fn a_copy_is_held_back_only_onto_a_save() {
        let f = folder();
        let save = format!("{DIR}ER0000.sl2");
        assert_eq!(holds_pair(&f, &save, &format!("{DIR}ER0000.sl2.bak"), true, true), (true, true));
        assert_eq!(holds_pair(&f, &save, r"D:\Backups\copy.txt", true, true), (true, false));
        assert_eq!(holds_pair(&f, &save, &format!("{DIR}MyRun"), true, true), (true, true), "a save by another name");
        assert_eq!(holds_pair(&f, r"D:\Backups\ER0000.sl2", &save, true, true), (true, true));
    }

    #[test]
    fn calls_are_logged_at_first_and_always_when_they_matter() {
        assert!(logs(0, false, false));
        assert!(logs(199, false, false));
        assert!(!logs(200, false, false));
        assert!(logs(5000, true, false));
        assert!(logs(5000, false, true));
    }
}
