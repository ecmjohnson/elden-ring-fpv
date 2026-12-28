//! The game's DirectInput devices: eldenring.exe reads its keyboard and
//! mouse through dinput8 (it imports DirectInput8Create), and the user32
//! keyboard state (GetKeyboardState, GetKeyState) besides.
//!
//! INTEGRATION.md, "The overlay owns all input while it is open": with only
//! the game's pads blocked (`allow_polling`, flight.rs), a click on the F8
//! overlay still made the character attack. Here the devices themselves
//! report nothing to the game while the overlay wants input, during a
//! flight, and while a key pressed then is still held:
//!
//! - GetDeviceState (the device's state) and GetDeviceData (its buffered
//!   events) of every device are detoured. Mouse movement and the wheel
//!   read as still; keys and buttons as up.
//! - Those methods aren't one function for all devices: the Steam overlay
//!   (gameoverlayrenderer64.dll) wraps DirectInput and gives each kind of
//!   device wrappers of its own, so the mouse's GetDeviceState isn't the
//!   keyboard's (2026-12-19: with only the mouse's detoured, keys typed
//!   into F8 walked the character). The methods of a mouse and a keyboard
//!   of our own are detoured at the start, and those of every device made
//!   later through CreateDevice (the game's, libfpv's joysticks) when it is
//!   made, each distinct function once.
//! - A press the game didn't see takes its release with it: such a key or
//!   button reads as up until it is released, even after the overlay
//!   closed. The release of a press the game did see still goes through,
//!   so nothing stays down in the game.
//! - GetKeyboardState and GetKeyState read every key as up while blocked.
//!
//! Each device the game polls is logged once with its name and type. A
//! radio in USB joystick mode is also a DirectInput joystick ("Keep the
//! radio out of the game's own joystick input"): its buttons read as up and
//! its axes as centred, always.
//!
//! libfpv reads the radio through SDL, built into libfpv.dll, which uses
//! DirectInput in this process too: the same detoured methods, on device
//! objects of its own. A device first read from libfpv.dll (the first
//! return address on the stack outside this DLL) is libfpv's and is left
//! alone; everything else is the game's. Without this the radio read as
//! centred in libfpv as well, and the drone couldn't be flown with it.

use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};

use retour::GenericDetour;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace;
use windows::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleHandleExW, GetModuleHandleW,
    GetProcAddress, LoadLibraryW,
};
use windows::core::{s, w};

use crate::input::locked;
use crate::log;
use crate::shared::{FREE_CAMERA, HOLD_INPUT_BLOCK, MOUSE_LOOK, OVERLAY_WANTS_INPUT};
#[cfg(test)]
use crate::shared::{FLYING, PILOT_VIEW};

type StateFn = unsafe extern "system" fn(*mut c_void, u32, *mut c_void) -> i32;
type DataFn = unsafe extern "system" fn(*mut c_void, u32, *mut u8, *mut u32, u32) -> i32;
type InfoFn = unsafe extern "system" fn(*mut c_void, *mut DevInstance) -> i32;
type CapsFn = unsafe extern "system" fn(*mut c_void, *mut DevCaps) -> i32;
type PropFn = unsafe extern "system" fn(*mut c_void, *const Guid, *mut PropRange) -> i32;
type CreateFn = unsafe extern "system" fn(HMODULE, u32, *const Guid, *mut *mut c_void, *mut c_void) -> i32;
type CreateDeviceFn = unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void, *mut c_void) -> i32;
type ReleaseFn = unsafe extern "system" fn(*mut c_void) -> u32;
type KbStateFn = unsafe extern "system" fn(*mut u8) -> i32;
type KeyStateFn = unsafe extern "system" fn(i32) -> i16;

#[repr(C)]
#[derive(Clone, Copy)]
struct Guid(u32, u16, u16, [u8; 8]);

const IID_DIRECTINPUT8W: Guid = Guid(0xBF79_8031, 0x483A, 0x4DA2, [0xAA, 0x99, 0x5D, 0x64, 0xED, 0x36, 0x97, 0x00]);
const GUID_SYS_MOUSE: Guid = Guid(0x6F1D_2B60, 0xD5A0, 0x11CF, [0xBF, 0xC7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00]);
const GUID_SYS_KEYBOARD: Guid = Guid(0x6F1D_2B61, 0xD5A0, 0x11CF, [0xBF, 0xC7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00]);
/// DIPROP_RANGE is MAKEDIPROP(4): the GUID pointer is the number 4.
const DIPROP_RANGE: usize = 4;
const DIPH_BYOFFSET: u32 = 1;

/// DIDEVICEINSTANCEW
#[repr(C)]
struct DevInstance {
    size: u32,
    instance: Guid,
    product: Guid,
    dev_type: u32,
    instance_name: [u16; 260],
    product_name: [u16; 260],
    ff_driver: Guid,
    usage_page: u16,
    usage: u16,
}

/// DIDEVCAPS
#[repr(C)]
#[derive(Default)]
struct DevCaps {
    size: u32,
    flags: u32,
    dev_type: u32,
    axes: u32,
    buttons: u32,
    povs: u32,
    ff_sample_period: u32,
    ff_min_time_resolution: u32,
    firmware_revision: u32,
    hardware_revision: u32,
    ff_driver_version: u32,
}

/// DIPROPRANGE
#[repr(C)]
#[derive(Default)]
struct PropRange {
    size: u32,
    header_size: u32,
    obj: u32,
    how: u32,
    min: i32,
    max: i32,
}

// IDirectInputDevice8W's vtable.
const VT_RELEASE: usize = 2;
const VT_GET_CAPABILITIES: usize = 3;
const VT_GET_PROPERTY: usize = 5;
const VT_GET_DEVICE_STATE: usize = 9;
const VT_GET_DEVICE_DATA: usize = 10;
const VT_GET_DEVICE_INFO: usize = 15;
// IDirectInput8W's.
const VT_CREATE_DEVICE: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Mouse,
    Keyboard,
    Radio,
    Other,
}

struct Dev {
    kind: Kind,
    /// libfpv's own device (its SDL input): never filtered.
    libfpv: bool,
    /// Keys and buttons (DirectInput offsets) whose press the game didn't see.
    masked: [bool; 256],
    /// Keys and buttons the game was last told are down.
    game_down: [bool; 256],
    /// A radio's axes, centred: (offset, value) for the joystick formats.
    centre: Vec<(usize, i32)>,
    name: String,
    /// When to ask libfpv again whether this device is its radio
    /// (`log::elapsed`).
    look_at: f64,
}

/// How often a device that is nothing in particular is looked at again (s).
const LOOK_AGAIN: f64 = 1.0;

struct Hooks {
    kb_state: GenericDetour<KbStateFn>,
    key_state: GenericDetour<KeyStateFn>,
}
unsafe impl Sync for Hooks {}
unsafe impl Send for Hooks {}

static HOOKS: OnceLock<Hooks> = OnceLock::new();

/// A detour in a static.
struct Slot<T: retour::Function>(GenericDetour<T>);
unsafe impl<T: retour::Function> Sync for Slot<T> {}
unsafe impl<T: retour::Function> Send for Slot<T> {}

/// Distinct GetDeviceState and GetDeviceData functions detoured: each has a
/// slot, and a hook of its own that calls on through that slot.
const SLOTS: usize = 8;
static STATE: [OnceLock<Slot<StateFn>>; SLOTS] = [const { OnceLock::new() }; SLOTS];
static DATA: [OnceLock<Slot<DataFn>>; SLOTS] = [const { OnceLock::new() }; SLOTS];
const STATE_HOOKS: [StateFn; SLOTS] = [
    get_state_hook::<0>,
    get_state_hook::<1>,
    get_state_hook::<2>,
    get_state_hook::<3>,
    get_state_hook::<4>,
    get_state_hook::<5>,
    get_state_hook::<6>,
    get_state_hook::<7>,
];
const DATA_HOOKS: [DataFn; SLOTS] = [
    get_data_hook::<0>,
    get_data_hook::<1>,
    get_data_hook::<2>,
    get_data_hook::<3>,
    get_data_hook::<4>,
    get_data_hook::<5>,
    get_data_hook::<6>,
    get_data_hook::<7>,
];
/// The functions detoured so far (their addresses).
static DETOURED: Mutex<Vec<usize>> = Mutex::new(Vec::new());
static CREATE_DEVICE: OnceLock<Slot<CreateDeviceFn>> = OnceLock::new();

thread_local! {
    /// In a detoured device read on this thread: a wrapper's read calls on
    /// into the function it wraps, which may be detoured too; only the
    /// outermost read filters.
    static IN_READ: Cell<bool> = const { Cell::new(false) };
}

/// Runs a device read with IN_READ set; true if it is the outermost.
fn outermost<R>(read: impl FnOnce() -> R) -> (R, bool) {
    let outer = IN_READ.with(|c| c.replace(true));
    let r = read();
    IN_READ.with(|c| c.set(outer));
    (r, !outer)
}

