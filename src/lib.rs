//! libfpv for ELDEN RING: fly a Betaflight-flown FPV drone through the
//! Lands Between with a real radio, then land and carry on as the character.
//!
//! Loaded by Mod Engine 3 (`[[natives]]`) or 2 (`external_dlls`), offline only. See README.md and
//! docs/DESIGN.md.

pub mod audio;
pub mod blasts;
pub mod ciphers;
#[cfg(feature = "debug-tools")]
pub mod acro;
#[cfg(feature = "debug-tools")]
pub mod autotest;
pub mod config;
pub mod dinput;
pub mod drone3d;
pub mod flight;
pub mod fpv;
pub mod game;
#[cfg(feature = "debug-tools")]
pub mod frames;
#[cfg(feature = "debug-tools")]
pub mod heap;
#[cfg(feature = "debug-tools")]
pub mod memory;
#[cfg(feature = "debug-tools")]
#[global_allocator]
static MEMORY: memory::Counting = memory::Counting;
pub mod input;
pub mod log;
pub mod maps;
pub mod mesh;
pub mod msb;
pub mod saves;
pub mod shapes;
pub mod springs;
pub mod pilot;
pub mod pinned;
pub mod prompts;
pub mod render;
pub mod replay;
pub mod rooms;
pub mod rays;
pub mod shared;
pub mod video;
#[cfg(feature = "debug-tools")]
pub mod watch;
pub mod legacy;
pub mod water;
pub mod world;
#[cfg(all(test, feature = "debug-tools"))]
mod collision_lab;
#[cfg(all(test, feature = "debug-tools"))]
mod acro_lab;
#[cfg(test)]
mod testing;

pub mod build_info {
    include!(concat!(env!("OUT_DIR"), "/build_info.rs"));
}

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use eldenring::cs::{CSTaskGroupIndex, CSTaskImp};
use eldenring::fd4::FD4TaskData;
use fromsoftware_shared::SharedTaskImpExt;
use windows::Win32::Foundation::HMODULE;
#[cfg(test)]
use windows::Win32::Foundation::HWND;
use windows::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW};

static MODULE: OnceLock<usize> = OnceLock::new();

/// The folder this DLL was loaded from.
pub fn mod_dir() -> PathBuf {
    let h = HMODULE(*MODULE.get().unwrap_or(&0) as *mut _);
    let p = module_file(Some(h)).unwrap_or_default();
    p.parent().map(|p| p.to_path_buf()).unwrap_or_default()
}

/// The file of module `h` (None: the game's exe), however long its path
/// (a game installed deeper than MAX_PATH: Windows' paths are at most
/// 32767 characters).
fn module_file(h: Option<HMODULE>) -> Option<PathBuf> {
    let mut buf = vec![0u16; 32768];
    let n = unsafe { GetModuleFileNameW(h, &mut buf) } as usize;
    (n > 0).then(|| PathBuf::from(String::from_utf16_lossy(&buf[..n])))
}

#[unsafe(no_mangle)]
#[allow(non_snake_case)]
/// # Safety
/// Called by the Windows loader.
pub unsafe extern "system" fn DllMain(hmodule: HMODULE, reason: u32, _reserved: *mut std::ffi::c_void) -> i32 {
    const DLL_PROCESS_ATTACH: u32 = 1;
    const DLL_PROCESS_DETACH: u32 = 0;
    match reason {
        DLL_PROCESS_ATTACH => {
            let _ = MODULE.set(hmodule.0 as usize);
            // Here, before the thread that loads the mod goes on to open the
            // game's archives (the boot's own thread could come too late).
            let me3 = unsafe { GetModuleHandleW(windows::core::w!("me3_mod_host.dll")) }.is_ok();
            if let Some(done) = make_me3_cache(me3, std::env::var_os("LOCALAPPDATA")) {
                let _ = ME3_CACHE.set(done);
            }
            // Never touch the game from DllMain's thread: boot on our own.
            let _ = spawn_boot(boot);
        }
        DLL_PROCESS_DETACH => {
            audio::stop();
        }
        _ => {}
    }
    1
}

/// What `make_me3_cache` did, for the log (there is none yet at the load).
static ME3_CACHE: OnceLock<String> = OnceLock::new();

/// Mod Engine 3 0.14.0 no longer makes the folder it caches the game's archive
/// headers in (0.13.0 did), and without it the game crashes some seconds into
/// its start. Made here if Mod Engine 3 loaded the mod (`me3`) and it isn't
/// there; one that is there is left alone. `local`: %LOCALAPPDATA%.
fn make_me3_cache(me3: bool, local: Option<std::ffi::OsString>) -> Option<String> {
    let dir = PathBuf::from(local.filter(|_| me3)?).join("garyttierney\\me3\\cache");
    if !dir.is_absolute() || dir.exists() {
        return None;
    }
    Some(match std::fs::create_dir_all(&dir) {
        Ok(()) => format!("Mod Engine 3's cache folder was missing: made {}", dir.display()),
        Err(e) => format!("Mod Engine 3's cache folder is missing, and the game may crash without it; not made: {e} ({})", dir.display()),
    })
}

