//! Test tooling: where the time of a slow frame went (docs/TESTING.md, "How a
//! path went").
//!
//! The mod's own work is timed: each of its tasks in the game's frame, its
//! drawing before Present, and Present itself. The gaps between its tasks tell
//! in which part of its frame the game was. The game's calls that make things
//! on the graphics card (pipelines, resources, heaps) are counted and timed.
//! A thread of its own wakes every millisecond: how late it is tells whether
//! the whole PC stood still, and while a frame is slow it notes where the
//! game's main thread and the one that presents are.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use retour::GenericDetour;
use windows::Win32::Foundation::{CloseHandle, HMODULE};
use windows::Win32::Graphics::Direct3D12::{ID3D12Device, ID3D12Device2};
use windows::Win32::System::Diagnostics::Debug::{CONTEXT, CONTEXT_CONTROL_AMD64, GetThreadContext};
use windows::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW, GetModuleHandleExW,
};
use windows::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
use windows::Win32::System::Threading::{
    GetCurrentThreadId, OpenThread, ResumeThread, SuspendThread, THREAD_GET_CONTEXT, THREAD_QUERY_INFORMATION, THREAD_SUSPEND_RESUME,
};
use windows::core::Interface;

use crate::log;

/// What the mod did, from when to when.
struct Mark(&'static str, Instant, Instant);

static MARKS: Mutex<Vec<Mark>> = Mutex::new(Vec::new());
/// The threads that run the game's frame and that present.
static MAIN: AtomicU32 = AtomicU32::new(0);
static PRESENTER: AtomicU32 = AtomicU32::new(0);
/// When the frame began, nanoseconds since `base`.
static BEGAN: AtomicU64 = AtomicU64::new(0);
/// How late the watching thread woke at most, nanoseconds.
static LATE: AtomicU64 = AtomicU64::new(0);

fn base() -> Instant {
    static BASE: OnceLock<Instant> = OnceLock::new();
    *BASE.get_or_init(Instant::now)
}

/// Times what the mod does until it is dropped.
pub struct Timed(&'static str, Instant);

pub fn timed(name: &'static str) -> Timed {
    if name == PRESENT {
        PRESENTER.store(unsafe { GetCurrentThreadId() }, Relaxed);
    }
    Timed(name, Instant::now())
}

/// The game's Present, and the mod's drawing before it.
pub const PRESENT: &str = "Present";
pub const DRAWING: &str = "drawing";
/// The test tooling's part of the mod's task "main": no player has it.
pub const TOOLING: &str = "tooling";

impl Drop for Timed {
    fn drop(&mut self) {
        let mut m = MARKS.lock().unwrap_or_else(|p| p.into_inner());
        if m.len() < 512 {
            m.push(Mark(self.0, self.1, Instant::now()));
        }
    }
}

/// The calls of the game's that make something on the graphics card.
const CALLS: [&str; 7] = ["graphics pipelines", "compute pipelines", "pipelines", "resources", "heaps", "placed resources", "residency"];

struct Count {
    n: AtomicU32,
    all: AtomicU64,
    longest: AtomicU64,
}

impl Count {
    const fn new() -> Count {
        Count { n: AtomicU32::new(0), all: AtomicU64::new(0), longest: AtomicU64::new(0) }
    }

    fn add(&self, from: Instant) {
        let ns = from.elapsed().as_nanos() as u64;
        self.n.fetch_add(1, Relaxed);
        self.all.fetch_add(ns, Relaxed);
        self.longest.fetch_max(ns, Relaxed);
    }

    /// How many since the last time, with how long they took (ms).
    fn take(&self, name: &str) -> Option<String> {
        let (n, all, longest) = (self.n.swap(0, Relaxed), self.all.swap(0, Relaxed) as f32 / 1e6, self.longest.swap(0, Relaxed) as f32 / 1e6);
        (n > 0).then(|| format!("{n} {name} {all:.1} ms (longest {longest:.1})"))
    }
}

static COUNTS: [Count; CALLS.len()] = [const { Count::new() }; CALLS.len()];

/// Any of those functions: with eight arguments passed on, those that take
/// fewer don't look at the rest.
type Call = unsafe extern "system" fn(usize, usize, usize, usize, usize, usize, usize, usize) -> i32;
static REAL: [OnceLock<GenericDetour<Call>>; CALLS.len()] = [const { OnceLock::new() }; CALLS.len()];

unsafe extern "system" fn call<const I: usize>(a: usize, b: usize, c: usize, d: usize, e: usize, f: usize, g: usize, h: usize) -> i32 {
    let from = Instant::now();
    let r = unsafe { REAL[I].get().unwrap().call(a, b, c, d, e, f, g, h) };
    COUNTS[I].add(from);
    r
}

/// Watches the game's device and starts the thread that keeps watch (once;
/// from the first frame drawn).
pub fn watch(device: &ID3D12Device) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let v = device.vtable();
        let v2 = device.cast::<ID3D12Device2>().ok();
        let at: [(usize, Call); CALLS.len()] = [
            (v.CreateGraphicsPipelineState as usize, call::<0>),
            (v.CreateComputePipelineState as usize, call::<1>),
            (v2.map_or(0, |d| d.vtable().CreatePipelineState as usize), call::<2>),
            (v.CreateCommittedResource as usize, call::<3>),
            (v.CreateHeap as usize, call::<4>),
            (v.CreatePlacedResource as usize, call::<5>),
            (v.MakeResident as usize, call::<6>),
        ];
        let mut on = 0;
        for (i, (f, ours)) in at.into_iter().enumerate().filter(|(_, a)| a.0 != 0) {
            let d = unsafe { GenericDetour::new(std::mem::transmute::<usize, Call>(f), ours) };
            match d {
                Ok(d) => on += unsafe { REAL[i].get_or_init(|| d).enable() }.is_ok() as u32,
                Err(e) => log!("frames: {} not watched: {e}", CALLS[i]),
            }
        }
        base();
        std::thread::spawn(keep_watch);
        log!("frames: {on} of the device's functions watched");
    });
}

