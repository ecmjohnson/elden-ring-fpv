//! Test tooling: what the mod, libfpv and the game hold in memory, lap after
//! lap of a long flight (`cruise`, `fly laps`; docs/TESTING.md, "Memory").
//!
//! The mod's own memory and libfpv.dll's are counted block by block: the
//! mod's by its allocator, libfpv's by the C library's functions that it
//! imports. Of libfpv's server and of the whole game Windows tells the
//! private bytes, the handles and the threads, and of the game what it has on
//! the graphics card.

use std::alloc::{GlobalAlloc, Layout, System};
use std::ffi::{CStr, c_void};
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering::Relaxed};

use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO, IDXGIAdapter3, IDXGIFactory1};
use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Memory::{PAGE_PROTECTION_FLAGS, PAGE_READWRITE, VirtualProtect};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId, GetProcessHandleCount, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::core::{Interface, s, w};

use crate::log;

/// Bytes and blocks in use.
struct Count(AtomicI64, AtomicI64);

impl Count {
    fn add(&self, bytes: i64, blocks: i64) {
        self.0.fetch_add(bytes, Relaxed);
        self.1.fetch_add(blocks, Relaxed);
    }
}

static MOD: Count = Count(AtomicI64::new(0), AtomicI64::new(0));
static LIBFPV: Count = Count(AtomicI64::new(0), AtomicI64::new(0));

/// The mod's allocator, counted.
pub struct Counting;

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        MOD.add(l.size() as i64, 1);
        unsafe { System.alloc(l) }
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        MOD.add(l.size() as i64, 1);
        unsafe { System.alloc_zeroed(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        MOD.add(-(l.size() as i64), -1);
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        MOD.add(new as i64 - l.size() as i64, 0);
        unsafe { System.realloc(p, l, new) }
    }
}

/// The C library's functions as libfpv.dll had them: malloc, calloc, realloc,
/// free, and the library's `_msize`.
static REAL: [AtomicUsize; 5] = [const { AtomicUsize::new(0) }; 5];

unsafe fn size(p: *mut c_void) -> i64 {
    if p.is_null() {
        return 0;
    }
    let f: unsafe extern "C" fn(*mut c_void) -> usize = unsafe { std::mem::transmute(REAL[4].load(Relaxed)) };
    unsafe { f(p) as i64 }
}

unsafe extern "C" fn malloc(n: usize) -> *mut c_void {
    let f: unsafe extern "C" fn(usize) -> *mut c_void = unsafe { std::mem::transmute(REAL[0].load(Relaxed)) };
    let p = unsafe { f(n) };
    LIBFPV.add(unsafe { size(p) }, !p.is_null() as i64);
    p
}

unsafe extern "C" fn calloc(n: usize, of: usize) -> *mut c_void {
    let f: unsafe extern "C" fn(usize, usize) -> *mut c_void = unsafe { std::mem::transmute(REAL[1].load(Relaxed)) };
    let p = unsafe { f(n, of) };
    LIBFPV.add(unsafe { size(p) }, !p.is_null() as i64);
    p
}

unsafe extern "C" fn realloc(p: *mut c_void, n: usize) -> *mut c_void {
    let f: unsafe extern "C" fn(*mut c_void, usize) -> *mut c_void = unsafe { std::mem::transmute(REAL[2].load(Relaxed)) };
    let was = unsafe { size(p) };
    let q = unsafe { f(p, n) };
    if !q.is_null() || n == 0 {
        LIBFPV.add(unsafe { size(q) } - was, !q.is_null() as i64 - !p.is_null() as i64);
    }
    q
}

unsafe extern "C" fn free(p: *mut c_void) {
    let f: unsafe extern "C" fn(*mut c_void) = unsafe { std::mem::transmute(REAL[3].load(Relaxed)) };
    LIBFPV.add(-unsafe { size(p) }, -(!p.is_null() as i64));
    unsafe { f(p) }
}

