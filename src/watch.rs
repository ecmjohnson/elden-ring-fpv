//! Test tooling: which game code writes a value. A hardware write
//! watchpoint (debug register 0) on every thread of the game for a few
//! seconds; a vectored exception handler counts the instruction addresses
//! that wrote it (the address after the write), and `report` logs them as
//! offsets into eldenring.exe. Started by the test script (`watch_block`),
//! never in normal play.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use windows::Win32::Foundation::{CloseHandle, EXCEPTION_SINGLE_STEP};
use windows::Win32::System::Diagnostics::Debug::{
    AddVectoredExceptionHandler, CONTEXT, CONTEXT_DEBUG_REGISTERS_AMD64, EXCEPTION_POINTERS, GetThreadContext,
    SetThreadContext,
};
use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    GetCurrentProcessId, GetCurrentThreadId, OpenThread, ResumeThread, SuspendThread, THREAD_GET_CONTEXT, THREAD_SET_CONTEXT,
    THREAD_SUSPEND_RESUME,
};

use crate::log;

const SLOTS: usize = 32;
static RIPS: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static COUNTS: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static VALUES: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static ADDR: AtomicUsize = AtomicUsize::new(0);
/// The first writes' call stacks: return addresses into eldenring.exe
/// found on the stack (a rough unwind: candidates, not all real frames).
const DEPTH: usize = 8;
static STACKS: [[AtomicU64; DEPTH]; SLOTS] = [const { [const { AtomicU64::new(0) }; DEPTH] }; SLOTS];
static EXE: AtomicU64 = AtomicU64::new(0);
static HANDLER: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" fn handler(info: *mut EXCEPTION_POINTERS) -> i32 {
    const CONTINUE_SEARCH: i32 = 0;
    const CONTINUE_EXECUTION: i32 = -1;
    unsafe {
        let rec = &*(*info).ExceptionRecord;
        let ctx = &mut *(*info).ContextRecord;
        if rec.ExceptionCode != EXCEPTION_SINGLE_STEP || ctx.Dr6 & 1 == 0 {
            return CONTINUE_SEARCH;
        }
        ctx.Dr6 = 0;
        let rip = ctx.Rip;
        let addr = ADDR.load(Ordering::Relaxed);
        let value = if addr != 0 { (addr as *const u32).read_volatile() as u64 } else { 0 };
        for i in 0..SLOTS {
            let cur = RIPS[i].load(Ordering::Relaxed);
            let fresh = cur == 0 && RIPS[i].compare_exchange(0, rip, Ordering::Relaxed, Ordering::Relaxed).is_ok();
            if fresh {
                let base = EXE.load(Ordering::Relaxed);
                let mut k = 0;
                for q in 0..96u64 {
                    let v = ((ctx.Rsp + q * 8) as *const u64).read_volatile();
                    if v > base + 0x1000 && v < base + 0x800_0000 {
                        STACKS[i][k].store(v, Ordering::Relaxed);
                        k += 1;
                        if k == DEPTH {
                            break;
                        }
                    }
                }
            }
            if cur == rip || fresh {
                COUNTS[i].fetch_add(1, Ordering::Relaxed);
                VALUES[i].store(value, Ordering::Relaxed);
                break;
            }
        }
        CONTINUE_EXECUTION
    }
}

/// Sets (or clears, with `addr` 0) debug register 0 as a 4-byte write
/// watchpoint on every thread but the calling one.
fn set_all_threads(addr: usize) -> u32 {
    let mut n = 0;
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) else { return 0 };
        let pid = GetCurrentProcessId();
        let me = GetCurrentThreadId();
        let mut te = THREADENTRY32 { dwSize: std::mem::size_of::<THREADENTRY32>() as u32, ..Default::default() };
        let mut ok = Thread32First(snap, &mut te).is_ok();
        while ok {
            if te.th32OwnerProcessID == pid && te.th32ThreadID != me {
                if let Ok(t) = OpenThread(THREAD_GET_CONTEXT | THREAD_SET_CONTEXT | THREAD_SUSPEND_RESUME, false, te.th32ThreadID) {
                    if SuspendThread(t) != u32::MAX {
                        let mut ctx = CONTEXT { ContextFlags: CONTEXT_DEBUG_REGISTERS_AMD64, ..Default::default() };
                        if GetThreadContext(t, &mut ctx).is_ok() {
                            if addr != 0 {
                                ctx.Dr0 = addr as u64;
                                // L0, RW0 = 01 (write), LEN0 = 11 (4 bytes)
                                ctx.Dr7 = (ctx.Dr7 & !0xF_0003) | 1 | (0b01 << 16) | (0b11 << 18);
                            } else {
                                ctx.Dr0 = 0;
                                ctx.Dr7 &= !0xF_0003;
                            }
                            if SetThreadContext(t, &ctx).is_ok() {
                                n += 1;
                            }
                        }
                        ResumeThread(t);
                    }
                    let _ = CloseHandle(t);
                }
            }
            ok = Thread32Next(snap, &mut te).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    n
}

/// Watches the 4 bytes at `addr` for `secs` seconds from a thread of its
/// own (so the game's threads, the caller's included, all get it).
pub fn start(addr: usize, secs: f32) {
    if HANDLER.load(Ordering::Relaxed) == 0 {
        let h = unsafe { AddVectoredExceptionHandler(1, Some(handler)) };
        HANDLER.store(h as usize, Ordering::Relaxed);
    }
    for i in 0..SLOTS {
        RIPS[i].store(0, Ordering::Relaxed);
        COUNTS[i].store(0, Ordering::Relaxed);
    }
    for st in &STACKS {
        for v in st {
            v.store(0, Ordering::Relaxed);
        }
    }
    EXE.store(unsafe { GetModuleHandleW(None) }.map(|h| h.0 as u64).unwrap_or(0), Ordering::Relaxed);
    ADDR.store(addr, Ordering::Relaxed);
    std::thread::spawn(move || {
        let n = set_all_threads(addr);
        log!("watch: write watchpoint on {addr:#x} set on {n} threads for {secs} s");
        std::thread::sleep(std::time::Duration::from_secs_f32(secs));
        let n = set_all_threads(0);
        ADDR.store(0, Ordering::Relaxed);
        log!("watch: cleared on {n} threads");
        report();
    });
}

/// Logs every instruction that wrote the value, as an offset into
/// eldenring.exe (the address after the writing instruction).
fn report() {
    let base = unsafe { GetModuleHandleW(None) }.map(|h| h.0 as u64).unwrap_or(0);
    for i in 0..SLOTS {
        let rip = RIPS[i].load(Ordering::Relaxed);
        if rip == 0 {
            break;
        }
        log!(
            "watch: written {} times by the instruction before {rip:#x} (exe+{:#x}, va {:#x}), last value {:#x}",
            COUNTS[i].load(Ordering::Relaxed),
            rip.wrapping_sub(base),
            rip.wrapping_sub(base) + 0x1_4000_0000,
            VALUES[i].load(Ordering::Relaxed)
        );
        let stack: Vec<String> = STACKS[i]
            .iter()
            .map(|v| v.load(Ordering::Relaxed))
            .filter(|v| *v != 0)
            .map(|v| format!("{:#x}", v - base + 0x1_4000_0000))
            .collect();
        log!("watch:   stack candidates (va): {}", stack.join(" "));
    }
}
