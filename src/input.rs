//! Keyboard and mouse for libfpv, polled once per presented frame.
//!
//! - Keys go to libfpv on edges, only while the game window has focus, with
//!   the first reading taken as the baseline (INTEGRATION.md, "Keys").
//!   Letters and digits are read by physical position: the US QWERTY scan
//!   code is mapped to whatever virtual key the layout puts there.
//! - While the overlay wants input, the mouse position, buttons and wheel go
//!   to the overlay, and the game's pads are blocked (flight.rs). The wheel
//!   and typed text come from the window's messages (a subclassed WndProc),
//!   which are swallowed then.
//! - In a replay's free camera the mouse's movement goes to libfpv, which
//!   turns the camera with it.
//! - F9 asks the game thread to launch or end a flight; Y ends one (the
//!   character is put at the drone, as Y does in every libfpv game).
//! - The game keeps its cursor in place (SetCursorPos, ClipCursor); both are
//!   detoured to do nothing while the overlay wants input, so the overlay's
//!   cursor follows the mouse.

use std::collections::VecDeque;
use std::ffi::CString;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::sync::atomic::{AtomicIsize, AtomicI32, Ordering};

use retour::GenericDetour;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::core::{s, w};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::fpv::{self, Api};
use crate::shared::{
    FREE_CAMERA, HOLD_INPUT_BLOCK, MOUSE_LOOK, OVERLAY_WANTS_INPUT, REQ_END_FLIGHT, REQ_NEXT_VIEW, REQ_PILOT_VIEW, REQ_TOGGLE_FLIGHT,
};
use crate::{log, shared};

/// (libfpv key, US QWERTY scan code) for letters and digits.
const SCANCODES: &[(u8, u32)] = &[
    (b'Q', 0x10), (b'W', 0x11), (b'E', 0x12), (b'R', 0x13), (b'T', 0x14), (b'Y', 0x15),
    (b'U', 0x16), (b'I', 0x17), (b'O', 0x18), (b'P', 0x19), (b'A', 0x1E), (b'S', 0x1F),
    (b'D', 0x20), (b'F', 0x21), (b'G', 0x22), (b'H', 0x23), (b'J', 0x24), (b'K', 0x25),
    (b'L', 0x26), (b'Z', 0x2C), (b'X', 0x2D), (b'C', 0x2E), (b'V', 0x2F), (b'B', 0x30),
    (b'N', 0x31), (b'M', 0x32), (b'1', 0x02), (b'2', 0x03), (b'3', 0x04), (b'4', 0x05),
    (b'5', 0x06), (b'6', 0x07), (b'7', 0x08), (b'8', 0x09), (b'9', 0x0A), (b'0', 0x0B),
];

fn special_keys() -> Vec<(i32, VIRTUAL_KEY)> {
    let mut v = vec![
        (fpv::FPV_KEY_TAB, VK_TAB),
        (fpv::FPV_KEY_ENTER, VK_RETURN),
        (fpv::FPV_KEY_ESCAPE, VK_ESCAPE),
        (fpv::FPV_KEY_SPACE, VK_SPACE),
        (fpv::FPV_KEY_LEFT, VK_LEFT),
        (fpv::FPV_KEY_RIGHT, VK_RIGHT),
        (fpv::FPV_KEY_UP, VK_UP),
        (fpv::FPV_KEY_DOWN, VK_DOWN),
        (fpv::FPV_KEY_PAGE_UP, VK_PRIOR),
        (fpv::FPV_KEY_PAGE_DOWN, VK_NEXT),
        (fpv::FPV_KEY_HOME, VK_HOME),
        (fpv::FPV_KEY_END, VK_END),
        (fpv::FPV_KEY_INSERT, VK_INSERT),
        (fpv::FPV_KEY_DELETE, VK_DELETE),
        (fpv::FPV_KEY_BACKSPACE, VK_BACK),
        (fpv::FPV_KEY_LSHIFT, VK_LSHIFT),
        (fpv::FPV_KEY_RSHIFT, VK_RSHIFT),
        (fpv::FPV_KEY_LCTRL, VK_LCONTROL),
        (fpv::FPV_KEY_RCTRL, VK_RCONTROL),
        (fpv::FPV_KEY_LALT, VK_LMENU),
        (fpv::FPV_KEY_RALT, VK_RMENU),
    ];
    for i in 0..12 {
        v.push((fpv::FPV_KEY_F1 + i, VIRTUAL_KEY(VK_F1.0 + i as u16)));
    }
    v
}

const FPV_KEY_F8: i32 = fpv::FPV_KEY_F1 + 7;
const FPV_KEY_F9: i32 = fpv::FPV_KEY_F1 + 8;

struct State {
    keys: Vec<(i32, VIRTUAL_KEY)>,
    down: Vec<bool>,
    /// The window had the focus at the last poll.
    focused: bool,
    held_by_mod: Vec<bool>,
    /// What libfpv was told about each key.
    sent: Vec<bool>,
    mouse_down: [bool; 3],
    display: (f32, f32, f32),
    last_overlay_input: f64,
}

impl State {
    fn new(keys: Vec<(i32, VIRTUAL_KEY)>) -> State {
        let n = keys.len();
        State {
            keys,
            down: vec![false; n],
            held_by_mod: vec![false; n],
            sent: vec![false; n],
            focused: false,
            mouse_down: [false; 3],
            display: (0.0, 0.0, 0.0),
            last_overlay_input: -1.0,
        }
    }
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

/// A lock's contents, after a panic while it was held too: the renderer
/// catches its panics and goes on.
pub(crate) fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

static OLD_WNDPROC: AtomicIsize = AtomicIsize::new(0);
static HOOKED_HWND: AtomicIsize = AtomicIsize::new(0);
static WHEEL: AtomicI32 = AtomicI32::new(0);
static TEXT: Mutex<VecDeque<u16>> = Mutex::new(VecDeque::new());
/// Mouse button events from the window's messages (button, down): a click
/// shorter than a frame would be missed by polling.
static BUTTONS: Mutex<VecDeque<(usize, bool)>> = Mutex::new(VecDeque::new());
/// Virtual keys that went down since the last poll (from WM_KEYDOWN), so a
/// tap shorter than a frame still counts.
static TAPPED: Mutex<Vec<u16>> = Mutex::new(Vec::new());

type SetCursorPosFn = unsafe extern "system" fn(i32, i32) -> i32;
type ClipCursorFn = unsafe extern "system" fn(*const RECT) -> i32;

struct CursorHooks {
    set_pos: GenericDetour<SetCursorPosFn>,
    clip: GenericDetour<ClipCursorFn>,
}
unsafe impl Sync for CursorHooks {}
unsafe impl Send for CursorHooks {}
static CURSOR_HOOKS: OnceLock<CursorHooks> = OnceLock::new();

unsafe extern "system" fn set_cursor_pos_hook(x: i32, y: i32) -> i32 {
    if OVERLAY_WANTS_INPUT.load(Ordering::Relaxed) {
        return 1;
    }
    unsafe { CURSOR_HOOKS.get().unwrap().set_pos.call(x, y) }
}

unsafe extern "system" fn clip_cursor_hook(r: *const RECT) -> i32 {
    let r = if OVERLAY_WANTS_INPUT.load(Ordering::Relaxed) { std::ptr::null() } else { r };
    unsafe { CURSOR_HOOKS.get().unwrap().clip.call(r) }
}

/// Detours user32's SetCursorPos and ClipCursor (the game's cursor lock).
pub fn install_cursor_hooks() -> Result<(), String> {
    unsafe {
        let user32 = GetModuleHandleW(w!("user32.dll")).map_err(crate::log::err("user32"))?;
        let set_pos = GetProcAddress(user32, s!("SetCursorPos")).ok_or("no SetCursorPos")?;
        let clip = GetProcAddress(user32, s!("ClipCursor")).ok_or("no ClipCursor")?;
        let hooks = CursorHooks {
            set_pos: GenericDetour::new(std::mem::transmute::<_, SetCursorPosFn>(set_pos), set_cursor_pos_hook)
                .map_err(crate::log::err("SetCursorPos detour"))?,
            clip: GenericDetour::new(std::mem::transmute::<_, ClipCursorFn>(clip), clip_cursor_hook)
                .map_err(crate::log::err("ClipCursor detour"))?,
        };
        let hooks = CURSOR_HOOKS.get_or_init(|| hooks);
        hooks.set_pos.enable().map_err(crate::log::err("enable SetCursorPos"))?;
        hooks.clip.enable().map_err(crate::log::err("enable ClipCursor"))?;
    }
    Ok(())
}

/// Frees the cursor once when the overlay opens.
fn release_cursor() {
    if let Some(h) = CURSOR_HOOKS.get() {
        unsafe { h.clip.call(std::ptr::null()) };
    }
}

/// Windows' keys, focus and cursor.
#[cfg_attr(test, allow(dead_code))]
mod windows_own {
    use super::*;
    use windows::Win32::Graphics::Gdi::ScreenToClient;