/// Counts libfpv.dll's memory from here on: ours in its table of imports. (What
/// it holds from its start is not in the count; its frees of that are.)
pub fn watch_libfpv() {
    let ours: [(&CStr, usize); 4] = [
        (c"malloc", malloc as *const () as usize),
        (c"calloc", calloc as *const () as usize),
        (c"realloc", realloc as *const () as usize),
        (c"free", free as *const () as usize),
    ];
    let done = unsafe {
        let Ok(base) = GetModuleHandleW(w!("libfpv.dll")) else { return };
        let Some(msize) = GetModuleHandleW(w!("msvcrt.dll")).ok().and_then(|m| GetProcAddress(m, s!("_msize"))) else { return };
        REAL[4].store(msize as usize, Relaxed);
        ours.iter().enumerate().filter(|(i, (name, to))| import(base, name).is_some_and(|slot| swap(slot, *to, &REAL[*i]))).count()
    };
    log!("memory: {done} of 4 of libfpv.dll's memory functions are counted");
}

/// Where libfpv.dll keeps the address of a function it imports by name.
unsafe fn import(base: HMODULE, name: &CStr) -> Option<*mut usize> {
    unsafe {
        let b = base.0 as usize;
        let at = |rva: usize| b + rva;
        let read = |a: usize| (a as *const u32).read_unaligned() as usize;
        let pe = at(read(b + 0x3c));
        let mut d = at(read(pe + 24 + 112 + 8));
        while read(d + 12) != 0 {
            let names = at(if read(d) != 0 { read(d) } else { read(d + 16) });
            let slots = at(read(d + 16)) as *mut usize;
            for i in 0.. {
                let n = ((names + 8 * i) as *const usize).read();
                if n == 0 {
                    break;
                }
                if n >> 63 == 0 && CStr::from_ptr(at(n + 2) as *const _) == name {
                    return Some(slots.add(i));
                }
            }
            d += 20;
        }
        None
    }
}

unsafe fn swap(slot: *mut usize, to: usize, real: &AtomicUsize) -> bool {
    let mut was = PAGE_PROTECTION_FLAGS::default();
    unsafe {
        // Ours already (the unit tests start the mod more than once).
        if slot.read() == to {
            return true;
        }
        if VirtualProtect(slot as *const _, 8, PAGE_READWRITE, &mut was).is_err() {
            return false;
        }
        real.store(slot.read(), Relaxed);
        slot.write_volatile(to);
        VirtualProtect(slot as *const _, 8, was, &mut was).is_ok()
    }
}

const N: usize = 10;
/// What is measured, how many of its units make one that is told, and by how
/// much it may grow in a lap (in what is told).
const WHAT: [(&str, f64, &str, f64); N] = [
    ("the mod", 1024.0, " KB", 40.0),
    ("the mod's blocks", 1.0, "", 60.0),
    ("libfpv.dll", 1024.0, " KB", 80.0),
    ("libfpv.dll's blocks", 1.0, "", 60.0),
    ("libfpv's server", 1048576.0, " MB", 0.5),
    ("its handles", 1.0, "", 3.0),
    ("the game", 1048576.0, " MB", 60.0),
    ("its handles and the mod's", 1.0, "", 400.0),
    ("their threads", 1.0, "", 1.0),
    ("on the graphics card", 1048576.0, " MB", 60.0),
];

/// What Windows tells: from the fifth on.
static SAMPLE: Mutex<[i64; N]> = Mutex::new([0; N]);
static SAMPLING: std::sync::Once = std::sync::Once::new();

unsafe fn process(h: HANDLE) -> (i64, i64) {
    let mut m = PROCESS_MEMORY_COUNTERS_EX { cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32, ..Default::default() };
    let mut handles = 0;
    unsafe {
        let _ = GetProcessMemoryInfo(h, (&raw mut m).cast::<PROCESS_MEMORY_COUNTERS>(), m.cb);
        let _ = GetProcessHandleCount(h, &mut handles);
    }
    (m.PrivateUsage as i64, handles as i64)
}

/// The server's process and the game's threads.
unsafe fn processes() -> (Option<u32>, i64) {
    let (mut server, mut threads) = (None, 0);
    unsafe {
        let Ok(all) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return (None, 0) };
        let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut more = Process32FirstW(all, &mut e).is_ok();
        while more {
            let end = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(0);
            if e.th32ProcessID == GetCurrentProcessId() {
                threads = e.cntThreads as i64;
            } else if String::from_utf16_lossy(&e.szExeFile[..end]).eq_ignore_ascii_case("libfpv-server.exe") {
                server = Some(e.th32ProcessID);
            }
            more = Process32NextW(all, &mut e).is_ok();
        }
        let _ = CloseHandle(all);
    }
    (server, threads)
}