/// Where a thread was: how far into the frame (ms), which one, where it runs
/// and what was on its stack.
struct Seen {
    ms: f32,
    who: &'static str,
    at: u64,
    stack: Box<[u64; 1024]>,
    n: usize,
}

static SEEN: Mutex<Vec<Seen>> = Mutex::new(Vec::new());

/// How long a frame goes on before its threads are looked at, and again (ms).
const LOOK: [f32; 4] = [35.0, 50.0, 70.0, 95.0];

fn keep_watch() {
    unsafe { windows::Win32::Media::timeBeginPeriod(1) };
    let (mut frame, mut looked, mut last) = (0, 0, Instant::now());
    loop {
        std::thread::sleep(Duration::from_millis(1));
        let now = Instant::now();
        LATE.fetch_max((now - last).as_nanos() as u64, Relaxed);
        last = now;
        let began = BEGAN.load(Relaxed);
        if began != frame {
            (frame, looked) = (began, 0);
        }
        let ms = (base().elapsed().as_nanos() as u64).saturating_sub(began) as f32 / 1e6;
        if began == 0 || looked >= LOOK.len() || ms < LOOK[looked] || ms > 2000.0 {
            continue;
        }
        looked += 1;
        for (who, id) in [("the frame's thread", &MAIN), ("the presenting thread", &PRESENTER)] {
            if let Some(s) = look(id.load(Relaxed), who, ms) {
                SEEN.lock().unwrap_or_else(|p| p.into_inner()).push(s);
            }
        }
        // (Its own pauses are no lateness.)
        last = Instant::now();
    }
}

#[repr(align(16))]
struct Aligned(CONTEXT);

/// Stops a thread for as long as it takes to copy its place and its stack.
/// (Nothing in between may allocate or log: the thread may hold those locks.)
fn look(id: u32, who: &'static str, ms: f32) -> Option<Seen> {
    if id == 0 {
        return None;
    }
    let mut s = Seen { ms, who, at: 0, stack: Box::new([0; 1024]), n: 0 };
    let mut c = Aligned(CONTEXT { ContextFlags: CONTEXT_CONTROL_AMD64, ..Default::default() });
    unsafe {
        let t = OpenThread(THREAD_GET_CONTEXT | THREAD_SUSPEND_RESUME | THREAD_QUERY_INFORMATION, false, id).ok()?;
        if SuspendThread(t) != u32::MAX {
            if GetThreadContext(t, &mut c.0).is_ok() {
                s.at = c.0.Rip;
                let mut m = MEMORY_BASIC_INFORMATION::default();
                if VirtualQuery(Some(c.0.Rsp as *const c_void), &mut m, size_of_val(&m)) != 0 {
                    s.n = ((m.BaseAddress as usize + m.RegionSize - c.0.Rsp as usize) / 8).min(s.stack.len());
                    std::ptr::copy_nonoverlapping(c.0.Rsp as *const u64, s.stack.as_mut_ptr(), s.n);
                }
            }
            ResumeThread(t);
        }
        let _ = CloseHandle(t);
    }
    Some(s)
}