/// Detours the device's GetDeviceState and GetDeviceData if they aren't yet.
unsafe fn detour_methods(dev: *mut c_void) {
    let mut done = locked(&DETOURED);
    let state = unsafe { vfn(dev, VT_GET_DEVICE_STATE) };
    let data = unsafe { vfn(dev, VT_GET_DEVICE_DATA) };
    if !done.contains(&state) {
        let r = unsafe { detour(&STATE, std::mem::transmute::<usize, StateFn>(state), &STATE_HOOKS) };
        report("GetDeviceState", state, r, &mut done);
    }
    if !done.contains(&data) {
        let r = unsafe { detour(&DATA, std::mem::transmute::<usize, DataFn>(data), &DATA_HOOKS) };
        report("GetDeviceData", data, r, &mut done);
    }
}

fn report(what: &str, addr: usize, r: Result<(), String>, done: &mut Vec<usize>) {
    match r {
        Ok(()) => {
            done.push(addr);
            log!("dinput: {what} at {} detoured", place(addr));
        }
        Err(e) => log!("dinput: {what} at {} not detoured: {e}", place(addr)),
    }
}

/// Detours `target` with the hook of the first free slot. The slot is filled
/// before the detour is on: a read on another thread may come through it at
/// once.
unsafe fn detour<T: retour::HookableWith<T> + Copy>(slots: &[OnceLock<Slot<T>>], target: T, hooks: &[T]) -> Result<(), String> {
    let i = slots.iter().position(|s| s.get().is_none()).ok_or("no slot left")?;
    let d = unsafe { GenericDetour::new(target, hooks[i]) }.map_err(|e| e.to_string())?;
    unsafe { slots[i].get_or_init(|| Slot(d)).0.enable() }.map_err(|e| e.to_string())
}

/// IDirectInput8W::CreateDevice: the new device's reads are detoured.
unsafe extern "system" fn create_device_hook(di: *mut c_void, guid: *const Guid, out: *mut *mut c_void, outer: *mut c_void) -> i32 {
    let hr = unsafe { CREATE_DEVICE.get().unwrap().0.call(di, guid, out, outer) };
    if hr >= 0 && !out.is_null() && !unsafe { *out }.is_null() {
        forget(unsafe { *out });
        unsafe { detour_methods(*out) };
    }
    hr
}

/// An address as module+offset, for the log.
pub(crate) fn place(addr: usize) -> String {
    use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
    let Some(m) = module_of(addr) else { return format!("{addr:#x}") };
    let mut buf = [0u16; 260];
    let len = unsafe { GetModuleFileNameW(Some(m), &mut buf) } as usize;
    let full = String::from_utf16_lossy(&buf[..len]);
    format!("{}+{:#x}", full.rsplit(['\\', '/']).next().unwrap_or("?"), addr - m.0 as usize)
}
static DEVICES: Mutex<Option<HashMap<usize, Dev>>> = Mutex::new(None);

/// The game gets nothing from the keyboard and the mouse now (in the pilot
/// view the character walks: only the overlay and held keys block).
pub fn blocked() -> bool {
    OVERLAY_WANTS_INPUT.load(Ordering::Relaxed) || HOLD_INPUT_BLOCK.load(Ordering::Relaxed) || crate::shared::at_the_drone()
}

unsafe fn vfn(obj: *mut c_void, index: usize) -> usize {
    unsafe {
        let vt = *(obj as *const *const usize);
        *vt.add(index)
    }
}

fn wide(s: &[u16]) -> String {
    let n = s.iter().position(|c| *c == 0).unwrap_or(s.len());
    String::from_utf16_lossy(&s[..n])
}

/// libfpv's own test (client/input/input.cpp, nameLooksLikeRadio).
fn name_looks_like_radio(name: &str) -> bool {
    const WORDS: &[&str] = &[
        "edgetx", "opentx", "radiomaster", "jumper", "frsky", "taranis", "tbs", "tango", "mambo", "crossfire",
        "elrs", "expresslrs", "boxer", "zorro", "tx16", "tx12", "pocket", "betafpv", "literadio", "flysky",
        "fs-i6", "spektrum", "dongle", "simulator", "rc transmitter", "joystick (edgetx)", "radioking",
        "commando",
    ];
    let n = name.to_lowercase();
    WORDS.iter().any(|w| n.contains(w))
}

/// The module an address is in.
fn module_of(addr: usize) -> Option<HMODULE> {
    let mut m = HMODULE::default();
    let flags = GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
    unsafe { GetModuleHandleExW(flags, windows::core::PCWSTR(addr as *const u16), &mut m) }.ok()?;
    Some(m)
}

/// The device method was called from libfpv.dll: the first return address
/// on the stack outside this DLL is in it (the detour jumps to the hook, so
/// that address is the caller's).
pub(crate) fn called_from_libfpv() -> bool {
    let Ok(libfpv) = (unsafe { GetModuleHandleW(w!("libfpv.dll")) }) else { return false };
    let mut frames = [std::ptr::null_mut(); 32];
    let n = unsafe { RtlCaptureStackBackTrace(0, &mut frames, None) } as usize;
    let modules = frames[..n].iter().map(|f| module_of(*f as usize));
    caller(modules, module_of(called_from_libfpv as *const () as usize)) == Some(libfpv)
}

/// The module that called into `ours`, from the stack's modules (innermost
/// first): the first that is another, None when that is code of no module.
fn caller(modules: impl Iterator<Item = Option<HMODULE>>, ours: Option<HMODULE>) -> Option<HMODULE> {
    modules.into_iter().find(|m| m.is_none() || *m != ours).flatten()
}

/// The file name of the module that called into the hook (the first frame
/// outside this DLL), for the input probes.
#[cfg(feature = "debug-tools")]
pub(crate) fn caller_module() -> String {
    use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
    let ours = module_of(caller_module as *const () as usize);
    let mut frames = [std::ptr::null_mut(); 32];
    let n = unsafe { RtlCaptureStackBackTrace(0, &mut frames, None) } as usize;
    for f in &frames[..n] {
        let m = module_of(*f as usize);
        if m.is_some() && m == ours {
            continue;
        }
        let Some(m) = m else { return "?".into() };
        let mut buf = [0u16; 260];
        let len = unsafe { GetModuleFileNameW(Some(m), &mut buf) } as usize;
        let full = String::from_utf16_lossy(&buf[..len]);
        return full.rsplit(['\\', '/']).next().unwrap_or("?").to_string();
    }
    "?".into()
}

/// Debug builds: which input paths the game uses besides DirectInput (the
/// user's radio showed controller prompts in the game outside flights):
/// the HID devices opened (from saves.rs's CreateFileW detour), XInput
/// slots and raw input registrations, each logged once with the caller.
#[cfg(feature = "debug-tools")]
pub(crate) mod probe {
    use super::*;
    use std::collections::HashSet;

    static SEEN: Mutex<Option<HashSet<String>>> = Mutex::new(None);

    pub(crate) fn once(key: String, line: impl FnOnce() -> String) {
        let mut g = SEEN.lock().unwrap();
        if g.get_or_insert_with(HashSet::new).insert(key) {
            drop(g);
            log!("{}", line());
        }
    }

    /// A HID device path opened with CreateFileW.
    pub(crate) fn hid_open(path: &str) {
        let l = path.to_ascii_lowercase();
        if l.starts_with("\\\\?\\hid#") || l.contains("\\hid#") {
            let who = caller_module();
            once(format!("hid {l} {who}"), || format!("input probe: {who} opens HID device {path}"));
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default, PartialEq)]
    struct XState {
        packet: u32,
        buttons: u16,
        lt: u8,
        rt: u8,
        lx: i16,
        ly: i16,
        rx: i16,
        ry: i16,
    }
    type XGetFn = unsafe extern "system" fn(u32, *mut XState) -> u32;
    #[repr(C)]
    struct RawDev {
        usage_page: u16,
        usage: u16,
        flags: u32,
        target: *mut c_void,
    }
    type RegRawFn = unsafe extern "system" fn(*const RawDev, u32, u32) -> i32;

    struct Probes {
        xget: Option<GenericDetour<XGetFn>>,
        reg_raw: Option<GenericDetour<RegRawFn>>,
    }
    unsafe impl Send for Probes {}
    unsafe impl Sync for Probes {}
    static PROBES: OnceLock<Probes> = OnceLock::new();
    static XLAST: Mutex<[Option<(u32, XState)>; 4]> = Mutex::new([None; 4]);

    unsafe extern "system" fn xget_hook(user: u32, st: *mut XState) -> u32 {
        let p = PROBES.get().unwrap();
        let r = unsafe { p.xget.as_ref().unwrap().call(user, st) };
        if (user as usize) < 4 && !st.is_null() {
            let s = if r == 0 { unsafe { *st } } else { XState::default() };
            let mut last = XLAST.lock().unwrap();
            let prev = last[user as usize];
            let changed = prev.is_none_or(|(pr, ps)| pr != r || (r == 0 && (ps.buttons, ps.lx, ps.ly, ps.rx, ps.ry, ps.lt, ps.rt) != (s.buttons, s.lx, s.ly, s.rx, s.ry, s.lt, s.rt)));
            last[user as usize] = Some((r, s));
            drop(last);
            if prev.is_none_or(|(pr, _)| pr != r) {
                let who = caller_module();
                log!("input probe: XInput slot {user} {} (asked by {who})", if r == 0 { "connected" } else { "not connected" });
            } else if changed && r == 0 {
                crate::log_every!(1.0, "input probe: XInput slot {user} input: buttons {:#06x} sticks ({}, {}) ({}, {}) triggers {} {}", s.buttons, s.lx, s.ly, s.rx, s.ry, s.lt, s.rt);
            }
        }
        r
    }

