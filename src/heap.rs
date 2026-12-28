//! Test tooling: who damages the game's heap. The game keeps its small
//! blocks (up to 512 bytes) in chunks of 256 KB, the free ones in a list
//! through their first 8 bytes: a block written after it was freed, or freed
//! twice, makes the game crash at some later allocation that has nothing to
//! do with it. With a file `heap.watch` next to the mod's DLL, its heap's
//! functions are watched from the start on: a damaged block is logged with
//! who had it and who freed it last (addresses found on the stack:
//! candidates, not all real callers), and taken out of the game's way.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{LazyLock, Mutex};

use windows::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION;
use windows::Win32::System::Diagnostics::Debug::{AddVectoredExceptionHandler, EXCEPTION_POINTERS};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{PAGE_PROTECTION_FLAGS, PAGE_READWRITE, VirtualProtect};
use windows::Win32::System::Threading::{GetCurrentThreadId, GetCurrentThreadStackLimits};

use crate::{log, msb::rd};

/// The heap's table of functions in eldenring.exe 2.7.2.x, and what is in
/// it: allocate, the same aligned, reallocate, the same aligned, free.
const TABLE: usize = 0x2be_0f98;
const THERE: [usize; 5] = [0xe1_7910, 0xe1_7920, 0xe1_7930, 0xe1_7940, 0xe1_7950];
static REAL: [AtomicUsize; 5] = [const { AtomicUsize::new(0) }; 5];
static EXE: AtomicUsize = AtomicUsize::new(0);
/// The code of eldenring.exe (its first section).
const CODE: usize = 0x2a0_0000;

const SMALL: usize = 0x200;
const CHUNK: usize = 0x4_0000;
/// A chunk's header at its end: the first free block, how many are in use,
/// where the heap has what their size is, the next and the previous chunk with
/// free ones.
const HEADER: usize = 0x3_ffd0;
const DEPTH: usize = 8;

#[derive(Clone, Copy, Default, PartialEq, Debug)]
enum Is {
    #[default]
    Unknown,
    Used,
    Free,
}

/// A small block: its size, and when, on which thread and by whom it was
/// allocated and freed last.
#[derive(Clone, Copy, Default)]
struct Block {
    is: Is,
    size: u32,
    at: [f32; 2],
    thread: [u32; 2],
    by: [[u32; DEPTH]; 2],
}

static BLOCKS: LazyLock<Mutex<HashMap<usize, Vec<Block>>>> = LazyLock::new(Default::default);
/// The larger blocks in use.
static LARGE: LazyLock<Mutex<BTreeMap<usize, Block>>> = LazyLock::new(Default::default);
thread_local! {
    /// The larger block this thread freed last: a crash in there is about it.
    static FREED: Cell<(usize, Block)> = const { Cell::new((0, Block { is: Is::Unknown, size: 0, at: [0.0; 2], thread: [0; 2], by: [[0; DEPTH]; 2] })) };
}
static CALLS: AtomicU64 = AtomicU64::new(0);
static TICKS: AtomicU64 = AtomicU64::new(0);
static TOLD: AtomicU64 = AtomicU64::new(0);

/// Addresses in the game's code on the stack above `from` (this thread's, up
/// to its top: one that has just started has little of it).
fn callers(from: usize) -> [u32; DEPTH] {
    let base = EXE.load(Relaxed);
    let mut by = [0; DEPTH];
    let mut n = 0;
    let (mut low, mut top) = (0, 0);
    unsafe { GetCurrentThreadStackLimits(&mut low, &mut top) };
    if !(low..top).contains(&from) {
        return by;
    }
    for q in 0..112.min((top - from) / 8) {
        let v = unsafe { ((from + q * 8) as *const usize).read_volatile() }.wrapping_sub(base);
        if v > 0x1000 && v < CODE {
            by[n] = v as u32;
            n += 1;
            if n == DEPTH {
                break;
            }
        }
    }
    by
}

fn step(size: usize) -> usize {
    size.max(1).next_multiple_of(16)
}

