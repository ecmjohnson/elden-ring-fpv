//! Calls to Windows and Direct3D that fail when a test wants them to: what
//! the mod does when the memory, the device or an export isn't there.
//!
//! - Functions of Windows' DLLs ([`IMPORTS`]) go through this program's
//!   import table, whose entries [`failing`] points at a hook. The DLLs'
//!   own calls to each other stay as they are.
//! - Methods of COM objects ([`METHODS`]) go through the object's table of
//!   functions: [`watch`] gives the object a copy with the hooks in it, and
//!   whatever it makes from then on is watched too.
//!
//! A hook calls the function it stands for, unless this thread's test wants
//! this call to fail.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::{GUID, IUnknown_Vtbl, Interface};

/// E_OUTOFMEMORY.
const NO_MEMORY: usize = 0x8007_000e;

/// The functions that can fail: the name, what it returns then, and which
/// argument is where the object it makes goes (watched from then on).
const IMPORTS: [(&str, usize, Option<usize>); 26] = [
    ("D3D12CreateDevice", NO_MEMORY, Some(3)),
    ("CreateDXGIFactory1", NO_MEMORY, Some(1)),
    ("D3D12SerializeRootSignature", NO_MEMORY, Some(2)),
    ("D3DCompile", NO_MEMORY, Some(9)),
    ("CreateEventW", 0, None),
    ("CreateWindowExW", 0, None),
    ("GetModuleHandleW", 0, None),
    ("GetModuleHandleExW", 0, None),
    ("GetModuleFileNameW", 0, None),
    ("GetProcAddress", 0, None),
    ("LoadLibraryW", 0, None),
    ("LoadLibraryExW", 0, None),
    ("VirtualAlloc", 0, None),
    ("VirtualQuery", 0, None),
    ("VirtualProtect", 0, None),
    ("CreateThread", 0, None),
    ("GetFileVersionInfoW", 0, None),
    ("VerQueryValueW", 0, None),
    ("MapVirtualKeyW", 0, None),
    ("GetClientRect", 0, None),
    ("GetDpiForWindow", 0, None),
    ("SetWindowLongPtrW", 0, None),
    // MMSYSERR_NODRIVER
    ("waveOutOpen", 6, None),
    ("waveOutWrite", 6, None),
    ("RegisterClassExW", 0, None),
    ("GetCursorPos", 0, None),
];

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Kind {
    Device,
    Queue,
    Resource,
    Allocator,
    List,
    Fence,
    Factory,
    SwapChain,
    /// Nothing of it fails.
    Other,
}

impl Kind {
    /// Whether an object asked for as `iid` has this kind's functions.
    fn is(self, iid: &GUID) -> bool {
        *iid == match self {
            Kind::Device => ID3D12Device::IID,
            Kind::Queue => ID3D12CommandQueue::IID,
            Kind::Resource => ID3D12Resource::IID,
            Kind::Allocator => ID3D12CommandAllocator::IID,
            Kind::List => ID3D12GraphicsCommandList::IID,
            Kind::Fence => ID3D12Fence::IID,
            Kind::Factory => IDXGIFactory2::IID,
            // (A swap chain is watched as it is made: `method_call`.)
            Kind::SwapChain | Kind::Other => GUID::zeroed(),
        }
    }
}