    unsafe extern "system" fn reg_raw_hook(devs: *const RawDev, n: u32, size: u32) -> i32 {
        let p = PROBES.get().unwrap();
        if !devs.is_null() {
            let who = caller_module();
            for i in 0..n as usize {
                let d = unsafe { &*devs.add(i) };
                once(format!("raw {} {} {:#x} {who}", d.usage_page, d.usage, d.flags), || {
                    format!("input probe: {who} registers raw input usage page {:#x} usage {:#x} flags {:#x}", d.usage_page, d.usage, d.flags)
                });
            }
        }
        unsafe { p.reg_raw.as_ref().unwrap().call(devs, n, size) }
    }

    pub(crate) fn install() {
        unsafe {
            let xget = LoadLibraryW(w!("xinput1_4.dll"))
                .ok()
                .and_then(|m| GetProcAddress(m, s!("XInputGetState")))
                .and_then(|f| GenericDetour::new(std::mem::transmute::<_, XGetFn>(f), xget_hook).ok());
            let reg_raw = GetModuleHandleW(w!("user32.dll"))
                .ok()
                .and_then(|m| GetProcAddress(m, s!("RegisterRawInputDevices")))
                .and_then(|f| GenericDetour::new(std::mem::transmute::<_, RegRawFn>(f), reg_raw_hook).ok());
            let p = PROBES.get_or_init(|| Probes { xget, reg_raw });
            if let Some(h) = &p.xget {
                let _ = h.enable();
            }
            if let Some(h) = &p.reg_raw {
                let _ = h.enable();
            }
            log!("input probe: XInputGetState {}, RegisterRawInputDevices {}", p.xget.is_some(), p.reg_raw.is_some());
        }
    }
}

/// What a device is, from its DIDEVICEINSTANCE and capabilities; logged.
/// Not with the devices' lock held: it asks libfpv, which may be waiting
/// for that lock with its own held (it reads its devices through these
/// hooks).
unsafe fn classify(dev: *mut c_void) -> Dev {
    let libfpv = called_from_libfpv();
    let mut info: DevInstance = unsafe { std::mem::zeroed() };
    info.size = std::mem::size_of::<DevInstance>() as u32;
    let get_info: InfoFn = unsafe { std::mem::transmute(vfn(dev, VT_GET_DEVICE_INFO)) };
    let ok = unsafe { get_info(dev, &mut info) } >= 0;
    let name = if ok { wide(&info.product_name) } else { String::new() };
    let ty = info.dev_type;
    let mut caps = DevCaps { size: std::mem::size_of::<DevCaps>() as u32, ..Default::default() };
    let get_caps: CapsFn = unsafe { std::mem::transmute(vfn(dev, VT_GET_CAPABILITIES)) };
    let _ = unsafe { get_caps(dev, &mut caps) };
    // (Its own device is left alone whatever it is; and libfpv reads it
    // with its input lock held, which asking would take again.)
    let kind = kind_of(ty, &name, caps.axes, caps.povs, !libfpv && radio_in_use(&name));
    let mut centre = Vec::new();
    if kind == Kind::Radio {
        // DIJOYSTATE(2): lX lY lZ lRx lRy lRz and two sliders, 4 bytes each.
        let get_prop: PropFn = unsafe { std::mem::transmute(vfn(dev, VT_GET_PROPERTY)) };
        for k in 0..8usize {
            let mut r = PropRange {
                size: std::mem::size_of::<PropRange>() as u32,
                header_size: 16,
                obj: (k * 4) as u32,
                how: DIPH_BYOFFSET,
                ..Default::default()
            };
            if unsafe { get_prop(dev, DIPROP_RANGE as *const Guid, &mut r) } >= 0 {
                centre.push((k * 4, ((r.min as i64 + r.max as i64) / 2) as i32));
            }
        }
    }
    log!(
        "dinput: {} polls {:?} '{}' (type {:#x}, {} axes, {} buttons, {} POVs){}",
        if libfpv { "libfpv" } else { "the game" },
        kind,
        name,
        info.dev_type,
        caps.axes,
        caps.buttons,
        caps.povs,
        if libfpv {
            "; left alone"
        } else if kind == Kind::Radio {
            "; the game never sees it"
        } else {
            ""
        }
    );
    let look_at = crate::log::elapsed() + LOOK_AGAIN;
    Dev { kind, libfpv, masked: [false; 256], game_down: [false; 256], centre, name, look_at }
}

/// What a device is: DI8DEVTYPE_MOUSE 0x12, _KEYBOARD 0x13 by type; a radio
/// by name, as the device libfpv reads (`in_use`), or by its shape (4 axes
/// or more, no POV, not a gamepad 0x15); anything else is left alone.
fn kind_of(dev_type: u32, name: &str, axes: u32, povs: u32, in_use: bool) -> Kind {
    let ty = dev_type & 0xff;
    match ty {
        0x12 => Kind::Mouse,
        0x13 => Kind::Keyboard,
        _ if name_looks_like_radio(name) || in_use => Kind::Radio,
        _ if ty != 0x15 && axes >= 4 && povs == 0 => Kind::Radio,
        _ => Kind::Other,
    }
}

/// The device libfpv reads as the radio right now (the player may map a
/// device after it was first seen).
fn radio_in_use(name: &str) -> bool {
    !name.is_empty() && crate::fpv::radio_device_name().is_some_and(|r| r.eq_ignore_ascii_case(name))
}

/// A device object made: whatever was at its address is gone.
fn forget(dev: *mut c_void) {
    locked(&DEVICES).get_or_insert_default().remove(&(dev as usize));
}

/// `f` on what is known of the device: found out when it is new, and again
/// when the player made it libfpv's radio since.
fn with_dev<R>(dev: *mut c_void, f: impl FnOnce(&mut Dev) -> R) -> R {
    let now = crate::log::elapsed();
    // Its name, if it is to be looked at again.
    let known = locked(&DEVICES).get_or_insert_default().get_mut(&(dev as usize)).map(|d| {
        let look = d.kind == Kind::Other && !d.libfpv && now >= d.look_at;
        if look {
            d.look_at = now + LOOK_AGAIN;
        }
        look.then(|| d.name.clone())
    });
    let fresh = match known {
        None => Some(unsafe { classify(dev) }),
        Some(Some(name)) if radio_in_use(&name) => Some(unsafe { classify(dev) }),
        Some(_) => None,
    };
    let mut g = locked(&DEVICES);
    let map = g.get_or_insert_default();
    if let Some(d) = fresh {
        map.insert(dev as usize, d);
    }
    match map.get_mut(&(dev as usize)) {
        Some(d) => f(d),
        // Forgotten just now (another device made at its address): this read
        // goes as it is, the next one finds out what it is.
        None => f(&mut Dev::unknown()),
    }
}

impl Dev {
    /// Nothing in particular: left alone.
    fn unknown() -> Self {
        Dev { kind: Kind::Other, libfpv: false, masked: [false; 256], game_down: [false; 256], centre: Vec::new(), name: String::new(), look_at: 0.0 }
    }
}

/// Keys or buttons in a state buffer: (first byte, count).
fn buttons_of(kind: Kind, size: u32) -> Option<(usize, usize)> {
    match (kind, size) {
        (Kind::Keyboard, 256) => Some((0, 256)),
        (Kind::Mouse, 16) => Some((12, 4)),   // DIMOUSESTATE
        (Kind::Mouse, 20) => Some((12, 8)),   // DIMOUSESTATE2
        (Kind::Radio, 80) => Some((48, 32)),  // DIJOYSTATE
        (Kind::Radio, 272) => Some((48, 128)), // DIJOYSTATE2
        _ => None,
    }
}

/// A device state buffer (GetDeviceState) as the game may see it: a radio
/// centred with nothing pressed; while `block`, the mouse still and no key
/// or button down; a key pressed during a block stays up for the game until
/// it is released.
fn filter_state(d: &mut Dev, buf: &mut [u8], block: bool) {
    if d.libfpv {
        return;
    }
    if d.kind == Kind::Radio {
        if buf.len() != 80 && buf.len() != 272 {
            return; // not DIJOYSTATE(2): unknown layout, left alone
        }
        // The eight axes and sliders come first (`classify`).
        for (off, v) in &d.centre {
            buf[*off..off + 4].copy_from_slice(&v.to_le_bytes());
        }
        // POVs centred (-1), buttons up
        for p in 0..4 {
            buf[32 + p * 4..36 + p * 4].copy_from_slice(&(-1i32).to_le_bytes());
        }
        buf[48..].fill(0);
        return;
    }
    if d.kind == Kind::Mouse && block && buf.len() >= 12 {
        // A replay's free camera looks around with it (`input::poll`).
        if FREE_CAMERA.load(Ordering::Relaxed) && !OVERLAY_WANTS_INPUT.load(Ordering::Relaxed) {
            for (look, b) in MOUSE_LOOK.iter().zip(buf.as_chunks::<4>().0) {
                look.fetch_add(i32::from_le_bytes(*b), Ordering::Relaxed);
            }
        }
        for b in &mut buf[..12] {
            *b = 0; // lX lY lZ: no movement, no wheel
        }
    }
    let Some((first, n)) = buttons_of(d.kind, buf.len() as u32) else { return };
    for i in 0..n {
        let down = buf[first + i] & 0x80 != 0;
        if !down {
            d.masked[i] = false;
        } else if block && !d.game_down[i] {
            #[cfg(feature = "debug-tools")]
            if !d.masked[i] {
                log!("dinput: {:?} button {i:#x} held back from the game", d.kind);
            }
            d.masked[i] = true;
        }
        if block || d.masked[i] {
            buf[first + i] = 0;
        }
        d.game_down[i] = buf[first + i] & 0x80 != 0;
    }
}