/// `p` was allocated (`kept`: with what an older block had in it).
fn used(p: usize, size: usize, kept: bool, stack: usize) {
    if p == 0 {
        return;
    }
    let (chunk, at) = (p & !(CHUNK - 1), p & (CHUNK - 1));
    if size > SMALL {
        if let Ok(mut b) = BLOCKS.lock() {
            b.remove(&chunk);
        }
        let mut k = Block { is: Is::Used, size: size as u32, ..Default::default() };
        (k.at[0], k.thread[0], k.by[0]) = (log::elapsed() as f32, unsafe { GetCurrentThreadId() }, callers(stack));
        if let Ok(mut l) = LARGE.lock() {
            l.insert(p, k);
        }
        return;
    }
    let step = step(size);
    // (With an alignment beyond the size's own it isn't from the chunks.)
    let header = chunk + HEADER;
    let class = rd::<usize>(header + 0x10).filter(|c| (EXE.load(Relaxed)..EXE.load(Relaxed) + 0x800_0000).contains(c));
    if at % step != 0 || at >= HEADER || class.and_then(|c| rd::<usize>(c + 0x10)) != Some(step) {
        return;
    }
    let next = unsafe { (p as *const usize).read_volatile() };
    let by = callers(stack);
    let was = {
        let Ok(mut b) = BLOCKS.lock() else { return };
        let all = b.entry(chunk).or_insert_with(|| vec![Block::default(); CHUNK / step]);
        if all.len() != CHUNK / step {
            *all = vec![Block::default(); CHUNK / step];
        }
        let Some(k) = all.get_mut(at / step) else { return };
        let was = *k;
        *k = Block { is: Is::Used, size: size as u32, ..was };
        (k.at[0], k.thread[0], k.by[0]) = (log::elapsed() as f32, unsafe { GetCurrentThreadId() }, by);
        was
    };
    // The next free block, still in this one's first bytes, is of this chunk.
    if !kept && was.is == Is::Free && next != 0 && next & !(CHUNK - 1) != chunk {
        tell("was written after it was freed", p, step, &was, by);
        mend(header, next);
    }
}

/// `p` is about to be freed. False: it is free already.
fn free(p: usize, stack: usize) -> bool {
    let (chunk, at) = (p & !(CHUNK - 1), p & (CHUNK - 1));
    let by = callers(stack);
    let (was, step) = {
        let Ok(mut b) = BLOCKS.lock() else { return true };
        let Some(all) = b.get_mut(&chunk) else {
            drop(b);
            if let Ok(mut l) = LARGE.lock() {
                FREED.set((p, l.remove(&p).unwrap_or_default()));
            }
            return true;
        };
        let step = CHUNK / all.len();
        let Some(k) = all.get_mut(at / step).filter(|_| at % step == 0) else { return true };
        let was = *k;
        k.is = Is::Free;
        (k.at[1], k.thread[1], k.by[1]) = (log::elapsed() as f32, unsafe { GetCurrentThreadId() }, by);
        (was, step)
    };
    if was.is == Is::Free && listed(p, chunk) {
        tell("is freed a second time", p, step, &was, by);
        return false;
    }
    true
}

/// `p` is in its chunk's list of free blocks.
fn listed(p: usize, chunk: usize) -> bool {
    let mut at = rd::<usize>(chunk + HEADER).unwrap_or(0);
    for _ in 0..CHUNK / 16 {
        if at == p {
            return true;
        }
        if at & !(CHUNK - 1) != chunk {
            return false;
        }
        at = rd::<usize>(at).unwrap_or(0);
    }
    false
}

/// Takes a chunk with a broken list out of the game's lists, as the game
/// does with a full one: its free blocks are lost, nothing else.
fn mend(header: usize, broken: usize) {
    unsafe {
        let h = header as *mut usize;
        if h.read_volatile() != broken {
            log!("heap: its chunk goes on elsewhere, left alone");
            return;
        }
        h.write_volatile(0);
        let (next, prev) = (h.add(3).read_volatile(), h.add(4).read_volatile());
        ((next + 8) as *mut usize).write_volatile(prev);
        (prev as *mut usize).write_volatile(next);
    }
}