/// The boot thread: `boot` on a thread of its own (DllMain's must not wait
/// on the game), a panic in it logged.
fn spawn_boot(boot: fn()) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name("libfpv-eldenring-boot".into()).spawn(move || guarded(boot))
}

fn guarded(boot: fn()) {
    if std::panic::catch_unwind(boot).is_err() {
        log::write_line("boot panicked; the mod is inactive");
    }
}

fn exe_version() -> Option<String> {
    file_version(&module_file(None)?)
}

/// A file's version from its version resource ("a.b.c.d"), if it has one.
fn file_version(file: &std::path::Path) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
    };
    use windows::core::{PCWSTR, w};
    let path: Vec<u16> = file.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let size = unsafe { GetFileVersionInfoSizeW(PCWSTR(path.as_ptr()), None) };
    if size == 0 {
        return None;
    }
    let mut data = vec![0u8; size as usize];
    unsafe { GetFileVersionInfoW(PCWSTR(path.as_ptr()), None, size, data.as_mut_ptr() as *mut _) }.ok()?;
    let mut p: *mut std::ffi::c_void = std::ptr::null_mut();
    let mut len = 0u32;
    let found = unsafe { VerQueryValueW(data.as_ptr() as *const _, w!("\\"), &mut p, &mut len) }.as_bool();
    if !found || p.is_null() || (len as usize) < std::mem::size_of::<VS_FIXEDFILEINFO>() {
        return None;
    }
    let fi = unsafe { &*(p as *const VS_FIXEDFILEINFO) };
    Some(version_text(fi.dwFileVersionMS, fi.dwFileVersionLS))
}

/// A file version (VS_FIXEDFILEINFO's two words) as "a.b.c.d".
fn version_text(ms: u32, ls: u32) -> String {
    format!("{}.{}.{}.{}", ms >> 16, ms & 0xffff, ls >> 16, ls & 0xffff)
}

/// This build's addresses are for the game version `exe`.
fn supported(exe: &str) -> bool {
    SUPPORTED_EXE.contains(&exe)
}

/// Game versions this build's addresses are for (fromsoftware-rs's RVA
/// tables at the pinned revision).
const SUPPORTED_EXE: &[&str] = &["2.7.2.0", "2.7.2.1"];
/// The same as the game's title screen has it.
const SUPPORTED_GAME: &str = "1.17.2";

/// The mod's page: the About tab's link, and where its updates are.
pub const HOST_URL: &str = "https://github.com/ecmjohnson/elden-ring-fpv";

/// What the player is told when this build isn't for the game's version
/// (`exe`; None: it can't be read) and the mod stays inactive: F8 and F9 would
/// do nothing, with the reason in the log only. None: the mod runs, or
/// `program`, which loaded it, isn't the game.
fn refusal(program: Option<PathBuf>, exe: Option<&str>) -> Option<String> {
    let game = program?.file_name()?.eq_ignore_ascii_case("eldenring.exe");
    if !game || exe.is_some_and(supported) {
        return None;
    }
    let numbers = |v: &str| v.split('.').map(|n| n.parse::<u32>().ok()).collect::<Option<Vec<_>>>();
    let older = exe.and_then(numbers).is_some_and(|v| Some(v) < numbers(SUPPORTED_EXE[0]));
    let yours = exe.map_or("the version of yours can't be read".to_string(), |v| format!("yours is {v}"));
    let next = if older {
        "Your game is the older one: update it to fly with this version of the mod.".to_string()
    } else {
        format!("Look for an update of the mod:\n{HOST_URL}/releases")
    };
    Some(format!(
        "The drone mod is switched off: this version of it doesn't work with your version of the game. \
         F8 and F9 do nothing; you can play on without it.\n\n\
         It is made for Elden Ring {SUPPORTED_GAME} (eldenring.exe {}); {yours}.\n\n{next}",
        SUPPORTED_EXE.join(" or ")
    ))
}

/// The title of the mod's own message box.
const TITLE: windows::core::PCWSTR = windows::core::w!("libfpv for ELDEN RING");

/// Tells the player, in a message box: the mod draws nothing of its own then.
/// Returns once it is closed; the game goes on meanwhile.
fn tell(text: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONWARNING, MB_OK, MB_SETFOREGROUND, MB_TOPMOST, MessageBoxW};
    let text = windows::core::HSTRING::from(text);
    if unsafe { MessageBoxW(None, &text, TITLE, MB_OK | MB_ICONWARNING | MB_SETFOREGROUND | MB_TOPMOST) }.0 == 0 {
        log!("the player couldn't be told: {}", windows::core::Error::from_win32());
    }
}

fn boot() {
    let dir = mod_dir();
    log::init(&dir);
    if let Some(done) = ME3_CACHE.get() {
        log!("{done}");
    }
    let cfg = config::load(&dir).clone();
    let exe = exe_version();
    let Some(api) = start(&dir, &cfg, exe.clone(), fpv::load) else {
        // On this thread, which has nothing more to do.
        if let Some(text) = refusal(module_file(None), exe.as_deref()) {
            tell(&text);
        }
        return;
    };

    // The tasks live as long as the game: their handles are never dropped.
    let tasks = CSTaskImp::wait_for_instance(Duration::from_secs(600))
        .map(|list| move |group, task| std::mem::forget(list.run_recurring(task, group)));
    enter(tasks, &dir, &cfg, api, &GAME_HOOKS);
}