unsafe extern "system" fn get_state_hook<const I: usize>(dev: *mut c_void, size: u32, data: *mut c_void) -> i32 {
    let (hr, outer) = outermost(|| unsafe { STATE[I].get().unwrap().0.call(dev, size, data) });
    if !outer || hr < 0 || data.is_null() {
        return hr;
    }
    let block = blocked();
    let buf = unsafe { std::slice::from_raw_parts_mut(data as *mut u8, size as usize) };
    with_dev(dev, |d| filter_state(d, buf, block));
    hr
}

/// Buffered device events (GetDeviceData, `item_size` bytes each: offset,
/// then value) as the game may see them, kept in order at the front;
/// returns how many. A radio's are all dropped; while `block`, the mouse's
/// movement and every press; a release only of a press the game saw.
fn filter_data(d: &mut Dev, items: &mut [u8], item_size: usize, block: bool) -> usize {
    if d.libfpv {
        return items.len() / item_size;
    }
    let count = items.len() / item_size;
    let mut kept = 0usize;
    for i in 0..count {
        let at = i * item_size;
        let ofs = u32::from_le_bytes(items[at..at + 4].try_into().unwrap()) as usize;
        let value = u32::from_le_bytes(items[at + 4..at + 8].try_into().unwrap());
        let keep = match d.kind {
            Kind::Radio => false,
            Kind::Mouse if ofs < 12 => !block, // movement and wheel
            Kind::Mouse | Kind::Keyboard => {
                let k = if d.kind == Kind::Mouse { ofs - 12 } else { ofs };
                if k >= 256 {
                    true
                } else if value & 0x80 != 0 {
                    // a press
                    if block {
                        #[cfg(feature = "debug-tools")]
                        if !d.masked[k] {
                            log!("dinput: {:?} button {k:#x} held back from the game", d.kind);
                        }
                        d.masked[k] = true;
                        false
                    } else {
                        d.masked[k] = false;
                        d.game_down[k] = true;
                        true
                    }
                } else {
                    // a release: only of a press the game saw
                    d.masked[k] = false;
                    let saw = d.game_down[k];
                    d.game_down[k] = false;
                    saw
                }
            }
            Kind::Other => true,
        };
        if keep {
            if kept != i {
                items.copy_within(at..at + item_size, kept * item_size);
            }
            kept += 1;
        }
    }
    kept
}

unsafe extern "system" fn get_data_hook<const I: usize>(
    dev: *mut c_void,
    item_size: u32,
    items: *mut u8,
    inout: *mut u32,
    flags: u32,
) -> i32 {
    let (hr, outer) = outermost(|| unsafe { DATA[I].get().unwrap().0.call(dev, item_size, items, inout, flags) });
    // DIGDD_PEEK (1) leaves the buffer as it is: filter only what is taken.
    if !outer || hr < 0 || items.is_null() || inout.is_null() || item_size < 8 || flags & 1 != 0 {
        return hr;
    }
    let count = unsafe { *inout } as usize;
    let block = blocked();
    let items = unsafe { std::slice::from_raw_parts_mut(items, count * item_size as usize) };
    let kept = with_dev(dev, |d| filter_data(d, items, item_size as usize, block));
    unsafe { *inout = kept as u32 };
    hr
}

unsafe extern "system" fn get_keyboard_state_hook(keys: *mut u8) -> i32 {
    let r = unsafe { HOOKS.get().unwrap().kb_state.call(keys) };
    if r != 0 && !keys.is_null() && blocked() {
        for i in 0..256 {
            unsafe { *keys.add(i) &= 0x01 }; // toggles kept, nothing down
        }
    }
    r
}

unsafe extern "system" fn get_key_state_hook(vk: i32) -> i16 {
    let r = unsafe { HOOKS.get().unwrap().key_state.call(vk) };
    if blocked() { r & 0x0001 } else { r }
}