/// Asks Windows once a second, off the game's threads.
fn sample() {
    SAMPLING.call_once(|| {
        std::thread::spawn(|| unsafe {
            let factory: Option<IDXGIFactory1> = CreateDXGIFactory1().ok();
            let cards: Vec<IDXGIAdapter3> = (0..8).map_while(|i| factory.as_ref()?.EnumAdapters1(i).ok()).filter_map(|a| a.cast().ok()).collect();
            loop {
                let (id, threads) = processes();
                let server = id.and_then(|id| OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, id).ok()).map_or((0, 0), |h| {
                    let p = process(h);
                    let _ = CloseHandle(h);
                    p
                });
                let game = process(GetCurrentProcess());
                let used = |a: &IDXGIAdapter3| {
                    let mut i = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
                    a.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut i).map_or(0, |_| i.CurrentUsage as i64)
                };
                let card = cards.iter().map(used).max().unwrap_or(0);
                if let Ok(mut s) = SAMPLE.lock() {
                    s[4..].copy_from_slice(&[server.0, server.1, game.0, game.1, threads, card]);
                }
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
        });
    });
}

fn now() -> [i64; N] {
    let mut n = SAMPLE.lock().map_or([0; N], |s| *s);
    for (i, c) in [&MOD, &LIBFPV].into_iter().enumerate() {
        n[2 * i] = c.0.load(Relaxed);
        n[2 * i + 1] = c.1.load(Relaxed);
    }
    n
}

fn told(v: &[f64; N], sign: bool) -> String {
    let one = |i: usize| {
        let (name, unit, of, _) = WHAT[i];
        let v = v[i] / unit;
        if sign { format!("{name} {v:+.1}{of}") } else { format!("{name} {v:.0}{of}") }
    };
    (0..N).map(one).collect::<Vec<_>>().join(", ")
}

/// The laps of a flight: what was held at each of its points, each time.
#[derive(Default)]
pub struct Laps(Vec<Vec<[i64; N]>>);

impl Laps {
    pub fn new() -> Self {
        sample();
        Self::default()
    }

    /// At the `point`th point of this lap.
    pub fn at(&mut self, point: usize) {
        let was = now()[0];
        let held = crate::mesh::trim();
        let n = now();
        if self.0.len() <= point {
            self.0.resize(point + 1, Vec::new());
        }
        self.0[point].push(n);
        log!("memory: lap {} point {point}: {}", self.0[point].len(), told(&n.map(|v| v as f64), false));
        log!("memory: the mesh's tables hold {held}; {} KB of spare room given back", (was - n[0]) / 1024);
    }

    /// Whether anything grows, from the second lap on (the first fills the
    /// caches): what a lap adds at each point, of all the points the one in the
    /// middle; and what it adds to the least that was held anywhere in a lap.
    /// What is held at a moment goes up and down with what is being loaded: only
    /// what grows by both does, and each by more than its own ups and downs
    /// explain (twice its error; libfpv's server wanders by 2 MB from lap to
    /// lap, libfpv.dll by as much at a point). The least's error is its line's,
    /// which two laps don't have, the middle's how much the points differ.
    pub fn report(&self) {
        let laps = self.0.iter().map(Vec::len).min().unwrap_or(0);
        if laps < 3 {
            log!("memory: {laps} laps are too few to tell what grows");
            return;
        }
        let grows = self.grows(laps);
        if grows.is_empty() {
            log!("memory: nothing grows");
        } else {
            log!("memory: grows: {}", grows.join(", "));
        }
    }