/// The boot once the game's task list is there (`tasks`: what adds a task to
/// it; an error when it never came up).
fn enter<E: std::fmt::Debug>(
    tasks: Result<impl FnMut(CSTaskGroupIndex, GameTask), E>,
    dir: &std::path::Path,
    cfg: &config::Config,
    api: Option<&'static fpv::Api>,
    hooks: &Hooks,
) {
    match tasks {
        Ok(add) => {
            log!("CSTask ready");
            register_tasks(add);
            install_hooks(dir, cfg, api, hooks);
        }
        Err(e) => log!("CSTask never came up: {e:?}"),
    }
}

/// The detours the mod makes once the game's tasks run.
struct Hooks {
    cursor: fn() -> Result<(), String>,
    dinput: fn() -> Result<(), String>,
    saves: fn(&std::path::Path) -> Result<(), String>,
    render: fn(Option<&'static fpv::Api>) -> Result<(), String>,
}

const GAME_HOOKS: Hooks = Hooks { cursor: input::install_cursor_hooks, dinput: dinput::install, saves: saves::install, render: render::install };

/// Installs `hooks` (the renderer's only with `render` in the ini); each
/// one that fails is logged and the others go on.
fn install_hooks(dir: &std::path::Path, cfg: &config::Config, api: Option<&'static fpv::Api>, hooks: &Hooks) {
    if let Err(e) = (hooks.cursor)() {
        log!("cursor hooks not installed: {e}");
    }
    match (hooks.dinput)() {
        Ok(()) => log!("dinput: the game's device reads are detoured"),
        Err(e) => log!("dinput hooks not installed: {e}"),
    }
    if let Err(e) = (hooks.saves)(dir) {
        log!("save hooks not installed (the game saves during flights): {e}");
    }
    if cfg.render {
        if let Err(e) = (hooks.render)(api) {
            log!("render hook not installed: {e}");
        }
    }
    log!("boot done");
}

/// The boot up to the game's tasks, with the log and the ini read: the game
/// version (`exe`, None when it can't be read) and libfpv.dll from `dir`
/// (by `load`), then the mod's shared state and flight. None: the
/// mod stays inactive (a game version this build isn't for); else libfpv,
/// if it loaded.
fn start(
    dir: &std::path::Path,
    cfg: &config::Config,
    exe: Option<String>,
    load: fn(&std::path::Path) -> Result<&'static fpv::Api, String>,
) -> Option<Option<&'static fpv::Api>> {
    log!("libfpv for ELDEN RING {} starting from {}", build_info::MOD_BUILD, dir.display());
    log!("config: {cfg:?}");
    #[cfg(feature = "debug-tools")]
    heap::start(dir);
    // Test builds: libfpv's collision view on from the start. libfpv reads
    // it from the process environment as it makes its overlay, at the
    // render thread's first overlay call.
    #[cfg(feature = "debug-tools")]
    if !cfg.collision_view.is_empty() {
        let v: Vec<u16> = cfg.collision_view.encode_utf16().chain([0]).collect();
        let set = unsafe {
            windows::Win32::System::Environment::SetEnvironmentVariableW(windows::core::w!("LIBFPV_COLLISION_VIEW"), windows::core::PCWSTR(v.as_ptr()))
        };
        log!("collision view: {} from the start ({set:?})", cfg.collision_view);
    }
    let exe = exe.unwrap_or(String::from("unknown"));
    log!("eldenring.exe {exe}");
    if !supported(&exe) {
        log!(
            "This build supports eldenring.exe {} only; the game is {exe}. The mod stays inactive: \
             look for an update of the mod for this game version.",
            SUPPORTED_EXE.join(" / ")
        );
        return None;
    }
    // Before the game opens its first encrypted file.
    ciphers::install();
    prompts::install();
    // libfpv's struct layout is checked as the mod is built (fpv.rs).
    let api = match load(dir) {
        Ok(api) => {
            let v = fpv::cstr(unsafe { (api.fpv_version_string)() });
            log!("libfpv.dll loaded: {v}");
            #[cfg(feature = "debug-tools")]
            memory::watch_libfpv();
            if v != fpv::VERSION_STRING {
                log!("libfpv.dll is {v}, the mod was built for {}: copy that version's files (tools\\deploy.ps1)", fpv::VERSION_STRING);
            }
            Some(api)
        }
        Err(e) => {
            log!("libfpv not available: {e}");
            None
        }
    };
    shared::init();
    flight::init(dir.to_path_buf(), api);
    Some(api)
}