fn names(by: [u32; DEPTH]) -> String {
    by.iter().filter(|v| **v != 0).map(|v| format!("{v:x}")).collect::<Vec<_>>().join(" ")
}

fn tell(what: &str, p: usize, step: usize, was: &Block, by: [u32; DEPTH]) {
    let n = TOLD.fetch_add(1, Relaxed);
    if n >= 20 {
        return;
    }
    let here = unsafe { GetCurrentThreadId() };
    log!("heap: block {p:#x} ({step} bytes) {what}; now thread {here}: {}", names(by));
    log!("heap:   {:?}, allocated ({} bytes) at {:.3} by thread {}: {}", was.is, was.size, was.at[0], was.thread[0], names(was.by[0]));
    log!("heap:   freed at {:.3} by thread {}: {}", was.at[1], was.thread[1], names(was.by[1]));
    let near = |i: isize| {
        let q = p.wrapping_add_signed(i * step as isize);
        let b = BLOCKS.lock().ok()?.get(&(p & !(CHUNK - 1)))?.get((q & (CHUNK - 1)) / step).copied()?;
        (q & !(CHUNK - 1) == p & !(CHUNK - 1)).then_some((q, b))
    };
    for i in (-3..=3).filter(|i| *i != 0) {
        if let Some((q, b)) = near(i) {
            let last = usize::from(b.is == Is::Free);
            log!("heap:   {q:#x} {:?} ({} bytes) since {:.3}, thread {}: {}", b.is, b.size, b.at[last], b.thread[last], names(b.by[last]));
        }
    }
    dump(p.saturating_sub(0x80), 0x140);
}

/// The larger blocks around `p`.
fn around(p: usize) {
    let Ok(l) = LARGE.lock() else { return };
    for (q, b) in l.range(..=p).rev().take(2).chain(l.range(p + 1..).take(1)) {
        log!("heap:   {q:#x} to {:#x} in use since {:.3}, thread {}: {}", q + b.size as usize, b.at[0], b.thread[0], names(b.by[0]));
    }
}

fn dump(from: usize, len: usize) {
    for a in (from & !15..from + len).step_by(16) {
        let Some(b) = rd::<[u8; 16]>(a) else { continue };
        let hex: Vec<_> = b.chunks(8).map(|c| c.iter().map(|x| format!("{x:02x}")).collect::<String>()).collect();
        let text: String = b.iter().map(|x| if x.is_ascii_graphic() { *x as char } else { '.' }).collect();
        log!("heap:   {a:#x} {} {text}", hex.join(" "));
    }
}

/// Counts a call and what it cost here (in processor ticks).
fn cost(from: u64) {
    let t = unsafe { std::arch::x86_64::_rdtsc() } - from;
    let all = TICKS.fetch_add(t, Relaxed);
    let n = CALLS.fetch_add(1, Relaxed) + 1;
    if n % (1 << 23) == 0 {
        let chunks = BLOCKS.lock().map_or(0, |b| b.len());
        log!("heap: {} million calls, {} ticks each, {chunks} chunks", n >> 20, all / n);
    }
}

macro_rules! real {
    ($i:expr, ($($t:ty),*)) => {
        std::mem::transmute::<usize, unsafe extern "system" fn($($t),*) -> usize>(REAL[$i].load(Relaxed))
    };
}

fn ticks() -> u64 {
    unsafe { std::arch::x86_64::_rdtsc() }
}

unsafe extern "system" fn alloc(heap: usize, size: usize, c: usize, d: usize) -> usize {
    let p = unsafe { real!(0, (usize, usize, usize, usize))(heap, size, c, d) };
    let t = ticks();
    used(p, size, false, &raw const p as usize);
    cost(t);
    p
}

unsafe extern "system" fn alloc_aligned(heap: usize, size: usize, align: usize, d: usize) -> usize {
    let p = unsafe { real!(1, (usize, usize, usize, usize))(heap, size, align, d) };
    let t = ticks();
    used(p, size, false, &raw const p as usize);
    cost(t);
    p
}