/// `module+offset` of an address in a module; None elsewhere.
fn place(at: u64) -> Option<String> {
    let mut m = HMODULE::default();
    let flags = GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
    unsafe { GetModuleHandleExW(flags, windows::core::PCWSTR(at as *const u16), &mut m) }.ok()?;
    let mut name = [0u16; 260];
    let n = unsafe { GetModuleFileNameW(Some(m), &mut name) } as usize;
    let name = String::from_utf16_lossy(&name[..n]);
    let name = name.rsplit('\\').next().unwrap_or_default().trim_end_matches(".dll").trim_end_matches(".exe").to_string();
    Some(format!("{name}+{:x}", at - m.0 as u64))
}

/// Whether a call is right before `at` (a return address is behind one).
fn after_a_call(at: u64) -> bool {
    let Some(b) = crate::msb::rd::<[u8; 7]>(at as usize - 7) else { return false };
    b[2] == 0xe8 || [0, 1, 3, 4, 5].iter().any(|&i| b[i] == 0xff && b[i + 1] >> 3 & 7 == 2)
}

fn of_seen(s: &Seen) -> String {
    let mut at = vec![place(s.at).unwrap_or(format!("{:x}", s.at))];
    for v in &s.stack[..s.n] {
        if at.len() > 14 {
            break;
        }
        if *v > 0x10000 && *v < 1 << 47 && after_a_call(*v) {
            at.extend(place(*v));
        }
    }
    at.join(" < ")
}

/// The next frame begins. `slow`: how long the last one took, in ms, for the
/// log to tell what was in it.
pub fn next(slow: Option<f32>) {
    let now = Instant::now();
    MAIN.store(unsafe { GetCurrentThreadId() }, Relaxed);
    let was = BEGAN.swap((now - base()).as_nanos() as u64, Relaxed);
    let marks = std::mem::take(&mut *MARKS.lock().unwrap_or_else(|p| p.into_inner()));
    let seen = std::mem::take(&mut *SEEN.lock().unwrap_or_else(|p| p.into_inner()));
    let late = LATE.swap(0, Relaxed) as f32 / 1e6;
    let calls: Vec<String> = COUNTS.iter().zip(CALLS).filter_map(|(c, name)| c.take(name)).collect();
    let Some(ms) = slow.filter(|_| was > 0) else { return };
    let began = base() + Duration::from_nanos(was);
    let took = |m: &Mark| (m.2 - m.1.max(began.min(m.2))).as_secs_f32() * 1e3;
    let of = |f: &dyn Fn(&str) -> bool| marks.iter().filter(|m| f(m.0)).map(took).sum::<f32>();
    let task = |n: &str| ![PRESENT, DRAWING, TOOLING].contains(&n);
    let tooling = of(&|n| n == TOOLING);
    // The longest stretch between two of the mod's tasks.
    let (mut from, mut at, mut gap) = ("the frame's begin", began, (0.0, "", ""));
    for m in marks.iter().filter(|m| task(m.0)) {
        let g = m.1.saturating_duration_since(at).as_secs_f32() * 1e3;
        if g > gap.0 {
            gap = (g, from, m.0);
        }
        (from, at) = (m.0, m.2);
    }
    let g = now.saturating_duration_since(at).as_secs_f32() * 1e3;
    if g > gap.0 {
        gap = (g, from, "its end");
    }
    log!(
        "frames: of those {ms:.0} ms the mod's tasks took {:.1}, the test tooling {tooling:.1}, the mod's drawing {:.1}; the game's Present {:.1}; the longest wait {:.0} ms, from {} to {}; the watch woke {late:.0} ms late at most; {}",
        of(&task) - tooling,
        of(&|n| n == DRAWING),
        of(&|n| n == PRESENT),
        gap.0,
        gap.1,
        gap.2,
        calls.join(", ")
    );
    // (Not in the next frame's time.)
    std::thread::spawn(move || seen.iter().for_each(|s| log!("frames: {:.0} ms in, {}: {}", s.ms, s.who, of_seen(s))));
}