/// What the mod runs in the game's frame: the task group, the task's name
/// in the log, and what it does on the mod (given the frame's time step).
type Task = (CSTaskGroupIndex, &'static str, fn(&mut flight::Mod, f32));

const TASKS: [Task; 7] = [
    (CSTaskGroupIndex::SystemStep, "input", |m, _| m.task_input()),
    (CSTaskGroupIndex::GameMan, "post-shift", |m, _| m.task_post_shift()),
    (CSTaskGroupIndex::ChrIns_PrePhysics, "input2", |m, _| m.task_input()),
    (CSTaskGroupIndex::ChrIns_PreBehaviorSafe, "pre-behavior", |m, _| m.task_pre_behavior()),
    (CSTaskGroupIndex::ChrIns_PreClothSafe, "main", |m, dt| m.task_main(dt)),
    (CSTaskGroupIndex::DrawParamUpdate, "after-camera", |m, _| m.task_after_camera()),
    (CSTaskGroupIndex::SoundPlayLimitterUpdate, "pre-shift", |m, _| m.task_pre_shift()),
];

/// One task's run in a frame `dt` seconds long.
fn run_task(name: &'static str, task: fn(&mut flight::Mod, f32), dt: f32) {
    #[cfg(feature = "debug-tools")]
    let _t = frames::timed(name);
    flight::with_mod(name, |m| task(m, dt));
}

/// What the game runs for a task each frame.
type GameTask = Box<dyn FnMut(&FD4TaskData) + Send>;

/// Hands each of the mod's tasks to `register` (the game's task list) with
/// its group.
fn register_tasks(mut register: impl FnMut(CSTaskGroupIndex, GameTask)) {
    for &(group, name, task) in &TASKS {
        register(group, Box::new(move |d: &FD4TaskData| run_task(name, task, d.delta_time.time)));
    }
    log!("{} game tasks registered", TASKS.len());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_task_runs_on_the_mod_in_its_own_group() {
        let _g = crate::testing::globals();
        crate::shared::init();
        flight::init(crate::testing::temp_dir("lib-tasks"), None);
        crate::log::take_lines();
        for (_, name, task) in TASKS {
            run_task(name, task, 1.0 / 60.0);
        }
        assert!(!crate::log::take_lines().join("\n").contains("panic"));
        let groups: Vec<String> = TASKS.iter().map(|t| format!("{:?}", t.0)).collect();
        let names: std::collections::HashSet<&str> = TASKS.iter().map(|t| t.1).collect();
        assert_eq!((groups.iter().collect::<std::collections::HashSet<_>>().len(), names.len()), (7, 7));
    }

    #[test]
    fn unloading_the_dll_stops_the_audio_and_other_calls_do_nothing() {
        for reason in [0, 2, 3] {
            assert_eq!(unsafe { DllMain(HMODULE::default(), reason, std::ptr::null_mut()) }, 1);
        }
        assert!(mod_dir().join("..").exists());
    }

    #[test]
    fn versions_read_as_four_numbers() {
        assert_eq!(version_text((2 << 16) | 7, 2 << 16), "2.7.2.0");
        assert_eq!(version_text(0, 0), "0.0.0.0");
        assert_eq!(version_text(0xffff_ffff, 0x0001_0002), "65535.65535.1.2");
    }

    #[test]
    fn the_supported_game_versions() {
        assert!(supported("2.7.2.0"));
        assert!(supported("2.7.2.1"));
    }

    #[test]
    fn other_game_versions_are_refused() {
        for v in ["2.6.0.0", "2.7.3.0", "unknown", ""] {
            assert!(!supported(v), "{v}");
        }
    }

    #[test]
    fn the_mod_folder_is_where_the_module_is() {
        // In tests the module is the test executable.
        let exe = std::env::current_exe().unwrap();
        assert_eq!(mod_dir(), exe.parent().unwrap());
    }

    #[test]
    fn the_games_version_is_its_executables() {
        assert_eq!(exe_version(), file_version(&std::env::current_exe().unwrap()));
    }

    #[test]
    fn another_game_version_leaves_the_mod_inactive() {
        let _g = crate::testing::globals();
        let dir = crate::testing::temp_dir("lib-start-version");
        for (exe, shown) in [(Some("2.6.1.0".to_string()), "2.6.1.0"), (None, "unknown")] {
            crate::log::take_lines();
            assert!(start(&dir, &config::Config::default(), exe, fpv::load).is_none());
            let log = crate::log::take_lines().join("\n");
            assert!(log.contains("starting from") && log.contains(&format!("eldenring.exe {shown}")), "{log}");
            assert!(log.contains("supports eldenring.exe 2.7.2.0 / 2.7.2.1 only; the game is"), "{log}");
            assert!(!log.contains("libfpv.dll") && !log.contains("libfpv not available"), "libfpv is never loaded: {log}");
        }
    }

    #[test]
    fn the_player_is_told_of_a_game_version_the_mod_isnt_for() {
        let said = |program: &str, exe: Option<&str>| refusal(Some(program.into()), exe);
        let game = "D:\\Games\\ELDEN RING\\Game\\eldenring.exe";
        // A newer game: the mod needs an update.
        let text = said(game, Some("2.8.0.0")).unwrap();
        assert!(text.contains("made for Elden Ring 1.17.2 (eldenring.exe 2.7.2.0 or 2.7.2.1); yours is 2.8.0.0."), "{text}");
        assert!(text.ends_with("Look for an update of the mod:\nhttps://github.com/ecmjohnson/elden-ring-fpv/releases"), "{text}");
        assert!(text.contains("F8 and F9 do nothing") && text.contains("switched off"));
        // By the numbers, not the letters.
        assert!(said(game, Some("2.10.0.0")).unwrap().contains("Look for an update of the mod"));
        // An older one: the game does.
        for exe in ["2.6.2.0", "2.7.1.9", "1.9.0.0"] {
            let text = said(game, Some(exe)).unwrap();
            assert!(text.contains(&format!("yours is {exe}.")) && text.ends_with("update it to fly with this version of the mod."), "{text}");
        }
        let text = said("ELDENRING.EXE", None).unwrap();
        assert!(text.contains("the version of yours can't be read") && text.contains("Look for an update of the mod"), "{text}");
        // The mod runs: nothing to say.
        for exe in SUPPORTED_EXE {
            assert_eq!(said(game, Some(exe)), None);
        }
        // Another program that loads the DLL is left in peace.
        for other in ["C:\\tools\\me3-launcher.exe", "eldenring.exe.bak", "C:\\"] {
            assert_eq!(said(other, Some("2.8.0.0")), None, "{other}");
        }
        assert_eq!(refusal(None, None), None);
        assert_eq!(refusal(Some(std::env::current_exe().unwrap()), None), None, "these tests show no box");
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn CreateDesktopW(name: *const u16, device: *const u16, mode: *const u8, flags: u32, access: u32, security: *const u8) -> usize;
        fn SetThreadDesktop(desktop: usize) -> i32;
        fn EnumDesktopWindows(desktop: usize, each: unsafe extern "system" fn(HWND, *mut u8) -> i32, all: *mut u8) -> i32;
    }

    unsafe extern "system" fn keep(w: HWND, all: *mut u8) -> i32 {
        unsafe { &mut *(all as *mut Vec<usize>) }.push(w.0 as usize);
        1
    }

    /// The box itself, on a desktop of its own that is never on the screen.
    #[test]
    fn the_message_box_shows_its_text_until_it_is_closed() {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{GW_CHILD, GW_HWNDNEXT, GetWindow, GetWindowTextW, PostMessageW, WM_CLOSE};
        let name: Vec<u16> = format!("libfpv-test-{}\0", std::process::id()).encode_utf16().collect();
        let desktop = unsafe { CreateDesktopW(name.as_ptr(), std::ptr::null(), std::ptr::null(), 0, 0x1000_0000, std::ptr::null()) };
        if desktop == 0 {
            println!("no desktop of its own here: skipped");
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let closed = tx.clone();
        std::thread::spawn(move || {
            assert!(unsafe { SetThreadDesktop(desktop) } != 0);
            tell("Two lines\nfor the player");
            closed.send(Vec::new()).unwrap();
        });
        // Reads the box, and closes it until it is gone (it may not take the
        // first word, as it is being made).
        std::thread::spawn(move || {
            assert!(unsafe { SetThreadDesktop(desktop) } != 0);
            let text = |w: HWND| {
                let mut b = [0u16; 256];
                let n = unsafe { GetWindowTextW(w, &mut b) } as usize;
                String::from_utf16_lossy(&b[..n])
            };
            for _ in 0..200 {
                let mut all = Vec::new();
                unsafe { EnumDesktopWindows(desktop, keep, &mut all as *mut Vec<usize> as *mut u8) };
                if let Some(w) = all.into_iter().map(|w| HWND(w as *mut _)).find(|w| text(*w) == unsafe { TITLE.to_string() }.unwrap()) {
                    let mut parts = Vec::new();
                    let mut part = unsafe { GetWindow(w, GW_CHILD) };
                    while let Ok(p) = part {
                        parts.push(text(p));
                        part = unsafe { GetWindow(p, GW_HWNDNEXT) };
                    }
                    // (Its text is there once the box is made.)
                    if parts.iter().any(|p| !p.is_empty()) {
                        let _ = tx.send(parts);
                        let _ = unsafe { PostMessageW(Some(w), WM_CLOSE, WPARAM(0), LPARAM(0)) };
                    }
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let next = || rx.recv_timeout(Duration::from_secs(15)).expect("the box comes up, and goes");
        let parts = next();
        assert!(parts.iter().any(|p| p == "Two lines\nfor the player"), "{parts:?}");
        while !next().is_empty() {}
    }

    #[test]
    fn without_libfpv_the_mod_starts_and_says_why() {
        let _g = crate::testing::globals();
        let dir = crate::testing::temp_dir("lib-start-no-libfpv");
        crate::log::take_lines();
        assert!(matches!(start(&dir, &config::Config::default(), Some("2.7.2.0".into()), fpv::load), Some(None)));
        let log = crate::log::take_lines().join("\n");
        assert!(log.contains("libfpv not available:") && log.contains("libfpv.dll is missing"), "{log}");
        // The flight is there, without libfpv: its tasks run.
        let mut ran = false;
        flight::with_mod("test", |_| ran = true);
        assert!(ran);
    }

    #[test]
    fn a_libfpv_dll_that_isnt_one_is_not_loaded() {
        let _g = crate::testing::globals();
        let dir = crate::testing::temp_dir("lib-start-bad-libfpv");
        std::fs::write(dir.join("libfpv.dll"), b"not a DLL").unwrap();
        crate::log::take_lines();
        assert!(matches!(start(&dir, &config::Config::default(), Some("2.7.2.1".into()), fpv::load), Some(None)));
        let log = crate::log::take_lines().join("\n");
        assert!(log.contains("libfpv not available: LoadLibraryExW(") && log.contains("failed"), "{log}");
    }

    unsafe extern "C" fn this_version() -> *const std::ffi::c_char {
        static V: std::sync::OnceLock<std::ffi::CString> = std::sync::OnceLock::new();
        V.get_or_init(|| std::ffi::CString::new(fpv::VERSION_STRING).unwrap()).as_ptr()
    }

    unsafe extern "C" fn old_version() -> *const std::ffi::c_char {
        c"1.9.1".as_ptr()
    }

    fn loads_this_version(_dir: &std::path::Path) -> Result<&'static fpv::Api, String> {
        let mut api = fpv::Api::stub();
        api.fpv_version_string = this_version;
        Ok(Box::leak(Box::new(api)))
    }

    fn loads_an_old_version(_dir: &std::path::Path) -> Result<&'static fpv::Api, String> {
        let mut api = fpv::Api::stub();
        api.fpv_version_string = old_version;
        Ok(Box::leak(Box::new(api)))
    }

    #[test]
    fn with_libfpv_loaded_the_flight_has_it_and_another_version_is_named() {
        let _g = crate::testing::globals();
        let dir = crate::testing::temp_dir("lib-start-libfpv");
        crate::log::take_lines();
        let api = start(&dir, &config::Config::default(), Some("2.7.2.0".into()), loads_this_version).unwrap().unwrap();
        let log = crate::log::take_lines().join("\n");
        assert!(log.contains(&format!("libfpv.dll loaded: {}", fpv::VERSION_STRING)) && !log.contains("the mod was built for"), "{log}");
        let mut given = None;
        flight::with_mod("test", |m| given = m.api.map(|a| a as *const fpv::Api));
        assert_eq!(given, Some(api as *const fpv::Api), "the flight flies with it");
        start(&dir, &config::Config::default(), Some("2.7.2.0".into()), loads_an_old_version).unwrap().unwrap();
        let log = crate::log::take_lines().join("\n");
        assert!(log.contains(&format!("libfpv.dll is 1.9.1, the mod was built for {}", fpv::VERSION_STRING)), "{log}");
        flight::init(dir, None);
    }

    #[cfg(feature = "debug-tools")]
    #[test]
    fn test_builds_set_libfpvs_collision_view_from_the_ini() {
        let _g = crate::testing::globals();
        let dir = crate::testing::temp_dir("lib-start-collision");
        let cfg = config::Config { collision_view: "2".into(), ..Default::default() };
        crate::log::take_lines();
        start(&dir, &cfg, Some("2.7.2.0".into()), fpv::load);
        assert_eq!(std::env::var("LIBFPV_COLLISION_VIEW").as_deref(), Ok("2"));
        assert!(crate::log::take_lines().iter().any(|l| l.starts_with("collision view: 2 from the start")));
        unsafe { std::env::remove_var("LIBFPV_COLLISION_VIEW") };
    }

    fn fails() -> Result<(), String> {
        Err("no".into())
    }
    fn fails_in(_dir: &std::path::Path) -> Result<(), String> {
        Err("no folder".into())
    }
    fn fails_with(_api: Option<&'static fpv::Api>) -> Result<(), String> {
        Err("no D3D12".into())
    }
    fn works() -> Result<(), String> {
        Ok(())
    }
    fn works_in(_dir: &std::path::Path) -> Result<(), String> {
        Ok(())
    }
    fn works_with(_api: Option<&'static fpv::Api>) -> Result<(), String> {
        Ok(())
    }

    #[test]
    fn each_hook_that_fails_is_logged_and_the_others_still_go_in() {
        let dir = std::path::Path::new(".");
        let failing = Hooks { cursor: fails, dinput: fails, saves: fails_in, render: fails_with };
        crate::log::take_lines();
        install_hooks(dir, &config::Config::default(), None, &failing);
        assert_eq!(
            crate::log::take_lines(),
            [
                "cursor hooks not installed: no",
                "dinput hooks not installed: no",
                "save hooks not installed (the game saves during flights): no folder",
                "render hook not installed: no D3D12",
                "boot done",
            ]
        );
        // The renderer only with `render` in the ini.
        install_hooks(dir, &config::Config { render: false, ..Default::default() }, None, &failing);
        assert!(!crate::log::take_lines().iter().any(|l| l.contains("render hook")));
        let working = Hooks { cursor: works, dinput: works, saves: works_in, render: works_with };
        install_hooks(dir, &config::Config::default(), None, &working);
        assert_eq!(crate::log::take_lines(), ["dinput: the game's device reads are detoured", "boot done"]);
        assert!(config::Config::default().render, "the renderer by default");
    }

    #[test]
    fn the_boot_ends_with_the_tasks_and_the_hooks_or_with_neither() {
        let (dir, cfg) = (std::path::Path::new("."), config::Config::default());
        let working = Hooks { cursor: works, dinput: works, saves: works_in, render: works_with };
        static ADDED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        fn add(_: CSTaskGroupIndex, _: GameTask) {
            ADDED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        type List = Result<fn(CSTaskGroupIndex, GameTask), &'static str>;
        crate::log::take_lines();
        enter(List::Ok(add), dir, &cfg, None, &working);
        assert_eq!(ADDED.load(std::sync::atomic::Ordering::Relaxed), TASKS.len());
        assert_eq!(crate::log::take_lines(), ["CSTask ready", "7 game tasks registered", "dinput: the game's device reads are detoured", "boot done"]);
        // The game's task list never came up: nothing of the game is touched.
        enter(List::Err("timed out"), dir, &cfg, None, &working);
        assert_eq!(crate::log::take_lines(), ["CSTask never came up: \"timed out\""]);
    }

    #[test]
    fn every_task_is_handed_to_the_game_in_its_group_and_runs_with_the_frames_time() {
        let _g = crate::testing::globals();
        crate::shared::init();
        flight::init(crate::testing::temp_dir("lib-register"), None);
        crate::log::take_lines();
        let mut given: Vec<(CSTaskGroupIndex, GameTask)> = Vec::new();
        register_tasks(|group, task| given.push((group, task)));
        assert_eq!(given.len(), TASKS.len());
        assert!(given.iter().zip(TASKS.iter()).all(|((g, _), t)| format!("{g:?}") == format!("{:?}", t.0)));
        assert_eq!(crate::log::take_lines(), ["7 game tasks registered"]);
        // The game calls them with its frame's data.
        let mut d: FD4TaskData = unsafe { std::mem::zeroed() };
        d.delta_time.time = 1.0 / 30.0;
        for (_, task) in &mut given {
            task(&d);
        }
        assert!(!crate::log::take_lines().join("\n").contains("panic"));
    }

    fn panics() {
        panic!("a boot that fails");
    }

    /// The tests that boot the DLL in a process of its own: they read the
    /// same log, next to the test program, so one at a time.
    static BOOTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn loaded_by_another_program_the_dll_stays_inactive() {
        let _one = BOOTS.lock().unwrap_or_else(|e| e.into_inner());
        crate::testing::alone("tests::alone_the_dll_boots", &[]);
    }

    #[test]
    fn the_release_libfpv_is_loaded_once_for_the_whole_mod() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("bin/libfpv-{}", fpv::VERSION_STRING));
        crate::testing::with_fetched(&dir.join("libfpv.dll"), || crate::testing::alone("tests::alone_libfpv_loads", &[("LIBFPV_TEST_BIN", &dir)]));
    }

    #[test]
    #[ignore = "in a process of its own: the_release_libfpv_is_loaded_once_for_the_whole_mod"]
    fn alone_libfpv_loads() {
        let bin = PathBuf::from(std::env::var("LIBFPV_TEST_BIN").unwrap());
        let dir = crate::testing::temp_dir("lib-real-libfpv");
        assert!(fpv::api().is_none() && fpv::radio_device_name().is_none());
        let api = start(&bin, &config::Config::default(), Some("2.7.2.0".into()), fpv::load).unwrap().unwrap();
        let log = crate::log::take_lines();
        assert!(log.contains(&format!("libfpv.dll loaded: {}", fpv::VERSION_STRING)), "{log:?}");
        assert!(std::ptr::eq(fpv::api().unwrap(), api));
        // Loaded: the same from any folder.
        assert!(std::ptr::eq(fpv::load(&dir).unwrap(), api));
        // Not started: it reads no radio.
        assert_eq!(fpv::radio_device_name(), None);
        // A device read from here is not libfpv's.
        assert!(!dinput::called_from_libfpv());
    }

    /// The loader's call, as in the game: here in a program that isn't it.
    #[test]
    #[ignore = "in a process of its own: loaded_by_another_program_the_dll_stays_inactive"]
    fn alone_the_dll_boots() {
        let log = mod_dir().join("libfpv_eldenring.log");
        let _ = std::fs::remove_file(&log);
        assert_eq!(unsafe { DllMain(HMODULE::default(), 1, std::ptr::null_mut()) }, 1);
        let mut text = String::new();
        for _ in 0..200 {
            text = std::fs::read_to_string(&log).unwrap_or_default();
            if text.contains("The mod stays inactive") {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(text.contains("starting from") && text.contains("The mod stays inactive"), "{text}");
        assert!(!text.contains("CSTask") && !text.contains("libfpv.dll loaded"), "{text}");
        // The first load's module stays, whatever is loaded after.
        assert_eq!(unsafe { DllMain(HMODULE(8 as *mut _), 2, std::ptr::null_mut()) }, 1);
        assert_eq!(mod_dir(), std::env::current_exe().unwrap().parent().unwrap());
    }

    #[test]
    fn mod_engine_3s_cache_folder_is_made_only_where_it_is_missing() {
        let local = crate::testing::temp_dir("lib-me3-cache");
        let cache = local.join("garyttierney\\me3\\cache");
        let make = |me3| make_me3_cache(me3, Some(local.clone().into_os_string()));
        // Mod Engine 2: nothing of Mod Engine 3's.
        assert_eq!(make(false), None);
        assert!(!local.join("garyttierney").exists());
        let done = make(true).unwrap();
        assert!(cache.is_dir() && done.starts_with("Mod Engine 3's cache folder was missing: made "), "{done}");
        // There: left alone, with what is in it.
        std::fs::write(cache.join("a.bhd.zz"), "kept").unwrap();
        let made = std::fs::metadata(&cache).unwrap().modified().unwrap();
        assert_eq!(make(true), None);
        assert_eq!(std::fs::read_to_string(cache.join("a.bhd.zz")).unwrap(), "kept");
        assert_eq!(std::fs::metadata(&cache).unwrap().modified().unwrap(), made);
        // Only the last part missing, as after a first start that crashed.
        std::fs::remove_dir_all(&cache).unwrap();
        assert!(make(true).is_some() && cache.is_dir());
        // It can't be made: said, and the mod goes on.
        std::fs::remove_dir_all(local.join("garyttierney")).unwrap();
        std::fs::write(local.join("garyttierney"), "a file").unwrap();
        let done = make(true).unwrap();
        assert!(done.contains("not made: "), "{done}");
        // No %LOCALAPPDATA%, or none that is a folder's whole path.
        assert_eq!(make_me3_cache(true, None), None);
        for odd in ["", "somewhere"] {
            assert_eq!(make_me3_cache(true, Some(odd.into())), None);
        }
        assert!(!std::path::Path::new("garyttierney").exists() && !std::path::Path::new("somewhere").exists());
    }

    #[test]
    fn loaded_by_mod_engine_3_the_dll_makes_its_missing_cache_folder() {
        let _one = BOOTS.lock().unwrap_or_else(|e| e.into_inner());
        let local = crate::testing::temp_dir("lib-me3-load");
        crate::testing::alone("tests::alone_under_mod_engine_3", &[("LOCALAPPDATA", &local)]);
    }

    /// The loader's call with a DLL of Mod Engine 3's name in the process.
    #[test]
    #[ignore = "in a process of its own: loaded_by_mod_engine_3_the_dll_makes_its_missing_cache_folder"]
    fn alone_under_mod_engine_3() {
        use windows::Win32::System::LibraryLoader::LoadLibraryW;
        let local = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap());
        let host = local.join("me3_mod_host.dll");
        std::fs::copy("C:\\Windows\\System32\\version.dll", &host).unwrap();
        unsafe { LoadLibraryW(&windows::core::HSTRING::from(host.as_path())) }.unwrap();
        let log = mod_dir().join("libfpv_eldenring.log");
        let _ = std::fs::remove_file(&log);
        assert_eq!(unsafe { DllMain(HMODULE::default(), 1, std::ptr::null_mut()) }, 1);
        assert!(local.join("garyttierney\\me3\\cache").is_dir(), "there as the loader's call returns");
        let mut text = String::new();
        for _ in 0..200 {
            text = std::fs::read_to_string(&log).unwrap_or_default();
            if text.contains("The mod stays inactive") {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(text.contains("Mod Engine 3's cache folder was missing: made "), "{text}");
    }

    static BOOTED_ON: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

    fn notes_its_thread() {
        *BOOTED_ON.lock().unwrap() = std::thread::current().name().map(str::to_string);
    }

    #[test]
    fn the_boot_runs_on_its_own_thread_and_a_panic_in_it_is_logged() {
        spawn_boot(notes_its_thread).unwrap().join().unwrap();
        assert_eq!(BOOTED_ON.lock().unwrap().as_deref(), Some("libfpv-eldenring-boot"));
        crate::log::take_lines();
        guarded(panics);
        assert_eq!(crate::log::take_lines(), ["boot panicked; the mod is inactive"]);
        guarded(notes_its_thread);
        assert!(crate::log::take_lines().is_empty());
    }

    #[test]
    fn module_paths_are_their_files() {
        assert_eq!(module_file(None), Some(std::env::current_exe().unwrap()));
        assert_eq!(module_file(Some(HMODULE(8 as *mut _))), None, "no such module");
    }

    #[test]
    fn file_versions_come_from_the_version_resource() {
        let kernel32 = module_file(Some(unsafe { windows::Win32::System::LibraryLoader::GetModuleHandleW(windows::core::w!("kernel32.dll")) }.unwrap())).unwrap();
        let v = file_version(&kernel32).expect("kernel32.dll has a version");
        assert!(v.split('.').count() == 4 && v.split('.').all(|p| p.parse::<u16>().is_ok()), "{v}");
        let text = crate::testing::temp_dir("lib-version").join("no-version.txt");
        std::fs::write(&text, "no resource here").unwrap();
        assert_eq!(file_version(&text), None);
        assert_eq!(file_version(std::path::Path::new("Z:\\no\\such\\file.exe")), None);
        // One that can't be read is none either.
        for call in ["GetFileVersionInfoW", "VerQueryValueW"] {
            let (v, hit) = crate::testing::faults::failing(&[call], 0, || file_version(&kernel32));
            assert!(v.is_none() && hit.is_some(), "{call}");
        }
        assert!(crate::testing::faults::failing(&["GetModuleFileNameW"], 0, exe_version).0.is_none());
    }

    #[test]
    fn the_build_says_its_build_number_and_commit_but_no_version() {
        let b = build_info::MOD_BUILD;
        assert!(["dev (", "build-"].iter().any(|p| b.starts_with(p)), "{b}");
        assert!(b.contains(build_info::MOD_COMMIT) && b.ends_with("for eldenring.exe 2.7.2.0"), "{b}");
    }
}