unsafe extern "system" fn again(heap: usize, old: usize, size: usize, d: usize) -> usize {
    free(old, &raw const old as usize);
    let p = unsafe { real!(2, (usize, usize, usize, usize))(heap, old, size, d) };
    used(p, size, true, &raw const p as usize);
    p
}

unsafe extern "system" fn again_aligned(heap: usize, old: usize, size: usize, align: usize) -> usize {
    free(old, &raw const old as usize);
    let p = unsafe { real!(3, (usize, usize, usize, usize))(heap, old, size, align) };
    used(p, size, true, &raw const p as usize);
    p
}

unsafe extern "system" fn release(heap: usize, p: usize, c: usize, d: usize) -> usize {
    let t = ticks();
    let goes = p == 0 || free(p, &raw const t as usize);
    cost(t);
    if goes { unsafe { real!(4, (usize, usize, usize, usize))(heap, p, c, d) } } else { 0 }
}

/// Logs the first access violations in the game's code: the registers, and
/// the memory they point at.
unsafe extern "system" fn crash(info: *mut EXCEPTION_POINTERS) -> i32 {
    static SEEN: AtomicU64 = AtomicU64::new(0);
    let (rec, c) = unsafe { (&*(*info).ExceptionRecord, &*(*info).ContextRecord) };
    let at = (c.Rip as usize).wrapping_sub(EXE.load(Relaxed));
    if rec.ExceptionCode != EXCEPTION_ACCESS_VIOLATION || at >= CODE || SEEN.fetch_add(1, Relaxed) >= 3 {
        return 0;
    }
    log!("heap: access violation at {at:x}: {}", names(callers(c.Rsp as usize)));
    let (p, b) = FREED.get();
    log!("heap: this thread freed {p:#x} last ({} bytes, since {:.3} in use, thread {}: {})", b.size, b.at[0], b.thread[0], names(b.by[0]));
    if b.size > 0 {
        dump(p, (b.size as usize).min(0x1000) + 0x100);
    }
    let regs = [("rax", c.Rax), ("rbx", c.Rbx), ("rcx", c.Rcx), ("rdx", c.Rdx), ("rsi", c.Rsi), ("rdi", c.Rdi), ("r8", c.R8), ("r9", c.R9), ("r10", c.R10), ("r14", c.R14), ("r15", c.R15)];
    for (name, v) in regs {
        log!("heap: {name} {v:#x}");
        let v = v as usize;
        if rd::<u64>(v).is_some() && !(EXE.load(Relaxed)..EXE.load(Relaxed) + 0x800_0000).contains(&v) {
            around(v);
            dump(v.saturating_sub(0x40), 0x100);
        }
    }
    0
}

/// Watches the heap, if `heap.watch` is there.
pub fn start(dir: &std::path::Path) {
    if !dir.join("heap.watch").exists() {
        return;
    }
    let Ok(base) = unsafe { GetModuleHandleW(None) }.map(|h| h.0 as usize) else { return };
    let slot = |i: usize| (base + TABLE + 8 * i) as *mut usize;
    if (0..5).any(|i| rd::<usize>(slot(i) as usize) != Some(base + THERE[i])) {
        log!("heap: not this version's functions, not watched");
        return;
    }
    EXE.store(base, Relaxed);
    type Any = unsafe extern "system" fn(usize, usize, usize, usize) -> usize;
    let ours: [Any; 5] = [alloc, alloc_aligned, again, again_aligned, release];
    let mut was = PAGE_PROTECTION_FLAGS::default();
    unsafe {
        AddVectoredExceptionHandler(1, Some(crash));
        if VirtualProtect(slot(0) as *const _, 40, PAGE_READWRITE, &mut was).is_err() {
            log!("heap: its table can't be written, not watched");
            return;
        }
        for i in 0..5 {
            REAL[i].store(slot(i).read(), Relaxed);
        }
        for i in 0..5 {
            slot(i).write_volatile(ours[i] as *const () as usize);
        }
        let _ = VirtualProtect(slot(0) as *const _, 40, was, &mut was);
    }
    log!("heap: watched");
}