    /// GetAsyncKeyState's word: 0x8000 down, 1 pressed since the last call.
    pub fn key(vk: VIRTUAL_KEY) -> u16 {
        unsafe { GetAsyncKeyState(vk.0 as i32) as u16 }
    }

    pub fn focused(hwnd: HWND) -> bool {
        unsafe { GetForegroundWindow() == hwnd }
    }

    /// The cursor in the window's client area, from its top left.
    pub fn cursor(hwnd: HWND) -> Option<(i32, i32)> {
        let mut p = POINT::default();
        unsafe { GetCursorPos(&mut p) }.ok()?;
        unsafe { ScreenToClient(hwnd, &mut p) }.as_bool().then_some((p.x, p.y))
    }
}
/// (The unit tests have their own.)
#[cfg(test)]
use tests::os;
#[cfg(not(test))]
use windows_own as os;

fn key_down(vk: VIRTUAL_KEY) -> bool {
    os::key(vk) & 0x8000 != 0
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let wants = OVERLAY_WANTS_INPUT.load(Ordering::Relaxed);
    if (msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN) && (lparam.0 >> 30) & 1 == 0 {
        let mut t = locked(&TAPPED);
        if t.len() < 64 {
            t.push(wparam.0 as u16);
        }
    }
    if wants {
        // (The second click of a double one has a message of its own.)
        let button = match msg {
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => Some((0, true)),
            WM_LBUTTONUP => Some((0, false)),
            WM_RBUTTONDOWN | WM_RBUTTONDBLCLK => Some((1, true)),
            WM_RBUTTONUP => Some((1, false)),
            WM_MBUTTONDOWN | WM_MBUTTONDBLCLK => Some((2, true)),
            WM_MBUTTONUP => Some((2, false)),
            _ => None,
        };
        if let Some(b) = button {
            locked(&BUTTONS).push_back(b);
            return LRESULT(0);
        }
        match msg {
            WM_MOUSEWHEEL => {
                let delta = ((wparam.0 >> 16) & 0xffff) as u16 as i16;
                WHEEL.fetch_add(delta as i32, Ordering::Relaxed);
                return LRESULT(0);
            }
            WM_CHAR => {
                locked(&TEXT).push_back(wparam.0 as u16);
                return LRESULT(0);
            }
            // The game reads DirectInput; these are dropped as well so
            // nothing that goes through messages reaches it either.
            WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => return LRESULT(0),
            _ => {}
        }
    }
    let old: WNDPROC = unsafe { std::mem::transmute(OLD_WNDPROC.load(Ordering::Acquire)) };
    match old {
        Some(_) => unsafe { CallWindowProcW(old, hwnd, msg, wparam, lparam) },
        None => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn ensure_subclass(hwnd: HWND) {
    if HOOKED_HWND.load(Ordering::Relaxed) == hwnd.0 as isize {
        return;
    }
    // The old one is kept before the new one is in place: this is the render
    // thread, and the window's own may have a message for it at once.
    let old = unsafe { GetWindowLongPtrW(hwnd, GWLP_WNDPROC) };
    if old == 0 {
        return;
    }
    OLD_WNDPROC.store(old, Ordering::Release);
    if unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, wndproc as *const () as usize as isize) } != 0 {
        HOOKED_HWND.store(hwnd.0 as isize, Ordering::Relaxed);
        log!("input: window procedure of {:?} subclassed", hwnd.0);
    }
}

/// What a poll of the keys asks for.
#[derive(Debug, Default, PartialEq)]
struct KeyActions {
    /// Key edges for libfpv: (key, down).
    send: Vec<(i32, bool)>,
    toggle_flight: bool,
    end_flight: bool,
    next_view: bool,
    pilot_view: bool,
}

/// One poll of the keys (`down`: a key held now, false when the window
/// isn't focused; `tapped`: virtual keys that went down since the last
/// poll). Keys go to libfpv on edges while `forward` (flying from the
/// drone's views, or the overlay open), F8 always; F9 toggles a flight, Y
/// ends one, C changes the view and F takes the goggles off (or puts them
/// back on) outside the overlay. A key the mod used, or pressed into the
/// overlay, is held by the mod until released.
fn step_keys(st: &mut State, down: impl Fn(VIRTUAL_KEY) -> bool, focused: bool, tapped: &[u16], forward: bool, wants: bool, flying: bool) -> KeyActions {
    let mut out = KeyActions::default();
    for i in 0..st.keys.len() {
        let (code, vk) = st.keys[i];
        let mut now_down = down(vk);
        // A tap that went down and up between two polls.
        let tap = focused && !now_down && !st.down[i] && tapped.contains(&vk.0);
        let edge_down = (now_down && !st.down[i]) || tap;
        let to_libfpv = forward || code == FPV_KEY_F8;
        if edge_down {
            // A key pressed into the overlay is the overlay's until released.
            st.held_by_mod[i] = wants;
            if to_libfpv {
                out.send.push((code, true));
                st.sent[i] = true;
            }
            if code == FPV_KEY_F9 && !wants {
                out.toggle_flight = true;
                st.held_by_mod[i] = true;
            }
            // Y: end the flight with the character at the drone (the
            // standard libfpv key for "move the player to the drone").
            if code == b'Y' as i32 && !wants && flying {
                out.end_flight = true;
                st.held_by_mod[i] = true;
            }
            // C: the next camera, FPV, chase, line of sight.
            if code == b'C' as i32 && !wants && flying {
                out.next_view = true;
                st.held_by_mod[i] = true;
            }
            // F: the goggles off, the view on the character (libfpv's pilot
            // view, the key every libfpv game uses), or back to the drone.
            if code == b'F' as i32 && !wants && flying {
                out.pilot_view = true;
                st.held_by_mod[i] = true;
            }
            if tap {
                now_down = false;
            }
        }
        if !now_down {
            st.held_by_mod[i] = false;
            if st.sent[i] {
                out.send.push((code, false));
                st.sent[i] = false;
            }
        }
        st.down[i] = now_down;
    }
    out
}

/// Whether the game's input stays blocked after this poll: while a key the
/// mod used, or one pressed into the overlay, is still held (Esc closing
/// the overlay must not open the game's menu on the same press), and for
/// 0.3 s after the overlay closes. While the overlay is open it blocks by
/// itself.
fn hold_block(now: f64, last_overlay_input: f64, held_by_mod: &[bool], wants: bool) -> bool {
    let hold = (now - last_overlay_input < 0.3) || held_by_mod.iter().any(|h| *h);
    hold && !wants
}

/// The overlay's mouse buttons from the window's clicks (`events`, in
/// order, none lost) and, for a button they didn't mention, its
/// GetAsyncKeyState word (`state`: 0x8000 down, 1 pressed since the last
/// call: a click shorter than a frame, which the game's exclusive mouse
/// keeps from the messages). Returns the changes to send.
fn merge_buttons(events: &[(usize, bool)], state: [u16; 3], mouse_down: &mut [bool; 3]) -> Vec<(usize, bool)> {
    let mut out = Vec::new();
    let mut seen = [false; 3];
    for &(b, d) in events {
        if b >= 3 {
            continue;
        }
        seen[b] = true;
        if d != mouse_down[b] {
            mouse_down[b] = d;
            out.push((b, d));
        }
    }
    for b in 0..3 {
        if seen[b] {
            continue;
        }
        let d = state[b] & 0x8000 != 0;
        if !d && !mouse_down[b] && state[b] & 1 != 0 {
            out.push((b, true));
            out.push((b, false));
            continue;
        }
        if d != mouse_down[b] {
            mouse_down[b] = d;
            out.push((b, d));
        }
    }
    out
}

/// Typed text for the overlay from WM_CHAR's UTF-16 units: no control
/// characters, broken surrogates dropped; None when nothing is left.
fn overlay_text(units: Vec<u16>) -> Option<CString> {
    let s: String = char::decode_utf16(units).filter_map(|c| c.ok()).filter(|c| !c.is_control()).collect();
    if s.is_empty() { None } else { CString::new(s).ok() }
}

/// libfpv's display (width, height, scale) for a window's client area. While
/// its collision view draws too much, one of 480 lines at most, stretched
/// over the window: libfpv cuts each triangle finer the more pixels it has
/// (`collision_lab::view`). Its legend stays readable at scale 1.
pub(crate) fn overlay_display(w: f32, h: f32, scale: f32, many: bool) -> (f32, f32, f32) {
    let k = if many { (h / 480.0).max(1.0) } else { 1.0 };
    if k > 1.0 { ((w / k).round(), (h / k).round(), 1.0) } else { (w, h, scale) }
}

/// Polls once per presented frame (render thread).
pub fn poll(api: &Api, hwnd: HWND) {
    ensure_subclass(hwnd);
    let mut g = locked(&STATE);
    let st = g.get_or_insert_with(|| {
        let mut keys = special_keys();
        for (code, sc) in SCANCODES {
            let vk = unsafe { MapVirtualKeyW(*sc, MAPVK_VSC_TO_VK) };
            if vk != 0 {
                keys.push((*code as i32, VIRTUAL_KEY(vk as u16)));
            }
        }
        State::new(keys)
    });

    // The overlay's display: the window's client area in points (always while
    // the overlay is open: the mouse goes by it).
    let wants = unsafe { (api.fpv_overlay_wants_input)() } != 0;
    let mut rc = RECT::default();
    if unsafe { GetClientRect(hwnd, &mut rc) }.is_ok() {
        let w = (rc.right - rc.left) as f32;
        let h = (rc.bottom - rc.top) as f32;
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        let scale = if dpi > 0 { dpi as f32 / 96.0 } else { 1.0 };
        let (w, h, scale) = overlay_display(w, h, scale, !wants && crate::mesh::many_drawn());
        if (w, h, scale) != st.display && w > 0.0 && h > 0.0 {
            st.display = (w, h, scale);
            unsafe { (api.fpv_overlay_set_display)(w, h, scale) };
            log!("input: overlay display {w}x{h} at scale {scale}");
        }
    }

    // (Taken before the focus is looked at: a press that comes in between
    // is the next poll's.)
    let tapped: Vec<u16> = std::mem::take(&mut *locked(&TAPPED));
    let focused = os::focused(hwnd);
    let was = OVERLAY_WANTS_INPUT.swap(wants, Ordering::Relaxed);
    if wants && !was {
        release_cursor();
    }
    if wants != was {
        log!("input: {}", if wants { "the overlay is open: the game gets no input" } else { "the overlay is closed" });
    }
    let now = crate::log::elapsed();
    if wants {
        st.last_overlay_input = now;
    }

    // The first reading of the keys is where they are, not presses: at the
    // start, and each time the window gets the focus back (Alt+Tab's own
    // keys, or one held in another window). Not one whose press the window
    // was told of: the game can take several frames' time to come back, and
    // a key pressed in it is a press.
    if focused && !st.focused {
        for (i, (_, vk)) in st.keys.iter().enumerate() {
            st.down[i] = key_down(*vk) && !tapped.contains(&vk.0);
        }
    }
    if focused != st.focused {
        log!("input: the game window {} the focus", if focused { "has" } else { "lost" });
    }
    st.focused = focused;

    // Keys go to libfpv only during a flight from the drone's views or
    // while the overlay is open (F8, its toggle, always): walking with W A S
    // D (also in the pilot view) or confirming the game's menus with Enter
    // must not move libfpv's keyboard sticks or arm switch.
    let forward = shared::at_the_drone() || wants;
    let acts = step_keys(st, |vk| focused && key_down(vk), focused, &tapped, forward, wants, shared::flying());
    for (code, down) in acts.send {
        unsafe { (api.fpv_input_key)(code, down as i32) };
    }
    if acts.toggle_flight {
        REQ_TOGGLE_FLIGHT.store(true, Ordering::Relaxed);
    }
    if acts.end_flight {
        REQ_END_FLIGHT.store(true, Ordering::Relaxed);
    }
    if acts.next_view {
        REQ_NEXT_VIEW.store(true, Ordering::Relaxed);
    }
    if acts.pilot_view {
        REQ_PILOT_VIEW.store(true, Ordering::Relaxed);
    }
    HOLD_INPUT_BLOCK.store(hold_block(now, st.last_overlay_input, &st.held_by_mod, wants), Ordering::Relaxed);

    // The mouse, for a replay's free camera (what the game's own mouse device
    // would have told the game: dinput.rs).
    let [dx, dy] = [&MOUSE_LOOK[0], &MOUSE_LOOK[1]].map(|v| v.swap(0, Ordering::Relaxed));
    if (dx, dy) != (0, 0) && focused && !wants && FREE_CAMERA.load(Ordering::Relaxed) {
        unsafe { (api.fpv_input_mouse_look)(dx as f32, dy as f32) };
    }

    // The mouse, for the overlay.
    if wants && focused {
        if let Some((x, y)) = os::cursor(hwnd) {
            unsafe { (api.fpv_overlay_mouse_move)(x as f32, y as f32) };
        }
        // Clicks from the window's messages first (in order, none lost),
        // then the buttons' state for whatever the messages didn't say.
        let events: Vec<(usize, bool)> = locked(&BUTTONS).drain(..).collect();
        let state = [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON].map(os::key);
        for (b, d) in merge_buttons(&events, state, &mut st.mouse_down) {
            unsafe { (api.fpv_overlay_mouse_button)(b as i32, d as i32) };
        }
        let w = WHEEL.swap(0, Ordering::Relaxed);
        if w != 0 {
            unsafe { (api.fpv_overlay_mouse_wheel)(0.0, w as f32 / 120.0) };
        }
        let units: Vec<u16> = locked(&TEXT).drain(..).collect();
        if unsafe { (api.fpv_overlay_wants_text)() } != 0 {
            if let Some(c) = overlay_text(units) {
                unsafe { (api.fpv_overlay_text)(c.as_ptr()) };
            }
        }
    } else {
        for (b, down) in st.mouse_down.iter_mut().enumerate() {
            if std::mem::take(down) {
                unsafe { (api.fpv_overlay_mouse_button)(b as i32, 0) };
            }
        }
        WHEEL.store(0, Ordering::Relaxed);
        locked(&BUTTONS).clear();
        locked(&TEXT).clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Windows as a test has it: the keys held (and pressed since the last
    /// look), the focus and the cursor.
    pub(super) mod os {
        use super::*;
        use std::cell::{Cell, RefCell};

        thread_local! {
            pub static HELD: RefCell<Vec<VIRTUAL_KEY>> = const { RefCell::new(Vec::new()) };
            pub static PRESSED: RefCell<Vec<VIRTUAL_KEY>> = const { RefCell::new(Vec::new()) };
            pub static FOCUSED: Cell<bool> = const { Cell::new(false) };
            pub static CURSOR: Cell<Option<(i32, i32)>> = const { Cell::new(None) };
        }

        pub fn key(vk: VIRTUAL_KEY) -> u16 {
            let since = PRESSED.with_borrow_mut(|p| p.iter().position(|k| *k == vk).map(|i| p.remove(i)).is_some());
            (HELD.with_borrow(|h| h.contains(&vk)) as u16) << 15 | since as u16
        }

        pub fn focused(_hwnd: HWND) -> bool {
            FOCUSED.get()
        }

        pub fn cursor(_hwnd: HWND) -> Option<(i32, i32)> {
            CURSOR.get()
        }
    }

    thread_local! {
        /// What the overlay was told, in order.
        static TOLD: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
        /// The overlay open; a text field of it focused.
        static OPEN: std::cell::Cell<(bool, bool)> = const { std::cell::Cell::new((false, false)) };
        /// The last display it was given.
        static DISPLAY: std::cell::Cell<(f32, f32, f32)> = const { std::cell::Cell::new((0.0, 0.0, 0.0)) };
    }

    fn tell(s: String) {
        TOLD.with_borrow_mut(|t| t.push(s));
    }

    /// A libfpv that notes the input it gets, polled on a hidden window.
    struct Overlay {
        api: Api,
        hwnd: HWND,
        _g: crate::testing::Globals,
    }

    impl Overlay {
        fn new() -> Overlay {
            unsafe extern "C" fn key(k: i32, d: i32) {
                tell(format!("key {k} {d}"));
            }
            unsafe extern "C" fn mouse_move(x: f32, y: f32) {
                tell(format!("move {x} {y}"));
            }
            unsafe extern "C" fn look(dx: f32, dy: f32) {
                tell(format!("look {dx} {dy}"));
            }
            unsafe extern "C" fn button(b: i32, d: i32) {
                tell(format!("button {b} {d}"));
            }
            unsafe extern "C" fn wheel(_x: f32, y: f32) {
                tell(format!("wheel {y}"));
            }
            unsafe extern "C" fn text(t: *const std::ffi::c_char) {
                tell(format!("text {}", unsafe { std::ffi::CStr::from_ptr(t) }.to_str().unwrap()));
            }
            unsafe extern "C" fn wants_input() -> i32 {
                OPEN.get().0 as i32
            }
            unsafe extern "C" fn display(w: f32, h: f32, scale: f32) {
                DISPLAY.set((w, h, scale));
            }
            unsafe extern "C" fn wants_text() -> i32 {
                OPEN.get().1 as i32
            }
            let g = crate::testing::globals();
            let mut api = Api::stub();
            api.fpv_input_key = key;
            api.fpv_overlay_set_display = display;
            api.fpv_overlay_mouse_move = mouse_move;
            api.fpv_input_mouse_look = look;
            api.fpv_overlay_mouse_button = button;
            api.fpv_overlay_mouse_wheel = wheel;
            api.fpv_overlay_text = text;
            api.fpv_overlay_wants_input = wants_input;
            api.fpv_overlay_wants_text = wants_text;
            let hwnd = unsafe {
                CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!("input"), WS_OVERLAPPEDWINDOW, 0, 0, 320, 240, None, None, None, None)
            }
            .unwrap();
            *locked(&STATE) = None;
            locked(&TAPPED).clear();
            locked(&BUTTONS).clear();
            locked(&TEXT).clear();
            WHEEL.store(0, Ordering::Relaxed);
            OPEN.set((false, false));
            os::FOCUSED.set(true);
            os::CURSOR.set(None);
            os::HELD.set(Vec::new());
            os::PRESSED.set(Vec::new());
            crate::log::set_clock(1.0e7);
            Overlay { api, hwnd, _g: g }
        }

        /// One poll, `held` down; what libfpv was told in it.
        fn poll(&self, held: &[VIRTUAL_KEY]) -> Vec<String> {
            os::HELD.set(held.to_vec());
            crate::log::set_clock(crate::log::elapsed() + 1.0 / 60.0);
            poll(&self.api, self.hwnd);
            TOLD.take()
        }

        fn message(&self, msg: u32, wp: usize, lp: isize) -> isize {
            unsafe { SendMessageW(self.hwnd, msg, Some(WPARAM(wp)), Some(LPARAM(lp))) }.0
        }
    }

    impl Drop for Overlay {
        fn drop(&mut self) {
            let _ = unsafe { DestroyWindow(self.hwnd) };
        }
    }

    fn vk(c: char) -> VIRTUAL_KEY {
        // The key at the US position of `c`, whatever this PC's layout.
        let sc = SCANCODES.iter().find(|(k, _)| *k == c as u8).unwrap().1;
        VIRTUAL_KEY(unsafe { MapVirtualKeyW(sc, MAPVK_VSC_TO_VK) } as u16)
    }

    #[test]
    fn libfpvs_display_is_smaller_only_while_its_collision_view_draws_too_much() {
        assert_eq!(overlay_display(2560.0, 1440.0, 1.25, false), (2560.0, 1440.0, 1.25));
        assert_eq!(overlay_display(2560.0, 1440.0, 1.25, true), (853.0, 480.0, 1.0));
        assert_eq!(overlay_display(640.0, 400.0, 1.0, true), (640.0, 400.0, 1.0), "small already");
        let o = Overlay::new();
        crate::mesh::reset();
        let _ = unsafe { SetWindowPos(o.hwnd, None, 0, 0, 1600, 1100, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE) };
        let lines = |vertices: u32, open: bool| {
            crate::mesh::drawn(vertices);
            OPEN.set((open, false));
            o.poll(&[]);
            DISPLAY.get().1
        };
        // (Windows keeps a window within the screen: 1024x768 on GitHub.)
        let all = lines(5000, false);
        assert!(all > 480.0, "{all}");
        assert_eq!(lines(300_000, false), 480.0);
        assert_eq!(lines(50_000, false), 480.0, "the smaller display made it fewer: it stays");
        assert_eq!(lines(300_000, true), all, "the menu, whose mouse goes by the display");
        assert_eq!(lines(300_000, false), 480.0);
        assert_eq!(lines(0, false), all, "the view is off");
        OPEN.set((false, false));
        o.poll(&[]);
    }

    #[test]
    fn keys_held_as_the_window_gets_the_focus_are_no_presses() {
        let o = Overlay::new();
        shared::FLYING.store(true, Ordering::Relaxed);
        // F8 "held" from the start: no press, and its release says nothing.
        assert!(o.poll(&[VK_F8, VK_F9]).is_empty() && !REQ_TOGGLE_FLIGHT.load(Ordering::Relaxed));
        assert!(o.poll(&[]).is_empty());
        assert_eq!(o.poll(&[VK_TAB]), [format!("key {} 1", fpv::FPV_KEY_TAB)]);
        // Alt+Tab away: released.
        os::FOCUSED.set(false);
        assert_eq!(o.poll(&[VK_TAB, VK_LMENU]), [format!("key {} 0", fpv::FPV_KEY_TAB)]);
        // Another window's keys, F9 among them; then back with Alt+Tab, both
        // still down.
        assert!(o.poll(&[VK_F9, vk('W')]).is_empty());
        os::FOCUSED.set(true);
        assert!(o.poll(&[VK_F9, VK_TAB, VK_LMENU]).is_empty(), "{:?}", TOLD.take());
        assert!(!REQ_TOGGLE_FLIGHT.load(Ordering::Relaxed), "no flight ended by Alt+Tab");
        assert!(o.poll(&[]).is_empty());
        // Pressed in the game: a press.
        assert_eq!(o.poll(&[VK_F9]), [format!("key {FPV_KEY_F9} 1")]);
        assert!(REQ_TOGGLE_FLIGHT.load(Ordering::Relaxed));
    }

    #[test]
    fn a_key_pressed_as_the_window_gets_the_focus_counts() {
        let o = Overlay::new();
        shared::FLYING.store(true, Ordering::Relaxed);
        os::FOCUSED.set(false);
        o.poll(&[]);
        // The game takes a moment to come back (it opens its devices
        // again): the focus, the press and even the release all come between
        // two frames. The window's messages tell them.
        os::FOCUSED.set(true);
        o.message(WM_KEYDOWN, VK_F9.0 as usize, 0);
        assert_eq!(o.poll(&[]), [format!("key {FPV_KEY_F9} 1"), format!("key {FPV_KEY_F9} 0")], "pressed and let go");
        assert!(REQ_TOGGLE_FLIGHT.swap(false, Ordering::Relaxed));
        os::FOCUSED.set(false);
        o.poll(&[]);
        os::FOCUSED.set(true);
        o.message(WM_KEYDOWN, VK_F9.0 as usize, 0);
        assert_eq!(o.poll(&[VK_F9]), [format!("key {FPV_KEY_F9} 1")], "still held");
        assert!(REQ_TOGGLE_FLIGHT.swap(false, Ordering::Relaxed));
        assert_eq!(o.poll(&[]), [format!("key {FPV_KEY_F9} 0")]);
        // Held since before, in another window: only repeats (bit 30) come.
        os::FOCUSED.set(false);
        o.poll(&[VK_F9]);
        os::FOCUSED.set(true);
        o.message(WM_KEYDOWN, VK_F9.0 as usize, 1 << 30);
        assert!(o.poll(&[VK_F9]).is_empty() && !REQ_TOGGLE_FLIGHT.load(Ordering::Relaxed));
    }

    #[test]
    fn the_flights_keys_ask_for_what_they_do() {
        let o = Overlay::new();
        o.poll(&[]);
        let requests = [&REQ_TOGGLE_FLIGHT, &REQ_END_FLIGHT, &REQ_NEXT_VIEW, &REQ_PILOT_VIEW];
        let asked = |held: &[VIRTUAL_KEY]| {
            o.poll(held);
            o.poll(&[]);
            requests.map(|r| r.swap(false, Ordering::Relaxed))
        };
        assert_eq!(asked(&[vk('Y'), vk('C'), vk('F')]), [false; 4], "on foot they are the game's");
        assert_eq!(asked(&[VK_F9]), [true, false, false, false]);
        shared::FLYING.store(true, Ordering::Relaxed);
        assert_eq!(asked(&[vk('Y')]), [false, true, false, false]);
        assert_eq!(asked(&[vk('C')]), [false, false, true, false]);
        assert_eq!(asked(&[vk('F')]), [false, false, false, true]);
        // Held: the game stays without input until it is let go.
        o.poll(&[vk('F')]);
        assert!(HOLD_INPUT_BLOCK.load(Ordering::Relaxed));
        o.poll(&[]);
        assert!(!HOLD_INPUT_BLOCK.load(Ordering::Relaxed));
        // In the pilot view the other keys are the character's.
        shared::PILOT_VIEW.store(true, Ordering::Relaxed);
        assert!(o.poll(&[vk('W')]).is_empty());
        shared::PILOT_VIEW.store(false, Ordering::Relaxed);
        // A tap between two polls, from the window's messages.
        o.poll(&[]);
        o.message(WM_KEYDOWN, VK_F9.0 as usize, 0);
        assert_eq!(o.poll(&[]), [format!("key {FPV_KEY_F9} 1"), format!("key {FPV_KEY_F9} 0")]);
        assert!(REQ_TOGGLE_FLIGHT.load(Ordering::Relaxed));
        // A repeat (bit 30) is no new press.
        o.message(WM_KEYDOWN, VK_F9.0 as usize, 1 << 30);
        assert!(o.poll(&[]).is_empty());
    }

    #[test]
    fn the_mouse_turns_a_replays_free_camera_and_nothing_else() {
        let o = Overlay::new();
        let moved = |x: i32, y: i32| {
            for (look, v) in MOUSE_LOOK.iter().zip([x, y]) {
                look.store(v, Ordering::Relaxed);
            }
        };
        o.poll(&[]);
        FREE_CAMERA.store(true, Ordering::Relaxed);
        assert!(o.poll(&[]).is_empty(), "still");
        moved(8, -2);
        assert_eq!(o.poll(&[]), ["look 8 -2"]);
        assert!(o.poll(&[]).is_empty(), "once");
        // The overlay open, another window in front, another view: dropped.
        moved(8, -2);
        OPEN.set((true, false));
        assert!(o.poll(&[]).is_empty());
        OPEN.set((false, false));
        moved(8, -2);
        os::FOCUSED.set(false);
        assert!(o.poll(&[]).is_empty());
        os::FOCUSED.set(true);
        assert!(o.poll(&[]).is_empty(), "nothing kept for later");
        FREE_CAMERA.store(false, Ordering::Relaxed);
        moved(8, -2);
        assert!(o.poll(&[]).is_empty());
    }

    #[test]
    fn the_overlay_gets_the_mouse_and_the_text_and_the_game_nothing() {
        let o = Overlay::new();
        o.poll(&[]);
        crate::log::take_lines();
        // Closed: messages go to the window, nothing is kept for later.
        o.message(WM_LBUTTONDOWN, 0, 0);
        o.message(WM_CHAR, 'a' as usize, 0);
        assert!(o.poll(&[]).is_empty());
        OPEN.set((true, false));
        os::CURSOR.set(Some((12, 34)));
        assert_eq!(o.poll(&[]), ["move 12 34"]);
        assert!(crate::log::take_lines().iter().any(|l| l.contains("the overlay is open: the game gets no input")));
        // A double click: two whole clicks, the second with its own message.
        for m in [WM_LBUTTONDOWN, WM_LBUTTONUP, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_RBUTTONDBLCLK, WM_RBUTTONUP, WM_MBUTTONDBLCLK] {
            assert_eq!(o.message(m, 0, 0), 0);
        }
        o.message(WM_MOUSEWHEEL, 120 << 16, 0);
        o.message(WM_MOUSEWHEEL, (-60i16 as u16 as usize) << 16, 0);
        o.message(WM_CHAR, 'x' as usize, 0);
        let told = o.poll(&[]);
        let clicks = ["button 0 1", "button 0 0", "button 0 1", "button 0 0", "button 1 1", "button 1 0", "button 2 1", "wheel 0.5"];
        assert_eq!(told[1..], clicks, "no text without a text field");
        // A text field: what is typed, not what was before it.
        OPEN.set((true, true));
        for c in "Hé".encode_utf16() {
            o.message(WM_CHAR, c as usize, 0);
        }
        assert_eq!(o.poll(&[])[1..], ["button 2 0", "text Hé"]);
        // Keys go to the overlay, also F9, and none starts a flight.
        assert_eq!(o.poll(&[VK_F9])[0], format!("key {FPV_KEY_F9} 1"));
        assert!(!REQ_TOGGLE_FLIGHT.load(Ordering::Relaxed));
        // Alt+Tab with a button down: let go, and nothing kept.
        os::HELD.set(vec![VK_LBUTTON]);
        assert!(o.poll(&[VK_LBUTTON, VK_F9]).contains(&"button 0 1".to_string()));
        os::FOCUSED.set(false);
        o.message(WM_CHAR, 'z' as usize, 0);
        o.message(WM_MOUSEWHEEL, 120 << 16, 0);
        assert_eq!(o.poll(&[]), [format!("key {FPV_KEY_F9} 0"), "button 0 0".into()]);
        os::FOCUSED.set(true);
        assert_eq!(o.poll(&[]), ["move 12 34"]);
        // Closed: the game's input stays off for 0.3 s.
        OPEN.set((false, false));
        assert!(o.poll(&[]).is_empty() && HOLD_INPUT_BLOCK.load(Ordering::Relaxed));
        crate::log::set_clock(crate::log::elapsed() + 0.3);
        o.poll(&[]);
        assert!(!HOLD_INPUT_BLOCK.load(Ordering::Relaxed));
    }

    #[test]
    fn a_click_shorter_than_a_frame_with_no_message_still_counts() {
        let o = Overlay::new();
        OPEN.set((true, false));
        o.poll(&[]);
        os::PRESSED.set(vec![VK_LBUTTON]);
        assert_eq!(o.poll(&[]), ["button 0 1", "button 0 0"]);
        assert!(o.poll(&[]).is_empty());
    }

    #[test]
    fn a_panic_during_a_poll_leaves_the_input_working() {
        let o = Overlay::new();
        o.poll(&[]);
        let _ = std::thread::spawn(|| {
            let _s = (locked(&STATE), locked(&TAPPED), locked(&BUTTONS), locked(&TEXT));
            panic!("in a poll");
        })
        .join();
        assert!(STATE.is_poisoned());
        assert_eq!(o.poll(&[VK_F8]), [format!("key {FPV_KEY_F8} 1")]);
        STATE.clear_poison();
        TAPPED.clear_poison();
        BUTTONS.clear_poison();
        TEXT.clear_poison();
    }

    #[test]
    fn a_message_before_the_windows_own_procedure_is_known_gets_windows_answer() {
        let _g = crate::testing::globals();
        let was = OLD_WNDPROC.swap(0, Ordering::Relaxed);
        let hwnd = unsafe { CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!("early"), WS_OVERLAPPEDWINDOW, 0, 0, 64, 64, None, None, None, None) }.unwrap();
        let r = unsafe { wndproc(hwnd, WM_GETTEXTLENGTH, WPARAM(0), LPARAM(0)) };
        assert_eq!(r.0, 5, "DefWindowProcW's answer: the title's length");
        // A window that is no window is not subclassed.
        HOOKED_HWND.store(0, Ordering::Relaxed);
        ensure_subclass(HWND(0x1234_5678 as *mut _));
        assert_eq!(HOOKED_HWND.load(Ordering::Relaxed), 0);
        let _ = unsafe { DestroyWindow(hwnd) };
        OLD_WNDPROC.store(was, Ordering::Relaxed);
    }

    #[test]
    fn more_taps_than_a_frame_can_have_are_not_all_kept() {
        let o = Overlay::new();
        o.poll(&[]);
        // A minute without a frame, a key held down in the window's messages.
        for i in 0..200 {
            o.message(WM_KEYDOWN, 0x100 + i, 0);
        }
        assert_eq!(locked(&TAPPED).len(), 64);
        o.poll(&[]);
        assert!(locked(&TAPPED).is_empty());
    }

    #[test]
    fn what_windows_cant_say_leaves_the_rest_working() {
        use crate::testing::faults;
        let o = Overlay::new();
        // The window procedure not taken: asked for again at the next poll.
        HOOKED_HWND.store(0, Ordering::Relaxed);
        faults::answering("SetWindowLongPtrW", 0, 0, || o.poll(&[]));
        assert_eq!(HOOKED_HWND.load(Ordering::Relaxed), 0);
        o.poll(&[]);
        assert_eq!(HOOKED_HWND.load(Ordering::Relaxed), o.hwnd.0 as isize);
        // No size and no DPI: libfpv's display stays; then at scale 1.
        DISPLAY.set((0.0, 0.0, 0.0));
        locked(&STATE).as_mut().unwrap().display = (0.0, 0.0, 0.0);
        faults::all_failing(&["GetClientRect"], 0, || o.poll(&[]));
        assert_eq!(DISPLAY.get(), (0.0, 0.0, 0.0));
        faults::all_failing(&["GetDpiForWindow"], 0, || o.poll(&[]));
        assert!(DISPLAY.get().0 > 0.0 && DISPLAY.get().2 == 1.0, "{:?}", DISPLAY.get());
        // Keys the keyboard's layout doesn't have: the others work.
        *locked(&STATE) = None;
        faults::failing(&["MapVirtualKeyW"], 0, || o.poll(&[]));
        assert_eq!(locked(&STATE).as_ref().unwrap().keys.len(), special_keys().len() + SCANCODES.len() - 1);
        o.poll(&[]);
        assert_eq!(o.poll(&[VK_F8]), [format!("key {FPV_KEY_F8} 1")]);
        *locked(&STATE) = None;
    }

    #[test]
    fn windows_own_cursor_is_in_the_windows_client_area() {
        use crate::testing::faults;
        use windows::Win32::Graphics::Gdi::ClientToScreen;
        let o = Overlay::new();
        // (Hidden: it never has the focus; no key 0xff.)
        assert!(!windows_own::focused(o.hwnd));
        assert_eq!(windows_own::key(VIRTUAL_KEY(0xff)), 0);
        let mut origin = POINT::default();
        assert!(unsafe { ClientToScreen(o.hwnd, &mut origin) }.as_bool());
        let at = |x, y| {
            faults::answering_cursor(x, y, || windows_own::cursor(o.hwnd))
        };
        assert_eq!(at(origin.x + 12, origin.y + 34), Some((12, 34)));
        assert_eq!(at(origin.x - 5, origin.y), Some((-5, 0)), "left of it");
        assert_eq!(faults::failing(&["GetCursorPos"], 0, || windows_own::cursor(o.hwnd)).0, None);
        assert_eq!(faults::answering_cursor(1, 1, || windows_own::cursor(HWND(0x1234_5678 as *mut _))), None, "no such window");
    }

    #[test]
    fn cursor_hooks_that_cant_be_made_say_which() {
        crate::testing::alone("input::tests::alone_the_cursor_hooks_fail_in_turn", &[]);
    }

    #[test]
    #[ignore = "in a process of its own: cursor_hooks_that_cant_be_made_say_which"]
    fn alone_the_cursor_hooks_fail_in_turn() {
        // (Nothing to free the cursor with yet.)
        release_cursor();
        let errors = crate::testing::faults::each_install(0, install_cursor_hooks);
        for want in ["enable SetCursorPos: ", "enable ClipCursor: ", "user32: ", "no SetCursorPos", "no ClipCursor", "SetCursorPos detour: ", "ClipCursor detour: "] {
            assert!(errors.iter().any(|e| e.starts_with(want)), "{want}: {errors:#?}");
        }
    }

    #[test]
    fn with_the_overlay_open_the_game_cannot_move_or_lock_the_cursor() {
        let _g = crate::testing::globals();
        install_cursor_hooks().unwrap();
        let mut before = POINT::default();
        let have = unsafe { GetCursorPos(&mut before) }.is_ok();
        OVERLAY_WANTS_INPUT.store(true, Ordering::Relaxed);
        unsafe {
            assert!(SetCursorPos(before.x + 300, before.y + 300).is_ok(), "reported done");
            let r = RECT { left: 0, top: 0, right: 1, bottom: 1 };
            // (No cursor on a PC nobody is at.)
            let clipped = windows::Win32::UI::WindowsAndMessaging::ClipCursor(Some(&r)).is_ok();
            assert!(clipped | !have);
        }
        let mut after = before;
        let _ = unsafe { GetCursorPos(&mut after) };
        assert!((after.x - before.x).abs() < 300, "the cursor never jumped");
        OVERLAY_WANTS_INPUT.store(false, Ordering::Relaxed);
        unsafe {
            let _ = ClipCursor(None);
            let _ = SetCursorPos(after.x, after.y);
        }
        release_cursor();
    }
    use std::collections::HashSet;

    #[test]
    fn special_keys_map_each_key_once() {
        let k = special_keys();
        let fpv: HashSet<i32> = k.iter().map(|(f, _)| *f).collect();
        let vk: HashSet<u16> = k.iter().map(|(_, v)| v.0).collect();
        assert_eq!(fpv.len(), k.len());
        assert_eq!(vk.len(), k.len());
    }

    #[test]
    fn function_keys_f1_to_f12_are_all_there() {
        let k = special_keys();
        for i in 0..12 {
            assert!(k.contains(&(fpv::FPV_KEY_F1 + i, VIRTUAL_KEY(VK_F1.0 + i as u16))), "F{}", i + 1);
        }
    }

    #[test]
    fn the_mods_keys_are_f8_and_f9() {
        assert!(special_keys().contains(&(FPV_KEY_F8, VK_F8)));
        assert!(special_keys().contains(&(FPV_KEY_F9, VK_F9)));
    }

    #[test]
    fn editing_and_navigation_keys_are_mapped() {
        let k = special_keys();
        for pair in [(fpv::FPV_KEY_ESCAPE, VK_ESCAPE), (fpv::FPV_KEY_ENTER, VK_RETURN), (fpv::FPV_KEY_BACKSPACE, VK_BACK), (fpv::FPV_KEY_LEFT, VK_LEFT)] {
            assert!(k.contains(&pair));
        }
    }

    #[test]
    fn every_letter_and_digit_has_a_scan_code() {
        let keys: HashSet<u8> = SCANCODES.iter().map(|(k, _)| *k).collect();
        for c in (b'A'..=b'Z').chain(b'0'..=b'9') {
            assert!(keys.contains(&c), "{}", c as char);
        }
        assert_eq!(keys.len(), SCANCODES.len());
    }

    #[test]
    fn scan_codes_are_distinct_us_qwerty() {
        let codes: HashSet<u32> = SCANCODES.iter().map(|(_, s)| *s).collect();
        assert_eq!(codes.len(), SCANCODES.len());
        assert!(SCANCODES.contains(&(b'Q', 0x10)) && SCANCODES.contains(&(b'R', 0x13)) && SCANCODES.contains(&(b'0', 0x0B)));
    }

    const KEY_W: VIRTUAL_KEY = VIRTUAL_KEY(0x57);
    const KEY_Y: VIRTUAL_KEY = VIRTUAL_KEY(0x59);
    const KEY_C: VIRTUAL_KEY = VIRTUAL_KEY(0x43);
    const KEY_F: VIRTUAL_KEY = VIRTUAL_KEY(0x46);

    fn keys() -> State {
        State::new(vec![
            (FPV_KEY_F8, VK_F8),
            (FPV_KEY_F9, VK_F9),
            (b'W' as i32, KEY_W),
            (b'Y' as i32, KEY_Y),
            (b'C' as i32, KEY_C),
            (b'F' as i32, KEY_F),
        ])
    }

    /// One poll with these virtual keys held.
    fn poll_with(st: &mut State, held: &[VIRTUAL_KEY], tapped: &[u16], forward: bool, wants: bool, flying: bool) -> KeyActions {
        step_keys(st, |vk| held.contains(&vk), true, tapped, forward, wants, flying)
    }

    #[test]
    fn keys_reach_libfpv_on_edges_only_while_forwarding() {
        let mut st = keys();
        let a = poll_with(&mut st, &[KEY_W], &[], true, false, true);
        assert_eq!(a.send, vec![(b'W' as i32, true)]);
        // Held: no repeat.
        assert!(poll_with(&mut st, &[KEY_W], &[], true, false, true).send.is_empty());
        let a = poll_with(&mut st, &[], &[], true, false, true);
        assert_eq!(a.send, vec![(b'W' as i32, false)]);
        // On foot with the overlay closed: W walks, libfpv isn't told.
        let a = poll_with(&mut st, &[KEY_W], &[], false, false, false);
        assert!(a.send.is_empty());
        assert!(poll_with(&mut st, &[], &[], false, false, false).send.is_empty());
    }

    #[test]
    fn f8_always_reaches_libfpv() {
        let mut st = keys();
        let a = poll_with(&mut st, &[VK_F8], &[], false, false, false);
        assert_eq!(a.send, vec![(FPV_KEY_F8, true)]);
        assert_eq!(poll_with(&mut st, &[], &[], false, false, false).send, vec![(FPV_KEY_F8, false)]);
    }

    #[test]
    fn f9_toggles_a_flight_outside_the_overlay() {
        let mut st = keys();
        let a = poll_with(&mut st, &[VK_F9], &[], false, false, false);
        assert!(a.toggle_flight);
        assert!(st.held_by_mod[1], "held until released: the game must not see it");
        assert!(!poll_with(&mut st, &[VK_F9], &[], false, false, false).toggle_flight, "once per press");
        poll_with(&mut st, &[], &[], false, false, false);
        assert!(!st.held_by_mod[1]);
        // Typed into the overlay: no flight.
        assert!(!poll_with(&mut st, &[VK_F9], &[], true, true, false).toggle_flight);
    }

    #[test]
    fn y_and_c_act_only_in_flight() {
        let mut st = keys();
        let a = poll_with(&mut st, &[KEY_Y, KEY_C], &[], false, false, false);
        assert!(!a.end_flight && !a.next_view);
        poll_with(&mut st, &[], &[], false, false, false);
        let a = poll_with(&mut st, &[KEY_Y, KEY_C], &[], true, false, true);
        assert!(a.end_flight && a.next_view);
        // They still reach libfpv while flying (its own bindings).
        assert!(a.send.contains(&(b'Y' as i32, true)) && a.send.contains(&(b'C' as i32, true)));
        poll_with(&mut st, &[], &[], true, false, true);
        let a = poll_with(&mut st, &[KEY_Y], &[], true, true, true);
        assert!(!a.end_flight, "not while typing in the overlay");
    }

    #[test]
    fn f_takes_the_goggles_off_and_on_in_flight_only() {
        let mut st = keys();
        assert!(!poll_with(&mut st, &[KEY_F], &[], false, false, false).pilot_view, "on foot: the game's F");
        poll_with(&mut st, &[], &[], false, false, false);
        let a = poll_with(&mut st, &[KEY_F], &[], true, false, true);
        assert!(a.pilot_view && st.held_by_mod[5], "held until released: the game must not see it");
        assert!(!poll_with(&mut st, &[KEY_F], &[], true, false, true).pilot_view, "once per press");
        poll_with(&mut st, &[], &[], true, false, true);
        // The pilot view: keys go to the game, not to libfpv; F comes back.
        let a = poll_with(&mut st, &[KEY_F, KEY_W], &[], false, false, true);
        assert!(a.pilot_view && a.send.is_empty());
        poll_with(&mut st, &[], &[], false, false, true);
        assert!(!poll_with(&mut st, &[KEY_F], &[], true, true, true).pilot_view, "not while typing in the overlay");
    }

    #[test]
    fn a_tap_between_two_polls_is_a_press_and_a_release() {
        let mut st = keys();
        let a = poll_with(&mut st, &[], &[VK_F9.0, KEY_W.0], true, false, true);
        assert!(a.toggle_flight);
        assert_eq!(a.send, vec![(FPV_KEY_F9, true), (FPV_KEY_F9, false), (b'W' as i32, true), (b'W' as i32, false)]);
        assert!(!st.down.iter().any(|d| *d));
        // A tap of a key that is still held counts as its edge only.
        let a = poll_with(&mut st, &[KEY_W], &[KEY_W.0], true, false, true);
        assert_eq!(a.send, vec![(b'W' as i32, true)]);
    }

    #[test]
    fn nothing_counts_without_focus() {
        let mut st = keys();
        let a = step_keys(&mut st, |_| false, false, &[KEY_W.0, VK_F9.0], true, false, true);
        assert_eq!(a, KeyActions::default());
    }

    #[test]
    fn losing_focus_releases_what_libfpv_was_told() {
        let mut st = keys();
        poll_with(&mut st, &[KEY_W], &[], true, false, true);
        let a = step_keys(&mut st, |_| false, false, &[], true, false, true);
        assert_eq!(a.send, vec![(b'W' as i32, false)]);
    }

    #[test]
    fn input_stays_blocked_after_the_overlay_and_while_keys_are_held() {
        assert!(hold_block(10.1, 10.0, &[false], false));
        assert!(!hold_block(10.4, 10.0, &[false], false));
        assert!(hold_block(50.0, 10.0, &[false, true], false));
        // The overlay blocks by itself while open.
        assert!(!hold_block(10.0, 10.0, &[true], true));
        assert!(!hold_block(5.0, -1.0, &[], false));
    }

    #[test]
    fn clicks_from_messages_come_first_and_in_order() {
        let mut down = [false; 3];
        let out = merge_buttons(&[(0, true), (0, false), (1, true)], [0x8000, 0, 0], &mut down);
        assert_eq!(out, vec![(0, true), (0, false), (1, true)]);
        assert_eq!(down, [false, true, false]);
        // Repeats of the known state send nothing.
        assert!(merge_buttons(&[(1, true)], [0, 0, 0], &mut down).is_empty());
        // Out of range buttons are ignored.
        assert!(merge_buttons(&[(7, true)], [0, 0x8000, 0], &mut down).is_empty());
    }

    #[test]
    fn button_states_fill_in_what_messages_missed() {
        let mut down = [false; 3];
        assert_eq!(merge_buttons(&[], [0x8000, 0, 0], &mut down), vec![(0, true)]);
        assert_eq!(merge_buttons(&[], [0, 0, 0], &mut down), vec![(0, false)]);
        // Pressed and released between two polls: a whole click.
        assert_eq!(merge_buttons(&[], [0, 0, 1], &mut down), vec![(2, true), (2, false)]);
        assert_eq!(down, [false; 3]);
        // Held: the "pressed since" bit adds nothing.
        merge_buttons(&[], [0, 0x8001, 0], &mut down);
        assert!(merge_buttons(&[], [0, 0x8001, 0], &mut down).is_empty());
    }

    #[test]
    fn typed_text_drops_control_characters_and_broken_surrogates() {
        let units: Vec<u16> = "Hé\u{8}llo".encode_utf16().collect();
        assert_eq!(overlay_text(units).unwrap().to_str().unwrap(), "Héllo");
        let emoji: Vec<u16> = "🙂".encode_utf16().collect();
        assert_eq!(overlay_text(emoji.clone()).unwrap().to_str().unwrap(), "🙂");
        assert!(overlay_text(vec![emoji[0]]).is_none(), "a lone high surrogate");
        assert!(overlay_text(vec![0x0D, 0x09]).is_none());
        assert!(overlay_text(Vec::new()).is_none());
    }
}