/// Detours the device reads (found on a mouse and a keyboard of our own),
/// CreateDevice (the reads of devices made later), and user32's keyboard
/// state.
pub fn install() -> Result<(), String> {
    unsafe {
        let dll = LoadLibraryW(w!("dinput8.dll")).map_err(crate::log::err("dinput8"))?;
        let create = GetProcAddress(dll, s!("DirectInput8Create")).ok_or("no DirectInput8Create")?;
        let create: CreateFn = std::mem::transmute(create);
        let hinst = GetModuleHandleW(None).map_err(crate::log::err("module"))?;
        let mut di: *mut c_void = std::ptr::null_mut();
        let hr = create(hinst, 0x0800, &IID_DIRECTINPUT8W, &mut di, std::ptr::null_mut());
        if hr < 0 || di.is_null() {
            return Err(format!("DirectInput8Create: {hr:#x}"));
        }
        let create_device: CreateDeviceFn = std::mem::transmute(vfn(di, VT_CREATE_DEVICE));
        let release_di: ReleaseFn = std::mem::transmute(vfn(di, VT_RELEASE));
        for (guid, what) in [(GUID_SYS_MOUSE, "mouse"), (GUID_SYS_KEYBOARD, "keyboard")] {
            let mut dev: *mut c_void = std::ptr::null_mut();
            let hr = create_device(di, &guid, &mut dev, std::ptr::null_mut());
            if hr < 0 || dev.is_null() {
                release_di(di);
                return Err(format!("CreateDevice({what}): {hr:#x}"));
            }
            detour_methods(dev);
            let release_dev: ReleaseFn = std::mem::transmute(vfn(dev, VT_RELEASE));
            release_dev(dev);
        }
        release_di(di);
        let d = GenericDetour::new(create_device, create_device_hook).map_err(crate::log::err("CreateDevice detour"))?;
        // (In its place before it is on, as in `detour`.)
        CREATE_DEVICE.get_or_init(|| Slot(d)).0.enable().map_err(crate::log::err("enable CreateDevice"))?;

        let user32 = GetModuleHandleW(w!("user32.dll")).map_err(crate::log::err("user32"))?;
        let kb = GetProcAddress(user32, s!("GetKeyboardState")).ok_or("no GetKeyboardState")?;
        let ks = GetProcAddress(user32, s!("GetKeyState")).ok_or("no GetKeyState")?;
        let hooks = Hooks {
            kb_state: GenericDetour::new(std::mem::transmute::<_, KbStateFn>(kb), get_keyboard_state_hook)
                .map_err(crate::log::err("GetKeyboardState detour"))?,
            key_state: GenericDetour::new(std::mem::transmute::<_, KeyStateFn>(ks), get_key_state_hook)
                .map_err(crate::log::err("GetKeyState detour"))?,
        };
        let hooks = HOOKS.get_or_init(|| hooks);
        hooks.kb_state.enable().map_err(crate::log::err("enable GetKeyboardState"))?;
        hooks.key_state.enable().map_err(crate::log::err("enable GetKeyState"))?;
    }
    #[cfg(feature = "debug-tools")]
    probe::install();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{faults, globals};

    unsafe extern "system" fn zorro_info(_d: *mut c_void, info: *mut DevInstance) -> i32 {
        let name: Vec<u16> = "Radiomaster Zorro".encode_utf16().collect();
        unsafe {
            let info = &mut *info;
            info.product_name[..name.len()].copy_from_slice(&name);
            (*info).dev_type = 0x14;
        }
        0
    }

    unsafe extern "system" fn no_info(_d: *mut c_void, _info: *mut DevInstance) -> i32 {
        -1
    }

    unsafe extern "system" fn six_axes(_d: *mut c_void, caps: *mut DevCaps) -> i32 {
        unsafe {
            (*caps).axes = 6;
            (*caps).buttons = 8;
        }
        0
    }

    /// Ranges for the six axes; the two sliders have none.
    unsafe extern "system" fn ranges(_d: *mut c_void, _g: *const Guid, r: *mut PropRange) -> i32 {
        unsafe {
            if (*r).obj >= 24 {
                return -1;
            }
            (*r).min = 0;
            (*r).max = 2000;
        }
        0
    }

    /// A device object: its vtable pointer, then the table itself.
    fn fake_device(info: InfoFn) -> Box<[usize; 17]> {
        let mut d = Box::new([0usize; 17]);
        d[0] = d.as_ptr() as usize + 8;
        d[1 + VT_GET_CAPABILITIES] = six_axes as *const () as usize;
        d[1 + VT_GET_PROPERTY] = ranges as *const () as usize;
        d[1 + VT_GET_DEVICE_INFO] = info as *const () as usize;
        d
    }

    #[test]
    fn a_new_device_is_asked_what_it_is_once_and_a_radios_axes_are_centred() {
        let _g = globals();
        for (info, name) in [(zorro_info as InfoFn, "'Radiomaster Zorro'"), (no_info as InfoFn, "''")] {
            let dev = fake_device(info);
            let p = dev.as_ptr() as *mut c_void;
            crate::log::take_lines();
            let (kind, libfpv, centre) = with_dev(p, |d| (d.kind, d.libfpv, d.centre.clone()));
            assert_eq!((kind, libfpv), (Kind::Radio, false));
            assert_eq!(centre, (0..6).map(|k| (k * 4, 1000)).collect::<Vec<_>>());
            let log = crate::log::take_lines();
            assert!(log[0].contains(&format!("the game polls Radio {name} (type")) && log[0].ends_with("the game never sees it"), "{log:?}");
            with_dev(p, |_| ());
            assert!(crate::log::take_lines().is_empty(), "classified once");
            DEVICES.lock().unwrap().as_mut().unwrap().remove(&(p as usize));
        }
        assert!(!radio_in_use("Radiomaster Zorro") && !radio_in_use(""), "libfpv reads no radio here");
        assert!(module_of(fake_device as *const () as usize).is_some() && module_of(8).is_none());
        assert!(!called_from_libfpv());
    }

    unsafe extern "system" fn usb_device(_d: *mut c_void, info: *mut DevInstance) -> i32 {
        let name: Vec<u16> = "USB Device".encode_utf16().collect();
        let info = unsafe { &mut *info };
        info.product_name[..name.len()].copy_from_slice(&name);
        // A radio in gamepad mode, by an unknown name.
        info.dev_type = 0x15;
        0
    }

    #[test]
    fn a_device_the_player_maps_as_the_radio_later_is_one_from_then_on() {
        let _g = globals();
        let dev = fake_device(usb_device);
        let p = dev.as_ptr() as *mut c_void;
        crate::log::set_clock(5.0e6);
        assert_eq!(with_dev(p, |d| d.kind), Kind::Other);
        // Mapped in F8: within a second the game sees it no more.
        crate::fpv::tests::RADIO.set(Some(|| Some("usb device".into())));
        crate::log::set_clock(5.0e6 + 1.1);
        assert_eq!(with_dev(p, |d| d.kind), Kind::Radio);
        assert_eq!(with_dev(p, |d| d.centre.len()), 6);
        // Another one mapped instead: still a radio (never the game's).
        crate::fpv::tests::RADIO.set(Some(|| None));
        crate::log::set_clock(5.0e6 + 9.0);
        assert_eq!(with_dev(p, |d| d.kind), Kind::Radio);
        crate::fpv::tests::RADIO.set(None);
        forget(p);
    }

    #[test]
    fn a_device_forgotten_during_a_read_is_left_alone_for_it() {
        let _g = globals();
        // Another thread makes a device at its address while libfpv is asked.
        thread_local!(static DEV: std::cell::Cell<usize> = const { std::cell::Cell::new(0) });
        let dev = fake_device(usb_device);
        let p = dev.as_ptr() as *mut c_void;
        DEV.set(p as usize);
        crate::log::set_clock(5.2e6);
        with_dev(p, |_| ());
        crate::fpv::tests::RADIO.set(Some(|| {
            forget(DEV.get() as *mut c_void);
            None
        }));
        crate::log::set_clock(5.2e6 + 1.5);
        assert_eq!(with_dev(p, |d| (d.kind, d.libfpv)), (Kind::Other, false));
        crate::fpv::tests::RADIO.set(None);
        assert_eq!(with_dev(p, |d| d.name.clone()), "USB Device", "known again at the next read");
        forget(p);
    }

    #[test]
    fn the_caller_is_the_first_module_that_is_not_ours() {
        let m = |n: usize| Some(HMODULE(n as *mut c_void));
        let (ours, libfpv, dinput8, game) = (m(1), m(2), m(3), m(4));
        let of = |stack: &[Option<HMODULE>]| caller(stack.iter().copied(), ours);
        assert_eq!(of(&[ours, ours, libfpv, game]), libfpv);
        assert_eq!(of(&[ours, game, libfpv]), game, "libfpv further out is no caller");
        assert_eq!(of(&[ours, dinput8, libfpv]), dinput8);
        // Code of no module (a trampoline) is nobody's, not skipped.
        assert_eq!(of(&[ours, None, libfpv]), None);
        assert_eq!((of(&[ours]), of(&[])), (None, None));
        // Really called from here: not libfpv's, loaded or not.
        assert!(!called_from_libfpv());
    }

    /// The last slot's hooks, over reads of the test's own: what the device
    /// gives, as the game gets it.
    #[test]
    fn the_games_reads_come_through_the_hooks_filtered() {
        let _g = globals();
        thread_local! {
            static HR: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
            static EVENTS: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        // A keyboard with W (0x11) held; its events as given.
        unsafe extern "system" fn state(_d: *mut c_void, size: u32, b: *mut c_void) -> i32 {
            if HR.get() >= 0 && !b.is_null() {
                let b = unsafe { std::slice::from_raw_parts_mut(b as *mut u8, size as usize) };
                b.fill(0);
                b[0x11] = 0x80;
            }
            HR.get()
        }
        unsafe extern "system" fn data(_d: *mut c_void, _s: u32, items: *mut u8, n: *mut u32, _f: u32) -> i32 {
            EVENTS.with_borrow(|e| unsafe {
                if !items.is_null() {
                    std::ptr::copy_nonoverlapping(e.as_ptr(), items, e.len());
                }
                *n = (e.len() / 16) as u32;
            });
            HR.get()
        }
        unsafe extern "system" fn keyboard(_d: *mut c_void, info: *mut DevInstance) -> i32 {
            unsafe { (*info).dev_type = 0x13 };
            0
        }
        const I: usize = SLOTS - 1;
        unsafe {
            let _ = STATE[I].set(Slot(GenericDetour::new(state as StateFn, STATE_HOOKS[I]).unwrap()));
            let _ = DATA[I].set(Slot(GenericDetour::new(data as DataFn, DATA_HOOKS[I]).unwrap()));
        }
        let dev = fake_device(keyboard);
        let p = dev.as_ptr() as *mut c_void;
        let read = |hr: i32| {
            HR.set(hr);
            let mut b = [7u8; 256];
            assert_eq!(unsafe { STATE_HOOKS[I](p, 256, b.as_mut_ptr() as *mut c_void) }, hr);
            b[0x11]
        };
        assert_eq!(read(0), 0x80, "on foot W walks");
        FLYING.store(true, Ordering::Relaxed);
        assert_eq!(read(0), 0, "in a flight it doesn't");
        assert_eq!(read(-1), 7, "a read that fails is passed on as it is");
        HR.set(0);
        assert_eq!(unsafe { STATE_HOOKS[I](p, 256, std::ptr::null_mut()) }, 0);
        // Buffered: a press in the flight is dropped; peeking changes
        // nothing; a count with no buffer passes.
        EVENTS.set(events(&[(0x12, 0x80), (0x11, 0)]));
        let take = |flags: u32, null: bool| {
            let mut items = [0u8; 64];
            let mut n = 4u32;
            let at = if null { std::ptr::null_mut() } else { items.as_mut_ptr() };
            assert_eq!(unsafe { DATA_HOOKS[I](p, 16, at, &mut n, flags) }, 0);
            event_offsets(&items, n.min(4) as usize)
        };
        assert_eq!(take(1, false), [0x12, 0x11], "peeked");
        assert_eq!(take(0, true).len(), 2, "counted");
        assert_eq!(take(0, false), [] as [u32; 0], "W's release was given when the flight began");
        FLYING.store(false, Ordering::Relaxed);
        EVENTS.set(events(&[(0x12, 0x80)]));
        assert_eq!(take(0, false), [0x12]);
        forget(p);
    }

    #[test]
    fn detours_fill_their_slots_and_say_when_none_is_left() {
        let _g = globals();
        // A function of our own, and hooks that count.
        unsafe extern "system" fn target(_d: *mut c_void, size: u32, _b: *mut c_void) -> i32 {
            std::hint::black_box(size as i32 * 2 + std::process::id() as i32 * 0)
        }
        static SLOTS: [OnceLock<Slot<StateFn>>; 1] = [const { OnceLock::new() }; 1];
        unsafe extern "system" fn hook(d: *mut c_void, size: u32, b: *mut c_void) -> i32 {
            // (Filled already when the first call comes.)
            unsafe { SLOTS[0].get().unwrap().0.call(d, size, b) + 1 }
        }
        let f = std::hint::black_box(target as StateFn);
        assert_eq!(unsafe { f(std::ptr::null_mut(), 5, std::ptr::null_mut()) }, 10);
        unsafe { detour(&SLOTS, f, &[hook as StateFn]) }.unwrap();
        assert_eq!(unsafe { f(std::ptr::null_mut(), 5, std::ptr::null_mut()) }, 11, "through the hook");
        let r = unsafe { detour(&SLOTS, f, &[hook as StateFn]) };
        assert_eq!(r.clone().unwrap_err(), "no slot left");
        crate::log::take_lines();
        let mut done = Vec::new();
        report("GetDeviceState", 8, r, &mut done);
        assert!(done.is_empty());
        assert_eq!(crate::log::take_lines(), ["dinput: GetDeviceState at 0x8 not detoured: no slot left"]);
        let _ = unsafe { SLOTS[0].get().unwrap().0.disable() };
        // One that can't be made, or not put on, is no detour.
        static MORE: [OnceLock<Slot<StateFn>>; 1] = [const { OnceLock::new() }; 1];
        for call in ["VirtualQuery", "VirtualProtect"] {
            let (r, hit) = faults::failing(&[call], 0, || unsafe { detour(&MORE, f, &[hook as StateFn]) });
            assert!(r.is_err() && hit.is_some(), "{call}");
            assert_eq!(unsafe { f(std::ptr::null_mut(), 5, std::ptr::null_mut()) }, 10, "{call}");
        }
    }

    #[test]
    fn a_device_read_from_libfpv_is_left_alone() {
        let _g = globals();
        // This test's thread comes from kernel32: it stands for libfpv.
        let kernel32 = unsafe { GetModuleHandleW(w!("kernel32.dll")) }.unwrap().0 as usize;
        let ntdll = unsafe { GetModuleHandleW(w!("ntdll.dll")) }.unwrap().0 as usize;
        std::thread::spawn(move || {
            assert!(faults::answering("GetModuleHandleW", 0, kernel32, called_from_libfpv));
            assert!(!faults::answering("GetModuleHandleW", 0, ntdll, called_from_libfpv), "further out");
            let dev = fake_device(zorro_info);
            crate::log::take_lines();
            let d = faults::answering("GetModuleHandleW", 0, kernel32, || unsafe { classify(dev.as_ptr() as *mut c_void) });
            assert!(d.libfpv);
            let log = crate::log::take_lines();
            assert!(log[0].starts_with("dinput: libfpv polls Radio 'Radiomaster Zorro'") && log[0].ends_with("; left alone"), "{log:?}");
        })
        .join()
        .unwrap();
    }

    #[test]
    fn an_install_that_fails_anywhere_says_so() {
        crate::testing::alone("dinput::tests::alone_the_install_fails_in_turn", &[]);
    }

    #[test]
    #[ignore = "in a process of its own: an_install_that_fails_anywhere_says_so"]
    fn alone_the_install_fails_in_turn() {
        // (The mouse's two reads are detoured first: one of those that fails
        // is only logged.)
        let errors = faults::each_install(4, install);
        let functions = ["CreateDevice", "GetKeyboardState", "GetKeyState"];
        let detours = functions.iter().flat_map(|f| [format!("enable {f}: "), format!("{f} detour: ")]);
        let rest = ["dinput8: ", "module: ", "user32: ", "no DirectInput8Create", "no GetKeyboardState", "no GetKeyState"];
        for want in detours.chain(rest.map(String::from)) {
            assert!(errors.iter().any(|e| e.starts_with(&want)), "{want}: {errors:#?}");
        }
        // DirectInput itself, then its devices.
        thread_local! {
            static RELEASED: Cell<u32> = const { Cell::new(0) };
            static DI: Cell<usize> = const { Cell::new(0) };
        }
        unsafe extern "system" fn none(_m: HMODULE, _v: u32, _iid: *const Guid, _out: *mut *mut c_void, _o: *mut c_void) -> i32 {
            -1
        }
        unsafe extern "system" fn without_devices(_m: HMODULE, _v: u32, _iid: *const Guid, out: *mut *mut c_void, _o: *mut c_void) -> i32 {
            unsafe { *out = DI.get() as *mut c_void };
            0
        }
        unsafe extern "system" fn no_device(_di: *mut c_void, _g: *const Guid, _out: *mut *mut c_void, _o: *mut c_void) -> i32 {
            -2
        }
        unsafe extern "system" fn release(_di: *mut c_void) -> u32 {
            RELEASED.set(RELEASED.get() + 1);
            0
        }
        let table = [0, 0, release as *const () as usize, no_device as *const () as usize];
        let di = [table.as_ptr() as usize];
        DI.set(di.as_ptr() as usize);
        let with = |create: CreateFn| faults::answering("GetProcAddress", 0, create as usize, install).unwrap_err();
        assert_eq!(with(none), "DirectInput8Create: 0xffffffff");
        assert_eq!(with(without_devices), "CreateDevice(mouse): 0xfffffffe");
        assert_eq!(RELEASED.get(), 1);
    }

    #[test]
    fn a_device_is_looked_at_again_only_while_it_may_have_become_the_radio() {
        let _g = globals();
        fn kind(d: &mut Dev) -> Kind {
            d.kind
        }
        let look = |p: *mut c_void, at: f64| {
            crate::log::set_clock(5.2e6 + at);
            with_dev(p, kind)
        };
        crate::fpv::tests::RADIO.set(Some(|| None));
        let dev = fake_device(usb_device);
        let p = dev.as_ptr() as *mut c_void;
        assert_eq!((look(p, 0.0), look(p, 0.1), look(p, 60.0)), (Kind::Other, Kind::Other, Kind::Other));
        // The player makes it libfpv's radio in the overlay.
        crate::fpv::tests::RADIO.set(Some(|| Some("USB Device".into())));
        assert_eq!((look(p, 60.1), look(p, 120.0), look(p, 180.0)), (Kind::Other, Kind::Radio, Kind::Radio));
        forget(p);
        // Forgotten by another thread between the look and the read: the read
        // goes as it is.
        crate::fpv::tests::RADIO.set(Some(|| {
            FORGET.with(|f| forget(f.get() as *mut c_void));
            None
        }));
        FORGET.set(p as usize);
        assert_eq!((look(p, 200.0), look(p, 260.0)), (Kind::Other, Kind::Other));
        assert!(!locked(&DEVICES).as_ref().unwrap().contains_key(&(p as usize)));
        crate::fpv::tests::RADIO.set(None);
    }

    thread_local! {
        static FORGET: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn libfpv_is_asked_for_its_radio_with_no_lock_of_ours_held() {
        let _g = globals();
        // libfpv holds its input lock while it reads its devices, through
        // these same hooks: asked while we hold ours, each would wait for
        // the other.
        crate::fpv::tests::RADIO.set(Some(|| {
            assert!(DEVICES.try_lock().is_ok(), "the devices' lock is held");
            None
        }));
        let dev = fake_device(usb_device);
        let p = dev.as_ptr() as *mut c_void;
        crate::log::set_clock(5.1e6);
        assert_eq!(with_dev(p, |d| d.kind), Kind::Other);
        crate::log::set_clock(5.1e6 + 1.5);
        assert_eq!(with_dev(p, |d| d.kind), Kind::Other);
        crate::fpv::tests::RADIO.set(None);
        forget(p);
    }

    #[test]
    fn a_new_device_at_an_old_ones_address_is_looked_at_again() {
        let _g = globals();
        let mut dev = fake_device(zorro_info);
        let p = dev.as_mut_ptr() as *mut c_void;
        assert_eq!(with_dev(p, |d| d.kind), Kind::Radio);
        // Unplugged; a gamepad's device object made in its place.
        dev[1 + VT_GET_DEVICE_INFO] = usb_device as *const () as usize;
        forget(p);
        assert_eq!(with_dev(p, |d| d.kind), Kind::Other, "the game's");
        forget(p);
    }

    #[test]
    fn while_blocked_the_game_reads_no_keys_down() {
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, GetKeyboardState, SetKeyboardState};
        let _g = globals();
        install().unwrap();
        FLYING.store(true, Ordering::Relaxed);
        let mut keys = [0u8; 256];
        unsafe { GetKeyboardState(&mut keys) }.unwrap();
        let shift = unsafe { GetKeyState(0x10) };
        FLYING.store(false, Ordering::Relaxed);
        assert!(keys.iter().all(|k| k & 0x80 == 0) && shift as u16 & 0x8000 == 0);
        // Not blocked: the keys as Windows has them (this thread's: a key
        // put down for the test).
        let mut down = [0u8; 256];
        down[0x41] = 0x80;
        let look = || unsafe {
            SetKeyboardState(&down).unwrap();
            let key = GetKeyState(0x41) < 0;
            // (Windows' own answer for all the keys is all up in some
            // threads, whatever was put down in them.)
            let (mut now, mut windows_own) = ([0u8; 256], [0u8; 256]);
            GetKeyboardState(&mut now).unwrap();
            HOOKS.get().unwrap().kb_state.call(windows_own.as_mut_ptr());
            (key, now == windows_own)
        };
        assert_eq!(look(), (true, true));
        FLYING.store(true, Ordering::Relaxed);
        assert!(!look().0);
        FLYING.store(false, Ordering::Relaxed);
        unsafe { SetKeyboardState(&[0; 256]) }.unwrap();
        // The device methods: a mouse of our own, not acquired (its reads
        // fail and pass back as they are). A keyboard's reads are detoured
        // too (here, without the Steam overlay, the same functions), each
        // function once however many devices are made.
        let detoured = DETOURED.lock().unwrap().len();
        assert!(detoured >= 2, "{detoured}");
        unsafe {
            let dll = LoadLibraryW(w!("dinput8.dll")).unwrap();
            let create: CreateFn = std::mem::transmute(GetProcAddress(dll, s!("DirectInput8Create")).unwrap());
            let mut di: *mut c_void = std::ptr::null_mut();
            assert!(create(GetModuleHandleW(None).unwrap(), 0x0800, &IID_DIRECTINPUT8W, &mut di, std::ptr::null_mut()) >= 0);
            let create_device: CreateDeviceFn = std::mem::transmute(vfn(di, VT_CREATE_DEVICE));
            let mut dev: *mut c_void = std::ptr::null_mut();
            assert!(create_device(di, &GUID_SYS_MOUSE, &mut dev, std::ptr::null_mut()) >= 0);
            let state: StateFn = std::mem::transmute(vfn(dev, VT_GET_DEVICE_STATE));
            let data: DataFn = std::mem::transmute(vfn(dev, VT_GET_DEVICE_DATA));
            let mut buf = [0u8; 16];
            assert!(state(dev, 16, buf.as_mut_ptr() as *mut c_void) < 0);
            let mut n = 1u32;
            let mut items = [0u8; 32];
            assert!(data(dev, 16, items.as_mut_ptr(), &mut n, 0) < 0);
            let release: ReleaseFn = std::mem::transmute(vfn(dev, VT_RELEASE));
            // A device made where one was known is not taken for it.
            for _ in 0..4 {
                with_dev(dev, |d| assert_eq!(d.kind, Kind::Mouse));
                release(dev);
                assert!(create_device(di, &GUID_SYS_MOUSE, &mut dev, std::ptr::null_mut()) >= 0);
                assert!(!DEVICES.lock().unwrap().as_ref().unwrap().contains_key(&(dev as usize)));
            }
            release(dev);
            // (No device of this kind: nothing to detour.)
            assert!(create_device(di, &IID_DIRECTINPUT8W, &mut dev, std::ptr::null_mut()) < 0);
            let mut kb: *mut c_void = std::ptr::null_mut();
            assert!(create_device(di, &GUID_SYS_KEYBOARD, &mut kb, std::ptr::null_mut()) >= 0);
            let kb_state = vfn(kb, VT_GET_DEVICE_STATE);
            assert!(DETOURED.lock().unwrap().contains(&kb_state));
            let state: StateFn = std::mem::transmute(kb_state);
            let mut keys = [0u8; 256];
            assert!(state(kb, 256, keys.as_mut_ptr() as *mut c_void) < 0);
            let release: ReleaseFn = std::mem::transmute(vfn(kb, VT_RELEASE));
            release(kb);
            let release: ReleaseFn = std::mem::transmute(vfn(di, VT_RELEASE));
            release(di);
        }
        install().unwrap();
        assert_eq!(DETOURED.lock().unwrap().len(), detoured, "no function detoured twice");
    }

    #[test]
    fn only_the_outermost_device_read_filters() {
        let ((r, inner), outer) = outermost(|| outermost(|| 7));
        assert_eq!((r, inner, outer), (7, false, true));
        assert!(outermost(|| ()).1, "IN_READ is cleared after a read");
    }

    #[test]
    fn places_are_module_and_offset() {
        assert!(place(place as *const () as usize).contains(".exe+0x"));
        assert_eq!(place(8), "0x8");
    }

    #[test]
    fn device_names_end_at_the_nul() {
        let mut buf = [0u16; 16];
        for (i, c) in "Zorro".encode_utf16().enumerate() {
            buf[i] = c;
        }
        assert_eq!(wide(&buf), "Zorro");
        assert_eq!(wide(&[]), "");
        assert_eq!(wide(&"no nul".encode_utf16().collect::<Vec<_>>()), "no nul");
    }

    #[test]
    fn radios_are_known_by_name() {
        for n in ["Radiomaster Zorro Joystick", "EdgeTX RadioMaster Pocket", "FrSky Taranis", "BETAFPV LiteRadio 3", "Jumper T-Pro"] {
            assert!(name_looks_like_radio(n), "{n}");
        }
    }

    #[test]
    fn mice_keyboards_and_gamepads_are_no_radios() {
        for n in ["Mouse", "Keyboard", "Controller (Xbox One For Windows)", "Wireless Controller"] {
            assert!(!name_looks_like_radio(n), "{n}");
        }
    }

    #[test]
    fn button_ranges_follow_the_state_formats() {
        assert_eq!(buttons_of(Kind::Keyboard, 256), Some((0, 256)));
        assert_eq!(buttons_of(Kind::Mouse, 16), Some((12, 4)));
        assert_eq!(buttons_of(Kind::Mouse, 20), Some((12, 8)));
        assert_eq!(buttons_of(Kind::Radio, 80), Some((48, 32)));
        assert_eq!(buttons_of(Kind::Radio, 272), Some((48, 128)));
    }

    #[test]
    fn unknown_formats_have_no_buttons() {
        assert_eq!(buttons_of(Kind::Keyboard, 16), None);
        assert_eq!(buttons_of(Kind::Other, 80), None);
        assert_eq!(buttons_of(Kind::Radio, 20), None);
    }

    #[test]
    fn the_game_is_blocked_while_flying_or_in_the_overlay() {
        let _g = globals();
        let flags = [&FLYING, &OVERLAY_WANTS_INPUT, &HOLD_INPUT_BLOCK];
        for f in flags {
            f.store(false, Ordering::Relaxed);
        }
        assert!(!blocked());
        for f in flags {
            f.store(true, Ordering::Relaxed);
            assert!(blocked());
            f.store(false, Ordering::Relaxed);
        }
        FLYING.store(true, Ordering::Relaxed);
        PILOT_VIEW.store(true, Ordering::Relaxed);
        assert!(!blocked(), "the pilot view: the character walks");
        OVERLAY_WANTS_INPUT.store(true, Ordering::Relaxed);
        assert!(blocked(), "but not into the overlay");
        for f in [&FLYING, &PILOT_VIEW, &OVERLAY_WANTS_INPUT] {
            f.store(false, Ordering::Relaxed);
        }
    }

    #[test]
    fn virtual_functions_come_from_the_vtable() {
        let table: [usize; 4] = [10, 20, 30, 40];
        let obj: *const usize = table.as_ptr();
        let obj_ptr = &obj as *const *const usize as *mut c_void;
        assert_eq!(unsafe { vfn(obj_ptr, 2) }, 30);
        assert_eq!(std::mem::size_of::<Guid>(), 16);
    }

    fn dev(kind: Kind) -> Dev {
        Dev { kind, ..Dev::unknown() }
    }

    /// DIDEVICEOBJECTDATA items (16 bytes: offset, value, time, sequence).
    fn events(list: &[(u32, u32)]) -> Vec<u8> {
        let mut v = Vec::new();
        for (i, (ofs, value)) in list.iter().enumerate() {
            v.extend_from_slice(&ofs.to_le_bytes());
            v.extend_from_slice(&value.to_le_bytes());
            v.extend_from_slice(&(i as u32).to_le_bytes());
            v.extend_from_slice(&0u32.to_le_bytes());
        }
        v
    }

    fn event_offsets(items: &[u8], n: usize) -> Vec<u32> {
        (0..n).map(|i| u32::from_le_bytes(items[i * 16..i * 16 + 4].try_into().unwrap())).collect()
    }

    #[test]
    fn whatever_is_pressed_as_the_overlay_opens_and_closes_no_key_stays_stuck() {
        const KEYS: usize = 6;
        let mut dice = crate::testing::Dice::new(4);
        for _ in 0..200 {
            // The keyboard by its events, and another by its state.
            let (mut d, mut e) = (dev(Kind::Keyboard), dev(Kind::Keyboard));
            let mut really = [false; KEYS];
            let (mut game, mut hidden, mut before) = ([false; KEYS], [false; KEYS], [false; KEYS]);
            let mut block = false;
            for step in 0..200 {
                block ^= dice.one_in(6);
                // (All let go at the end.)
                let last = step == 199;
                let turned: Vec<usize> = if last { (0..KEYS).filter(|k| really[*k]).collect() } else { (0..dice.below(4)).map(|_| dice.below(KEYS)).collect() };
                let mut list = Vec::new();
                for k in turned {
                    really[k] = !really[k];
                    list.push((k as u32, if really[k] { 0x80 } else { 0 }));
                }
                // Pressed while the game gets none, and held since (as far as
                // a reading a frame can tell).
                for k in 0..KEYS {
                    hidden[k] = really[k] && (hidden[k] || block && !before[k]);
                }
                before = really;
                let mut items = events(&list);
                let n = filter_data(&mut d, &mut items, 16, block);
                for item in items.chunks_exact(16).take(n) {
                    let (k, down) = (item[0] as usize, item[4] & 0x80 != 0);
                    assert!(!(block && down), "a press while the game gets none");
                    assert_ne!(game[k], down, "a press or a release twice");
                    game[k] = down;
                }
                let mut buf = [0u8; 256];
                (0..KEYS).for_each(|k| buf[k] = if really[k] { 0x80 } else { 0 });
                filter_state(&mut e, &mut buf, block);
                for k in 0..KEYS {
                    let down = buf[k] & 0x80 != 0;
                    assert!(!down || (really[k] && !block && !hidden[k]), "key {k} at step {step}");
                }
            }
            assert_eq!((game, e.game_down.contains(&true)), ([false; KEYS], false), "all let go");
        }
    }

    #[test]
    fn devices_are_classified_by_type_name_and_shape() {
        assert_eq!(kind_of(0x0112, "Mouse", 3, 0, false), Kind::Mouse);
        assert_eq!(kind_of(0x0113, "Keyboard", 0, 0, false), Kind::Keyboard);
        // By name, whatever the type (a radio in gamepad mode).
        assert_eq!(kind_of(0x0115, "Radiomaster Zorro Joystick", 8, 0, false), Kind::Radio);
        // The device libfpv reads, even with an unknown name.
        assert_eq!(kind_of(0x0115, "USB Device", 2, 1, true), Kind::Radio);
        // A joystick shape: 4 axes or more, no POV, not a gamepad.
        assert_eq!(kind_of(0x0114, "USB Joystick", 6, 0, false), Kind::Radio);
        assert_eq!(kind_of(0x0115, "Wireless Controller", 6, 0, false), Kind::Other);
        assert_eq!(kind_of(0x0114, "Flight stick", 4, 1, false), Kind::Other);
        assert_eq!(kind_of(0x0114, "Pedals", 3, 0, false), Kind::Other);
        // A mouse is a mouse even when the radio is read through it.
        assert_eq!(kind_of(0x0112, "Mouse", 3, 0, true), Kind::Mouse);
    }

    #[test]
    fn a_radio_state_is_centred_with_nothing_pressed() {
        let mut d = dev(Kind::Radio);
        d.centre = vec![(0, 32767), (4, 1000)];
        let mut buf = vec![0xAAu8; 80];
        filter_state(&mut d, &mut buf, false);
        assert_eq!(i32::from_le_bytes(buf[0..4].try_into().unwrap()), 32767);
        assert_eq!(i32::from_le_bytes(buf[4..8].try_into().unwrap()), 1000);
        // Axes without a known range are left as they were.
        assert_eq!(&buf[8..12], &[0xAA; 4]);
        for p in 0..4 {
            assert_eq!(i32::from_le_bytes(buf[32 + p * 4..36 + p * 4].try_into().unwrap()), -1, "POV {p}");
        }
        assert!(buf[48..].iter().all(|b| *b == 0));
    }

    #[test]
    fn a_radio_state_of_an_unknown_layout_is_left_alone() {
        let mut d = dev(Kind::Radio);
        d.centre = vec![(0, 5)];
        let mut buf = vec![0x80u8; 64];
        filter_state(&mut d, &mut buf, true);
        assert!(buf.iter().all(|b| *b == 0x80));
        filter_state(&mut dev(Kind::Keyboard), &mut buf, true);
        assert!(buf.iter().all(|b| *b == 0x80), "a keyboard's too");
    }

    #[test]
    fn libfpv_devices_are_never_filtered() {
        let mut d = dev(Kind::Radio);
        d.libfpv = true;
        let mut buf = vec![0x80u8; 80];
        filter_state(&mut d, &mut buf, true);
        assert!(buf.iter().all(|b| *b == 0x80));
        let mut items = events(&[(0, 5), (12, 0x80)]);
        assert_eq!(filter_data(&mut d, &mut items, 16, true), 2);
    }

    #[test]
    fn a_blocked_mouse_state_is_still_with_no_buttons() {
        let mut d = dev(Kind::Mouse);
        let mut buf = vec![0u8; 20];
        buf[0] = 5; // lX
        buf[8] = 120; // wheel
        buf[12] = 0x80; // left button
        filter_state(&mut d, &mut buf, true);
        assert!(buf.iter().all(|b| *b == 0));
        // Unblocked, it passes as it is.
        let mut buf = vec![0u8; 20];
        buf[0] = 5;
        filter_state(&mut d, &mut buf, false);
        assert_eq!(buf[0], 5);
    }

    #[test]
    fn a_replays_free_camera_gets_the_movement_held_back_from_the_game() {
        let _g = crate::testing::globals();
        let looked = || [&MOUSE_LOOK[0], &MOUSE_LOOK[1]].map(|v| v.swap(0, Ordering::Relaxed));
        let moved = || {
            let mut d = dev(Kind::Mouse);
            for (x, y) in [(7i32, -3i32), (1, 1)] {
                let mut buf = [x.to_le_bytes(), y.to_le_bytes(), 120i32.to_le_bytes(), [0; 4]].concat();
                filter_state(&mut d, &mut buf, true);
                assert!(buf.iter().all(|b| *b == 0));
            }
            looked()
        };
        looked();
        assert_eq!(moved(), [0, 0], "any other view");
        FREE_CAMERA.store(true, Ordering::Relaxed);
        assert_eq!(moved(), [8, -2], "all of it since the last look, not the wheel");
        OVERLAY_WANTS_INPUT.store(true, Ordering::Relaxed);
        assert_eq!(moved(), [0, 0], "the overlay's mouse");
        OVERLAY_WANTS_INPUT.store(false, Ordering::Relaxed);
        FREE_CAMERA.store(false, Ordering::Relaxed);
    }

    #[test]
    fn a_key_pressed_during_a_block_stays_up_until_released() {
        let mut d = dev(Kind::Keyboard);
        let w = 0x11usize;
        let mut buf = vec![0u8; 256];
        buf[w] = 0x80;
        filter_state(&mut d, &mut buf, true);
        assert_eq!(buf[w], 0);
        // The block ends, the key is still held: the game still sees it up.
        let mut buf = vec![0u8; 256];
        buf[w] = 0x80;
        filter_state(&mut d, &mut buf, false);
        assert_eq!(buf[w], 0, "no press appears out of nowhere");
        // Released, then pressed again: the game sees the new press.
        let mut buf = vec![0u8; 256];
        filter_state(&mut d, &mut buf, false);
        let mut buf = vec![0u8; 256];
        buf[w] = 0x80;
        filter_state(&mut d, &mut buf, false);
        assert_eq!(buf[w], 0x80);
    }

    #[test]
    fn a_key_held_into_a_block_is_released_for_the_game() {
        let mut d = dev(Kind::Keyboard);
        let mut buf = vec![0u8; 256];
        buf[0x1E] = 0x80;
        filter_state(&mut d, &mut buf, false);
        assert_eq!(buf[0x1E], 0x80);
        assert!(d.game_down[0x1E]);
        let mut buf = vec![0u8; 256];
        buf[0x1E] = 0x80;
        filter_state(&mut d, &mut buf, true);
        assert_eq!(buf[0x1E], 0);
        assert!(!d.game_down[0x1E]);
    }

    #[test]
    fn radio_events_are_all_dropped() {
        let mut d = dev(Kind::Radio);
        let mut items = events(&[(0, 100), (48, 0x80)]);
        assert_eq!(filter_data(&mut d, &mut items, 16, false), 0);
    }

    #[test]
    fn blocked_mouse_events_keep_only_releases_the_game_saw() {
        let mut d = dev(Kind::Mouse);
        // Unblocked: a press of the left button (offset 12) goes through.
        let mut items = events(&[(12, 0x80)]);
        assert_eq!(filter_data(&mut d, &mut items, 16, false), 1);
        // Blocked: movement and a right press go, the left release stays.
        let mut items = events(&[(0, 4), (13, 0x80), (12, 0), (8, 120)]);
        let n = filter_data(&mut d, &mut items, 16, true);
        assert_eq!(event_offsets(&items, n), vec![12]);
        // The right button's release later: the game never saw its press.
        let mut items = events(&[(13, 0)]);
        assert_eq!(filter_data(&mut d, &mut items, 16, false), 0);
    }

    #[test]
    fn kept_events_move_to_the_front_in_order() {
        let mut d = dev(Kind::Keyboard);
        let mut items = events(&[(0x10, 0x80), (0x11, 0x80), (0x12, 0x80)]);
        // The first press is dropped (blocked), then the block ends.
        let n = filter_data(&mut d, &mut items[..16], 16, true);
        assert_eq!(n, 0);
        let n = filter_data(&mut d, &mut items, 16, false);
        assert_eq!(event_offsets(&items, n), vec![0x10, 0x11, 0x12]);
        // Their sequence numbers moved with them.
        assert_eq!(u32::from_le_bytes(items[16 + 8..16 + 12].try_into().unwrap()), 1);
        let mut items = events(&[(0x10, 0), (0x40, 0x80), (0x11, 0)]);
        let mut d = dev(Kind::Keyboard);
        d.game_down[0x11] = true;
        let n = filter_data(&mut d, &mut items, 16, false);
        assert_eq!(event_offsets(&items, n), vec![0x40, 0x11]);
    }

    #[test]
    fn other_devices_and_offsets_past_the_keys_pass() {
        let mut d = dev(Kind::Other);
        let mut items = events(&[(0, 1), (4, 2)]);
        assert_eq!(filter_data(&mut d, &mut items, 16, true), 2);
        let mut d = dev(Kind::Mouse);
        let mut items = events(&[(12 + 300, 0x80)]);
        assert_eq!(filter_data(&mut d, &mut items, 16, true), 1);
    }
}