    /// What grows in the first `laps` laps, three at least.
    fn grows(&self, laps: usize) -> Vec<&'static str> {
        let (mut middle, mut apart) = ([0.0; N], [0.0; N]);
        let (mut least, mut error) = ([0.0; N], [0.0; N]);
        for i in 0..N {
            let of = |p: &Vec<[i64; N]>| p[1..laps].iter().map(|v| v[i] as f64).collect::<Vec<_>>();
            let mut all: Vec<f64> = self.0.iter().map(|p| line(&of(p)).0).collect();
            all.sort_by(f64::total_cmp);
            middle[i] = all[all.len() / 2];
            apart[i] = middles_error(&all);
            let floor = |lap: usize| self.0.iter().map(|p| p[lap][i] as f64).fold(f64::MAX, f64::min);
            (least[i], error[i]) = line(&(1..laps).map(floor).collect::<Vec<_>>());
        }
        log!("memory: a lap adds, from the second on ({laps} laps, {} points): {}", self.0.len(), told(&middle, true));
        log!("memory: with an error of: {}", told(&apart, false));
        log!("memory: and to the least that is held: {}", told(&least, true));
        log!("memory: with an error of: {}", told(&error, false));
        let grows = |i: &usize| {
            let i = *i;
            middle[i].min(least[i]) / WHAT[i].1 > WHAT[i].3 && middle[i] > 2.0 * apart[i] && least[i] > 2.0 * error[i]
        };
        (0..N).filter(grows).map(|i| WHAT[i].0).collect()
    }
}

/// The standard error of the middle one of the numbers `v`, from how much they
/// differ (none with fewer than two): a mean's, and a quarter more.
fn middles_error(v: &[f64]) -> f64 {
    let n = v.len() as f64;
    if n < 2.0 {
        return 0.0;
    }
    let mean = v.iter().sum::<f64>() / n;
    1.2533 * (v.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1.0) / n).sqrt()
}

/// The line through the numbers `v`, one step apart: how steep it is, and the
/// standard error of that (none with fewer than three).
fn line(v: &[f64]) -> (f64, f64) {
    let n = v.len() as f64;
    let (mx, my) = ((n - 1.0) / 2.0, v.iter().sum::<f64>() / n);
    let over: f64 = v.iter().enumerate().map(|(k, x)| (k as f64 - mx) * (x - my)).sum();
    let under: f64 = (0..v.len()).map(|k| (k as f64 - mx).powi(2)).sum();
    if under == 0.0 {
        return (0.0, 0.0);
    }
    let steep = over / under;
    let off: f64 = v.iter().enumerate().map(|(k, x)| (x - my - steep * (k as f64 - mx)).powi(2)).sum();
    (steep, if v.len() > 2 { (off / (n - 2.0) / under).sqrt() } else { 0.0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// libfpv.dll's KB in F88's three laps on 2026-12-28, which the rule took
    /// for growth when it knew of no error in two laps: 81 KB a lap.
    const F88: [[i64; 3]; 19] = [
        [20324, 22215, 21201], [21462, 21434, 22079], [21304, 21021, 21687], [21869, 21275, 22019],
        [21858, 21307, 20661], [21526, 22177, 22258], [21469, 21776, 22081], [21249, 22011, 21928],
        [21394, 22118, 22029], [22599, 22029, 21734], [22023, 21049, 22075], [21333, 21990, 21890],
        [22336, 21440, 21296], [21681, 20668, 21605], [21061, 21569, 21532], [21657, 20482, 21572],
        [21450, 21958, 22044], [22037, 21549, 21223], [22111, 21073, 22071],
    ];

    /// The laps with `leak` KB more each time, and the mod's own memory with
    /// `steady` KB more.
    fn laps(leak: i64, steady: i64) -> Laps {
        let at = |v: [i64; 3]| (0..3).map(move |lap| {
            let mut n = [0; N];
            (n[0], n[2]) = ((9000 + steady * lap) * 1024, (v[lap as usize] + leak * lap) * 1024);
            n
        });
        Laps(F88.iter().map(|v| at(*v).collect()).collect())
    }

    #[test]
    fn ups_and_downs_are_no_leak_and_a_leak_among_them_is_found() {
        assert!(laps(0, 0).grows(3).is_empty());
        assert_eq!(laps(4 * 80, 0).grows(3), ["libfpv.dll"]);
        assert!(laps(0, 39).grows(3).is_empty(), "within its limit");
        assert_eq!(laps(0, 41).grows(3), ["the mod"], "the same at every point: no error, a leak at once");
    }
}