/// A method: whose it is, its name and place in the table of functions,
/// and what it makes (put where its last argument points).
type Method = (Kind, &'static str, usize, Option<(usize, Kind)>);

macro_rules! at {
    ($table:ty, $method:ident) => {
        std::mem::offset_of!($table, $method) / size_of::<usize>()
    };
}

const METHODS: [Method; 22] = [
    (Kind::Device, "CreateCommandQueue", at!(ID3D12Device_Vtbl, CreateCommandQueue), Some((3, Kind::Queue))),
    (Kind::Device, "CreateCommandAllocator", at!(ID3D12Device_Vtbl, CreateCommandAllocator), Some((3, Kind::Allocator))),
    (Kind::Device, "CreateGraphicsPipelineState", at!(ID3D12Device_Vtbl, CreateGraphicsPipelineState), Some((3, Kind::Other))),
    (Kind::Device, "CreateCommandList", at!(ID3D12Device_Vtbl, CreateCommandList), Some((6, Kind::List))),
    (Kind::Device, "CreateDescriptorHeap", at!(ID3D12Device_Vtbl, CreateDescriptorHeap), Some((3, Kind::Other))),
    (Kind::Device, "CreateRootSignature", at!(ID3D12Device_Vtbl, CreateRootSignature), Some((5, Kind::Other))),
    (Kind::Device, "CreateCommittedResource", at!(ID3D12Device_Vtbl, CreateCommittedResource), Some((7, Kind::Resource))),
    (Kind::Device, "CreateFence", at!(ID3D12Device_Vtbl, CreateFence), Some((4, Kind::Fence))),
    (Kind::Queue, "GetDevice", at!(ID3D12DeviceChild_Vtbl, GetDevice), Some((2, Kind::Device))),
    (Kind::Queue, "Signal", at!(ID3D12CommandQueue_Vtbl, Signal), None),
    (Kind::Resource, "Map", at!(ID3D12Resource_Vtbl, Map), None),
    (Kind::Allocator, "allocator Reset", at!(ID3D12CommandAllocator_Vtbl, Reset), None),
    (Kind::List, "list Close", at!(ID3D12GraphicsCommandList_Vtbl, Close), None),
    (Kind::List, "list Reset", at!(ID3D12GraphicsCommandList_Vtbl, Reset), None),
    (Kind::List, "list QueryInterface", at!(IUnknown_Vtbl, QueryInterface), None),
    (Kind::Fence, "SetEventOnCompletion", at!(ID3D12Fence_Vtbl, SetEventOnCompletion), None),
    (Kind::Factory, "CreateSwapChainForHwnd", at!(IDXGIFactory2_Vtbl, CreateSwapChainForHwnd), Some((6, Kind::SwapChain))),
    (Kind::SwapChain, "swap chain QueryInterface", at!(IUnknown_Vtbl, QueryInterface), Some((2, Kind::Other))),
    (Kind::SwapChain, "swap chain GetDevice", at!(IDXGIDeviceSubObject_Vtbl, GetDevice), Some((2, Kind::Device))),
    (Kind::SwapChain, "GetBuffer", at!(IDXGISwapChain_Vtbl, GetBuffer), Some((3, Kind::Resource))),
    (Kind::SwapChain, "GetDesc1", at!(IDXGISwapChain1_Vtbl, GetDesc1), None),
    (Kind::SwapChain, "GetHwnd", at!(IDXGISwapChain1_Vtbl, GetHwnd), None),
];

/// What the test wants of the calls it named.
#[derive(Clone, Copy)]
enum Want {
    /// It fails.
    Fail,
    /// It says it is done and makes nothing.
    Nothing,
    /// It returns this.
    Answer(usize),
    /// (GetCursorPos.) The cursor is there.
    Cursor(i32, i32),
}

struct Plan {
    names: Vec<&'static str>,
    /// Calls that go through first.
    skip: usize,
    /// Every call after them, not only the first.
    all: bool,
    want: Want,
    hit: Option<&'static str>,
}

thread_local! {
    static PLAN: RefCell<Option<Plan>> = const { RefCell::new(None) };
}

/// Whether this thread's test has the call to `name` fail (`makes`: it
/// makes an object, so it can also give none).
fn wanted(name: &'static str, makes: bool) -> Option<Want> {
    // (Nothing to ask on a thread that is ending.)
    PLAN.try_with(|p| {
        let mut p = p.borrow_mut();
        let p = p.as_mut()?;
        let named = p.names.is_empty() || p.names.contains(&name);
        if !named || (p.hit.is_some() && !p.all) || (matches!(p.want, Want::Nothing) && !makes) {
            return None;
        }
        if p.skip > 0 {
            p.skip -= 1;
            return None;
        }
        p.hit = Some(name);
        Some(p.want)
    })
    .ok()
    .flatten()
}

fn with_plan<R>(names: &[&'static str], skip: usize, all: bool, want: Want, f: impl FnOnce() -> R) -> (R, Option<&'static str>) {
    struct Over;
    impl Drop for Over {
        fn drop(&mut self) {
            PLAN.with(|p| p.borrow_mut().take());
        }
    }
    hook_imports();
    let over = Over;
    PLAN.with(|p| *p.borrow_mut() = Some(Plan { names: names.to_vec(), skip, all, want, hit: None }));
    let r = f();
    let hit = PLAN.with(|p| p.borrow().as_ref().and_then(|p| p.hit));
    drop(over);
    (r, hit)
}

/// Runs `f`; the call after the first `skip` of this thread's to `names`
/// (none: any that can) fails. Also which one it was, if there were so many.
pub fn failing<R>(names: &[&'static str], skip: usize, f: impl FnOnce() -> R) -> (R, Option<&'static str>) {
    with_plan(names, skip, false, Want::Fail, f)
}

/// As [`failing`], with every call from there on.
pub fn all_failing<R>(names: &[&'static str], skip: usize, f: impl FnOnce() -> R) -> R {
    with_plan(names, skip, true, Want::Fail, f).0
}

/// As [`failing`], for a call that says it is done and makes nothing.
pub fn giving_nothing<R>(names: &[&'static str], skip: usize, f: impl FnOnce() -> R) -> (R, Option<&'static str>) {
    with_plan(names, skip, false, Want::Nothing, f)
}

/// As [`failing`], for a call that returns `answer` instead.
pub fn answering<R>(name: &'static str, skip: usize, answer: usize, f: impl FnOnce() -> R) -> R {
    let (r, hit) = with_plan(&[name], skip, false, Want::Answer(answer), f);
    assert_eq!(hit, Some(name), "called");
    r
}

/// As [`answering`], for every call to it.
pub fn all_answering<R>(name: &'static str, answer: usize, f: impl FnOnce() -> R) -> R {
    with_plan(&[name], 0, true, Want::Answer(answer), f).0
}

/// Runs `f` with the cursor at (`x`, `y`) of the screen.
pub fn answering_cursor<R>(x: i32, y: i32, f: impl FnOnce() -> R) -> R {
    with_plan(&["GetCursorPos"], 0, true, Want::Cursor(x, y), f).0
}

/// Every way `install` can fail, for one that detours functions and says so
/// when it can't: the errors. It is installed in the end. `other` is how
/// often it makes memory writable before the first detour whose failure is
/// an error (each is put on in two such calls).
pub fn each_install(other: usize, install: impl Fn() -> Result<(), String>) -> Vec<String> {
    let mut errors = Vec::new();
    // Putting them on, one after the other: those before stay on.
    let mut skip = other;
    while let Err(e) = failing(&["VirtualProtect"], skip, &install).0 {
        assert!(!errors.contains(&e), "again: {e}");
        errors.push(e);
        skip = 2;
    }
    // Then everything before that.
    errors.extend(each_failure(install));
    errors
}

/// Every call `f` makes failing in turn: its errors.
pub fn each_failure(f: impl Fn() -> Result<(), String>) -> Vec<String> {
    let mut errors = Vec::new();
    for skip in 0.. {
        let (r, hit) = failing(&[], skip, &f);
        if hit.is_none() {
            break;
        }
        errors.extend(r.err());
    }
    errors
}

/// The names of all that can fail but `one`.
pub fn all_but(one: &str) -> Vec<&'static str> {
    IMPORTS.iter().map(|i| i.0).chain(METHODS.iter().map(|m| m.1)).filter(|n| *n != one).collect()
}

type Any = unsafe extern "system" fn(usize, usize, usize, usize, usize, usize, usize, usize, usize, usize, usize, usize) -> usize;

/// The imports' own functions.
static ORIGINAL: [AtomicUsize; IMPORTS.len()] = [const { AtomicUsize::new(0) }; IMPORTS.len()];

// Every function here takes integers and pointers only, 12 at most: they are
// handed on as they came, with what lies above them on the stack for a
// function that takes fewer.
macro_rules! hook {
    ($name:ident, $table:ident, |$i:ident, $this:ident| $original:expr, $call:expr) => {
        #[allow(clippy::too_many_arguments)]
        unsafe extern "system" fn $name<const I: usize>(
            a0: usize, a1: usize, a2: usize, a3: usize, a4: usize, a5: usize, a6: usize, a7: usize, a8: usize, a9: usize, a10: usize, a11: usize,
        ) -> usize {
            let a = [a0, a1, a2, a3, a4, a5, a6, a7, a8, a9, a10, a11];
            let original = {
                let ($i, $this) = (I, a0);
                let f: usize = $original;
                unsafe { std::mem::transmute::<usize, Any>(f) }
            };
            unsafe { $call(I, &a, &|| original(a0, a1, a2, a3, a4, a5, a6, a7, a8, a9, a10, a11)) }
        }
    };
}

hook!(import_hook, IMPORTS, |i, _this| ORIGINAL[i].load(Ordering::Relaxed), import_call);
hook!(method_hook, METHODS, |i, this| unsafe { *(*own_table(this)).add(METHODS[i].2) }, method_call);

unsafe fn import_call(i: usize, a: &[usize; 12], original: &dyn Fn() -> usize) -> usize {
    let (name, failed, made) = IMPORTS[i];
    match wanted(name, made.is_some()) {
        Some(Want::Fail) => {
            unsafe { windows::Win32::Foundation::SetLastError(windows::Win32::Foundation::ERROR_NOT_ENOUGH_MEMORY) };
            return failed;
        }
        Some(Want::Nothing) => {
            unsafe { *(a[made.unwrap()] as *mut usize) = 0 };
            return 0;
        }
        Some(Want::Answer(v)) => return v,
        Some(Want::Cursor(x, y)) => {
            unsafe { *(a[0] as *mut [i32; 2]) = [x, y] };
            return 1;
        }
        None => {}
    }
    if name == "D3DCompile" {
        return unsafe { compiled(a, original) };
    }
    let r = original();
    let kind = match name {
        "D3D12CreateDevice" => Kind::Device,
        "CreateDXGIFactory1" => Kind::Factory,
        _ => return r,
    };
    unsafe { watch_made(r, a, made.unwrap(), kind) };
    r
}

/// D3DCompile, once for each shader: the tests that make a renderer over and
/// over would spend their time in it.
unsafe fn compiled(a: &[usize; 12], original: &dyn Fn() -> usize) -> usize {
    use windows::Win32::Graphics::Direct3D::{D3D_SHADER_MACRO, ID3DBlob};
    static DONE: Mutex<Vec<(Vec<u8>, usize)>> = Mutex::new(Vec::new());
    unsafe {
        let text = |p: usize| std::ffi::CStr::from_ptr(p as *const i8).to_bytes_with_nul();
        let mut key = std::slice::from_raw_parts(a[0] as *const u8, a[1]).to_vec();
        key.extend_from_slice(text(a[5]));
        key.extend_from_slice(text(a[6]));
        let mut define = a[3] as *const D3D_SHADER_MACRO;
        while !define.is_null() && !(*define).Name.is_null() {
            key.extend_from_slice(text((*define).Name.0 as usize));
            key.extend_from_slice(text((*define).Definition.0 as usize));
            define = define.add(1);
        }
        let out = a[9] as *mut Option<ID3DBlob>;
        let mut done = crate::input::locked(&DONE);
        if let Some((_, blob)) = done.iter().find(|d| d.0 == key) {
            *out = ID3DBlob::from_raw_borrowed(&(*blob as *mut _)).cloned();
            return 0;
        }
        let r = original();
        if r as i32 >= 0 {
            // (Never let go.)
            done.push((key, (*out).clone().unwrap().into_raw() as usize));
        }
        r
    }
}

unsafe fn method_call(i: usize, a: &[usize; 12], original: &dyn Fn() -> usize) -> usize {
    let (kind, name, _, made) = METHODS[i];
    match wanted(name, made.is_some()) {
        Some(Want::Fail) => return NO_MEMORY,
        Some(Want::Nothing) => {
            unsafe { *(a[made.unwrap().0] as *mut usize) = 0 };
            return 0;
        }
        // (The other answers are for functions.)
        _ => {}
    }
    let r = original();
    if kind == Kind::List {
        // (D3D12 gives a list another table when it opens and closes.)
        unsafe { watch_raw(a[0], kind) };
    } else if name == "CreateSwapChainForHwnd" && r as i32 >= 0 {
        unsafe { watch_raw(*(a[6] as *const usize), Kind::SwapChain) };
    } else if let Some((out, kind)) = made {
        unsafe { watch_made(r, a, out, kind) };
    }
    r
}

/// Watches what a call made, if it is of `kind`: the argument before the
/// one it is put in says as what it was asked for (the runtime asks for
/// other interfaces, with functions of their own).
unsafe fn watch_made(r: usize, a: &[usize; 12], out: usize, kind: Kind) {
    unsafe {
        if r as i32 >= 0 && a[out] != 0 && kind.is(&*(a[out - 1] as *const GUID)) {
            watch_raw(*(a[out] as *const usize), kind);
        }
    }
}

macro_rules! each {
    ($hook:ident, $($i:literal)*) => { [$($hook::<$i>),*] };
}
#[rustfmt::skip]
const HOOKS: [Any; IMPORTS.len()] = each!(import_hook, 0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25);
#[rustfmt::skip]
const METHOD_HOOKS: [Any; METHODS.len()] = each!(method_hook, 0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21);

/// Points this program's import table at the hooks (once).
fn hook_imports() {
    static DONE: std::sync::Once = std::sync::Once::new();
    DONE.call_once(|| unsafe {
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::System::Memory::{PAGE_PROTECTION_FLAGS, PAGE_READWRITE, VirtualProtect};
        let base = GetModuleHandleW(None).unwrap().0 as usize;
        let u32_at = |rva: usize| *((base + rva) as *const u32) as usize;
        let text = |rva: usize| std::ffi::CStr::from_ptr((base + rva) as *const i8).to_str().unwrap_or("");
        let optional = u32_at(0x3c) + 24;
        // The data directories' second: the import descriptors, 20 bytes
        // each (names at 0, the DLL's name at 12, addresses at 16).
        let mut d = u32_at(optional + 112 + 8);
        while u32_at(d + 12) != 0 {
            let (names, addresses) = (u32_at(d), u32_at(d + 16));
            for k in 0.. {
                let name = *((base + names + k * 8) as *const usize);
                if name == 0 {
                    break;
                }
                // (The highest bit: by number, not by name.)
                let Some(i) = (name >> 63 == 0).then(|| text(name + 2)).and_then(|n| IMPORTS.iter().position(|f| f.0 == n)) else { continue };
                let slot = (base + addresses + k * 8) as *const AtomicUsize;
                let mut was = PAGE_PROTECTION_FLAGS(0);
                VirtualProtect(slot as *const _, 8, PAGE_READWRITE, &mut was).unwrap();
                ORIGINAL[i].store((*slot).load(Ordering::Relaxed), Ordering::Relaxed);
                (*slot).store(HOOKS[i] as usize, Ordering::Relaxed);
            }
            d += 20;
        }
    });
}

/// The tables with the hooks: the original's, and by it the copy.
static TABLES: Mutex<Option<HashMap<(usize, Kind), usize>>> = Mutex::new(None);
/// Functions copied of a table (D3D12's longest has about 80), after a word
/// for the original's address and the one before the table (its type's).
const COPIED: usize = 160;

/// Where the original table of a watched object's is kept.
fn own_table(object: usize) -> *const *const usize {
    unsafe { (*(object as *const *const usize)).sub(2) as *const *const usize }
}

unsafe fn watch_raw(object: usize, kind: Kind) {
    let mut g = crate::input::locked(&TABLES);
    let tables = g.get_or_insert_default();
    let table = unsafe { &*(object as *const AtomicUsize) };
    let was = table.load(Ordering::Relaxed);
    if tables.values().any(|t| *t == was) {
        return;
    }
    let copy = *tables.entry((was, kind)).or_insert_with(|| {
        let mut copy = vec![was];
        copy.extend_from_slice(unsafe { std::slice::from_raw_parts((was as *const usize).sub(1), COPIED + 1) });
        for (i, m) in METHODS.iter().enumerate().filter(|(_, m)| m.0 == kind) {
            copy[2 + m.2] = METHOD_HOOKS[i] as usize;
        }
        copy.leak()[2..].as_ptr() as usize
    });
    table.store(copy, Ordering::Relaxed);
}

/// Has the methods of the game's swap chain and queue, and those of what
/// they make, fail on demand.
pub fn watch(sc: &IDXGISwapChain3, queue: &ID3D12CommandQueue) {
    unsafe {
        watch_raw(sc.as_raw() as usize, Kind::SwapChain);
        watch_raw(queue.as_raw() as usize, Kind::Queue);
    }
}
