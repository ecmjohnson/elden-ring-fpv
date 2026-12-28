//! The mod's own DirectX 12 hook: the lens pass on the FPV view, libfpv's
//! OSD and its F8 overlay, drawn on the game's back buffer right before the
//! game presents it.
//!
//! - IDXGISwapChain::Present / Present1 and ResizeBuffers / ResizeBuffers1,
//!   and ID3D12CommandQueue::ExecuteCommandLists are detoured (retour). Their
//!   addresses come from a throwaway device and swap chain on a hidden window.
//! - The game's direct queue is the last DIRECT queue that executed command
//!   lists before Present; the mod's command list goes on it just before the
//!   game's Present, so it runs in order with the game's frame.
//! - Nothing of the game's state is touched beyond its back buffer: the mod
//!   records its own command list with its own root signature and heaps.

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use retour::GenericDetour;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HRESULT, Interface, PCSTR, w};

use crate::fpv::{self, Api, fpv_draw_data};
use crate::{input, log, log_every, shared};

type PresentFn = unsafe extern "system" fn(*mut c_void, u32, u32) -> HRESULT;
type Present1Fn = unsafe extern "system" fn(*mut c_void, u32, u32, *const c_void) -> HRESULT;
type ResizeBuffersFn = unsafe extern "system" fn(*mut c_void, u32, u32, u32, DXGI_FORMAT, u32) -> HRESULT;
type ResizeBuffers1Fn =
    unsafe extern "system" fn(*mut c_void, u32, u32, u32, DXGI_FORMAT, u32, *const u32, *const *mut c_void) -> HRESULT;
type ExecuteCommandListsFn = unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void);

struct Hooks {
    present: GenericDetour<PresentFn>,
    present1: GenericDetour<Present1Fn>,
    resize: GenericDetour<ResizeBuffersFn>,
    resize1: GenericDetour<ResizeBuffers1Fn>,
    ecl: GenericDetour<ExecuteCommandListsFn>,
}
unsafe impl Sync for Hooks {}
unsafe impl Send for Hooks {}

/// Whether this renderer draws libfpv's video feed (FPV_INIT_VIDEO_FEED).
pub const VIDEO_FEED_SUPPORTED: bool = true;

static HOOKS: OnceLock<Hooks> = OnceLock::new();
static API: OnceLock<Option<&'static Api>> = OnceLock::new();
/// The last DIRECT command queue the game executed lists on (AddRef'd raw).
static LAST_DIRECT_QUEUE: AtomicUsize = AtomicUsize::new(0);
/// The device of the swap chain the game presents (its address; 0: no
/// present yet). A device on another GPU in the game's process (a video
/// decoder's on the processor's own) has queues of its own: work of this one
/// submitted there would lose the device.
static SCREEN_DEVICE: AtomicUsize = AtomicUsize::new(0);

fn device_of(queue: &ID3D12CommandQueue) -> usize {
    let mut d: Option<ID3D12Device> = None;
    let _ = unsafe { queue.GetDevice(&mut d) };
    d.map_or(0, |d| d.as_raw() as usize)
}

/// The queue to draw on (a reference kept), instead of the one before.
fn keep_queue(queue: Option<&ID3D12CommandQueue>) {
    let new = queue.map_or(0, |q| q.clone().into_raw() as usize);
    let old = LAST_DIRECT_QUEUE.swap(new, Ordering::Relaxed);
    if old != 0 {
        unsafe { drop(ID3D12CommandQueue::from_raw(old as *mut c_void)) };
    }
}
static RENDERER: Mutex<Option<Renderer>> = Mutex::new(None);

thread_local! {
    static IN_PRESENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn install(api: Option<&'static Api>) -> Result<(), String> {
    let _ = API.set(api);
    let (present, present1, resize, resize1, ecl) = unsafe { find_vtable_functions() }?;
    log!(
        "render: Present {present:#x} Present1 {present1:#x} ResizeBuffers {resize:#x} ResizeBuffers1 {resize1:#x} ExecuteCommandLists {ecl:#x}"
    );
    unsafe {
        let hooks = Hooks {
            present: GenericDetour::new(std::mem::transmute::<usize, PresentFn>(present), present_hook)
                .map_err(crate::log::err("Present detour"))?,
            present1: GenericDetour::new(std::mem::transmute::<usize, Present1Fn>(present1), present1_hook)
                .map_err(crate::log::err("Present1 detour"))?,
            resize: GenericDetour::new(std::mem::transmute::<usize, ResizeBuffersFn>(resize), resize_hook)
                .map_err(crate::log::err("ResizeBuffers detour"))?,
            resize1: GenericDetour::new(std::mem::transmute::<usize, ResizeBuffers1Fn>(resize1), resize1_hook)
                .map_err(crate::log::err("ResizeBuffers1 detour"))?,
            ecl: GenericDetour::new(std::mem::transmute::<usize, ExecuteCommandListsFn>(ecl), ecl_hook)
                .map_err(crate::log::err("ExecuteCommandLists detour"))?,
        };
        let hooks = HOOKS.get_or_init(|| hooks);
        hooks.ecl.enable().map_err(crate::log::err("enable ExecuteCommandLists"))?;
        hooks.resize.enable().map_err(crate::log::err("enable ResizeBuffers"))?;
        hooks.resize1.enable().map_err(crate::log::err("enable ResizeBuffers1"))?;
        hooks.present1.enable().map_err(crate::log::err("enable Present1"))?;
        hooks.present.enable().map_err(crate::log::err("enable Present"))?;
    }
    log!("render: hooks installed");
    Ok(())
}

unsafe extern "system" fn dummy_wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(h, m, w, l) }
}

/// Creates a throwaway device, queue and swap chain to read the functions'
/// addresses from their vtables.
unsafe fn find_vtable_functions() -> Result<(usize, usize, usize, usize, usize), String> {
    unsafe {
        let hinst = GetModuleHandleW(None).map_err(crate::log::err("GetModuleHandleW"))?;
        let class = w!("libfpv_eldenring_dummy");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(dummy_wndproc),
            hInstance: hinst.into(),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("libfpv"),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            64,
            64,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .map_err(crate::log::err("CreateWindowExW"))?;
        let result = (|| -> Result<(usize, usize, usize, usize, usize), String> {
            let mut device: Option<ID3D12Device> = None;
            D3D12CreateDevice(None, D3D_FEATURE_LEVEL_11_0, &mut device).map_err(crate::log::err("D3D12CreateDevice"))?;
            let device = device.ok_or("no device")?;
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
                .map_err(crate::log::err("CreateCommandQueue"))?;
            let factory: IDXGIFactory2 = CreateDXGIFactory1().map_err(crate::log::err("CreateDXGIFactory1"))?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: 64,
                Height: 64,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                ..Default::default()
            };
            let sc: IDXGISwapChain1 = factory
                .CreateSwapChainForHwnd(&queue, hwnd, &desc, None, None)
                .map_err(crate::log::err("CreateSwapChainForHwnd"))?;
            let sc_vt = *(sc.as_raw() as *const *const usize);
            let q_vt = *(queue.as_raw() as *const *const usize);
            Ok((*sc_vt.add(8), *sc_vt.add(22), *sc_vt.add(13), *sc_vt.add(39), *q_vt.add(10)))
        })();
        let _ = DestroyWindow(hwnd);
        let _ = UnregisterClassW(class, Some(hinst.into()));
        result
    }
}

unsafe extern "system" fn ecl_hook(this: *mut c_void, n: u32, lists: *const *mut c_void) {
    // (A copy or a compute queue is not the one the game draws on.)
    let direct = unsafe { ID3D12CommandQueue::from_raw_borrowed(&this) }.filter(|q| unsafe { q.GetDesc() }.Type == D3D12_COMMAND_LIST_TYPE_DIRECT);
    if let Some(q) = direct {
        let screen = SCREEN_DEVICE.load(Ordering::Relaxed);
        if LAST_DIRECT_QUEUE.load(Ordering::Relaxed) != this as usize && (screen == 0 || device_of(q) == screen) {
            keep_queue(Some(q));
            log_every!(10.0, "render: direct queue {:#x}", this as usize);
        }
    }
    unsafe { HOOKS.get().unwrap().ecl.call(this, n, lists) }
}

unsafe extern "system" fn present_hook(this: *mut c_void, sync: u32, flags: u32) -> HRESULT {
    unsafe { on_present(this, flags) };
    let _g = PresentGuard::enter();
    #[cfg(feature = "debug-tools")]
    let _t = crate::frames::timed(crate::frames::PRESENT);
    unsafe { HOOKS.get().unwrap().present.call(this, sync, flags) }
}

unsafe extern "system" fn present1_hook(this: *mut c_void, sync: u32, flags: u32, params: *const c_void) -> HRESULT {
    unsafe { on_present(this, flags) };
    let _g = PresentGuard::enter();
    unsafe { HOOKS.get().unwrap().present1.call(this, sync, flags, params) }
}

/// Present may call Present1 inside DXGI (or the other way round): draw once.
struct PresentGuard(bool);
impl PresentGuard {
    fn enter() -> Self {
        Self(IN_PRESENT.with(|c| c.replace(true)))
    }
}
impl Drop for PresentGuard {
    fn drop(&mut self) {
        let was = self.0;
        IN_PRESENT.with(|c| c.set(was));
    }
}

unsafe extern "system" fn resize_hook(this: *mut c_void, n: u32, w: u32, h: u32, f: DXGI_FORMAT, fl: u32) -> HRESULT {
    release_back_buffers();
    unsafe { HOOKS.get().unwrap().resize.call(this, n, w, h, f, fl) }
}

unsafe extern "system" fn resize1_hook(
    this: *mut c_void,
    n: u32,
    w: u32,
    h: u32,
    f: DXGI_FORMAT,
    fl: u32,
    mask: *const u32,
    queues: *const *mut c_void,
) -> HRESULT {
    release_back_buffers();
    unsafe { HOOKS.get().unwrap().resize1.call(this, n, w, h, f, fl, mask, queues) }
}

fn release_back_buffers() {
    let _ = std::panic::catch_unwind(|| {
        if let Some(r) = renderer().as_mut() {
            r.wait_idle();
            r.release_targets();
            log!("render: back buffers released for a resize");
        }
    });
}

/// The renderer. One that panicked while drawing goes first, with all it
/// had (a command list half recorded, back buffers the game's next resize
/// needs back): a new one is made.
fn renderer() -> std::sync::MutexGuard<'static, Option<Renderer>> {
    RENDERER.lock().unwrap_or_else(|p| {
        RENDERER.clear_poison();
        let mut g = p.into_inner();
        *g = None;
        log!("render: starting afresh after a panic");
        g
    })
}

/// After a failure nothing is drawn until this time (`log::elapsed`, its
/// bits), a second later: starting afresh compiles the shaders, too much to
/// try each frame.
static RETRY_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn retry_later() {
    RETRY_AT.store((crate::log::elapsed() + 1.0).to_bits(), Ordering::Relaxed);
}

const DXGI_PRESENT_TEST_FLAG: u32 = 0x1;

unsafe fn on_present(this: *mut c_void, flags: u32) {
    if IN_PRESENT.with(|c| c.get()) || flags & DXGI_PRESENT_TEST_FLAG != 0 {
        return;
    }
    #[cfg(feature = "debug-tools")]
    let _t = crate::frames::timed(crate::frames::DRAWING);
    let r = std::panic::catch_unwind(|| unsafe { present_body(this) });
    if r.is_err() {
        log_every!(5.0, "render: panic in Present (see PANIC above)");
    }
}

unsafe fn present_body(this: *mut c_void) {
    let n = shared::PRESENTS.fetch_add(1, Ordering::Relaxed);
    let Some(sc) = (unsafe { IDXGISwapChain::from_raw_borrowed(&this) }) else { return };
    let Ok(sc3) = sc.cast::<IDXGISwapChain3>() else { return };
    let Ok(hwnd) = (unsafe { sc3.GetHwnd() }) else { return };
    // Only the game's own window.
    let game_hwnd = crate::game::window_handle().unwrap_or(0);
    if game_hwnd != 0 && hwnd.0 as isize != game_hwnd {
        return;
    }
    let api = API.get().copied().flatten();
    if let Some(api) = api {
        input::poll(api, hwnd);
    }
    let Ok(device) = (unsafe { sc3.GetDevice::<ID3D12Device>() }) else { return };
    #[cfg(feature = "debug-tools")]
    crate::frames::watch(&device);
    if SCREEN_DEVICE.swap(device.as_raw() as usize, Ordering::Relaxed) != device.as_raw() as usize {
        // The queue so far may be another device's.
        let raw = LAST_DIRECT_QUEUE.load(Ordering::Relaxed) as *mut c_void;
        let same = unsafe { ID3D12CommandQueue::from_raw_borrowed(&raw) }.is_some_and(|q| device_of(q) == device.as_raw() as usize);
        if !same {
            *renderer() = None;
            keep_queue(None);
        }
    }
    let queue = LAST_DIRECT_QUEUE.load(Ordering::Relaxed);
    if queue == 0 {
        return;
    }
    let mut g = renderer();
    // Another swap chain or queue, or the same with other back buffers (HDR
    // switched on): all of it again.
    let Ok(desc) = (unsafe { sc3.GetDesc1() }) else { return };
    if g.as_ref().is_some_and(|r| (r.swapchain, r.queue, r.format, r.buffer_count) != (this as usize, queue, desc.Format, desc.BufferCount)) {
        log!("render: swap chain, queue or back buffers changed; rebuilding");
        *g = None;
    }
    if g.is_none() {
        if crate::log::elapsed() < f64::from_bits(RETRY_AT.load(Ordering::Relaxed)) {
            return;
        }
        match unsafe { Renderer::new(&sc3, this as usize, queue) } {
            Ok(r) => {
                log!(
                    "render: ready on swap chain {:#x} ({}x{}, {:?}, {} buffers), present #{n}",
                    this as usize,
                    r.width,
                    r.height,
                    r.format,
                    r.buffer_count
                );
                *g = Some(r);
            }
            Err(e) => {
                log_every!(10.0, "render: init failed: {e}");
                retry_later();
                return;
            }
        }
    }
    let r = g.as_mut().unwrap();
    if let Err(e) = unsafe { r.frame(&sc3, api) } {
        // Its command list is still open (resetting it fails from then on),
        // and what it was to upload never got there: afresh.
        log_every!(5.0, "render: frame failed, starting afresh: {e}");
        *g = None;
        retry_later();
    }
}

const SHADER: &str = r#"
cbuffer C : register(b0) { float4 xform; float4 lens; float4 extra; };
Texture2D tex : register(t0);
SamplerState samp : register(s0);
SamplerState crisp : register(s1);

struct VSIn { float2 pos : POSITION; float2 uv : TEXCOORD0; float4 col : COLOR0; };
struct PSIn { float4 pos : SV_POSITION; float2 uv : TEXCOORD0; float4 col : COLOR0; };

PSIn vs_ui(VSIn i) {
    PSIn o;
    o.pos = float4(i.pos * xform.xy + xform.zw, 0.0, 1.0);
    o.uv = i.uv;
    o.col = i.col;
    return o;
}

float4 ps_ui(PSIn i) : SV_Target {
    return i.col * tex.Sample(samp, i.uv);
}

// The analog OSD's font is pixel art, its glyphs side by side in the texture.
float4 ps_osd(PSIn i) : SV_Target {
    return i.col * tex.Sample(crisp, i.uv);
}

struct FSOut { float4 pos : SV_POSITION; float2 uv : TEXCOORD0; };

FSOut vs_fs(uint id : SV_VertexID) {
    FSOut o;
    float2 uv = float2((id << 1) & 2, id & 2);
    o.pos = float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    o.uv = uv;
    return o;
}

// libfpv's lens (INTEGRATION.md "Lens distortion"): lens.xy = k1, k2,
// lens.z = zoom, lens.w = output aspect.
float4 ps_lens(FSOut i) : SV_Target {
    float aspect = lens.w;
    float2 scale = float2(aspect, 1.0) / (0.5 * sqrt(aspect * aspect + 1.0));
    float2 c = (i.uv - 0.5) * scale;
    float r2 = dot(c, c);
    float2 suv = c * (1.0 + lens.x * r2 + lens.y * r2 * r2) / lens.z / scale + 0.5;
    if (any(suv < 0.0) || any(suv > 1.0)) return float4(0.0, 0.0, 0.0, 1.0);
    return float4(tex.SampleLevel(samp, suv, 0).rgb, 1.0);
}
"#;

fn compile(entry: &str, target: &str) -> Result<ID3DBlob, String> {
    compile_src(SHADER, entry, target)
}

pub(crate) fn compile_src(src: &str, entry: &str, target: &str) -> Result<ID3DBlob, String> {
    let entry_c = std::ffi::CString::new(entry).unwrap();
    let target_c = std::ffi::CString::new(target).unwrap();
    let mut code: Option<ID3DBlob> = None;
    let mut err: Option<ID3DBlob> = None;
    let r = unsafe {
        D3DCompile(
            src.as_ptr() as *const c_void,
            src.len(),
            PCSTR(c"libfpv_eldenring.hlsl".as_ptr() as *const u8),
            None,
            None,
            PCSTR(entry_c.as_ptr() as *const u8),
            PCSTR(target_c.as_ptr() as *const u8),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut err),
        )
    };
    if let Err(e) = r {
        let msg = err
            .map(|b| unsafe {
                String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()))
                    .into_owned()
            })
            .unwrap_or_default();
        return Err(format!("D3DCompile {entry}: {e} {msg}"));
    }
    code.ok_or(String::from("no shader code"))
}

pub(crate) fn blob_bytes(b: &ID3DBlob) -> D3D12_SHADER_BYTECODE {
    D3D12_SHADER_BYTECODE { pShaderBytecode: unsafe { b.GetBufferPointer() }, BytecodeLength: unsafe { b.GetBufferSize() } }
}

struct UploadBuf {
    res: ID3D12Resource,
    ptr: *mut u8,
    size: usize,
}

struct FrameCtx {
    alloc: ID3D12CommandAllocator,
    fence_value: u64,
    vb: Option<UploadBuf>,
    ib: Option<UploadBuf>,
    /// Texture uploads in flight with this frame.
    staging: Vec<ID3D12Resource>,
    /// The video feed and the drone given up on in this frame: it and those
    /// before it, on their way to the GPU, use their textures and pipelines
    /// (let go under it, it loses the device, and the game with it).
    failed: (Option<crate::video::VideoFeed>, Option<crate::drone3d::Drone3d>),
}

struct Tex {
    /// Kept while its descriptor is read.
    _res: ID3D12Resource,
    revision: u32,
    width: u32,
    height: u32,
}

const SLOT_OVERLAY_FONT: u32 = 0;
const SLOT_OSD_FONT: u32 = 1;
const SLOT_SCENE: u32 = 2;
/// libfpv's HD OSD font (an HD VTX's canvas), sampled linear like the rest
/// but the analog one.
const SLOT_OSD_FONT_HD: u32 = 3;
const SRV_SLOTS: u32 = 8;

struct Renderer {
    swapchain: usize,
    queue: usize,
    device: ID3D12Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    buffer_count: u32,
    rtv_heap: ID3D12DescriptorHeap,
    rtv_size: u32,
    back_buffers: Vec<ID3D12Resource>,
    srv_heap: ID3D12DescriptorHeap,
    srv_size: u32,
    root_sig: ID3D12RootSignature,
    pso_ui: ID3D12PipelineState,
    pso_osd: ID3D12PipelineState,
    pso_lens: ID3D12PipelineState,
    frames: Vec<FrameCtx>,
    cmd: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    fence_value: u64,
    fence_event: HANDLE,
    textures: [Option<Tex>; 4],
    scene: Option<ID3D12Resource>,
    video: Option<crate::video::VideoFeed>,
    video_failed: bool,
    /// The drone model and its shadow (drone3d.rs), made at the first
    /// frame that needs it.
    drone: Option<crate::drone3d::Drone3d>,
    drone_failed: bool,
    /// The command list is open: a frame being recorded, or one that failed.
    recording: bool,
    last_time: std::time::Instant,
}

unsafe impl Send for Renderer {}

pub(crate) fn heap_props(t: D3D12_HEAP_TYPE) -> D3D12_HEAP_PROPERTIES {
    D3D12_HEAP_PROPERTIES { Type: t, CreationNodeMask: 1, VisibleNodeMask: 1, ..Default::default() }
}

pub(crate) fn buffer_desc(size: u64) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    }
}

pub(crate) fn tex_desc(w: u32, h: u32, f: DXGI_FORMAT) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: w as u64,
        Height: h,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: f,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        ..Default::default()
    }
}

pub(crate) fn transition(res: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: unsafe { std::mem::transmute_copy(res) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

impl Renderer {
    unsafe fn new(sc: &IDXGISwapChain3, swapchain: usize, queue: usize) -> Result<Self, String> {
        unsafe {
            let device: ID3D12Device = sc.GetDevice().map_err(crate::log::err("GetDevice"))?;
            let desc = sc.GetDesc1().map_err(crate::log::err("GetDesc1"))?;
            let rtv_heap: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                    NumDescriptors: desc.BufferCount.max(1),
                    ..Default::default()
                })
                .map_err(crate::log::err("RTV heap"))?;
            let srv_heap: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: SRV_SLOTS,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    ..Default::default()
                })
                .map_err(crate::log::err("SRV heap"))?;

            // Root signature: 12 constants (b0) and one SRV table (t0), with a
            // linear (s0) and a nearest (s1) clamp sampler.
            let range = D3D12_DESCRIPTOR_RANGE {
                RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
                NumDescriptors: 1,
                BaseShaderRegister: 0,
                RegisterSpace: 0,
                OffsetInDescriptorsFromTableStart: 0,
            };
            let params = [
                D3D12_ROOT_PARAMETER {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                    Anonymous: D3D12_ROOT_PARAMETER_0 {
                        Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: 12 },
                    },
                    ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
                },
                D3D12_ROOT_PARAMETER {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                    Anonymous: D3D12_ROOT_PARAMETER_0 {
                        DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE { NumDescriptorRanges: 1, pDescriptorRanges: &range },
                    },
                    ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
                },
            ];
            let sampler = D3D12_STATIC_SAMPLER_DESC {
                Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                ComparisonFunc: D3D12_COMPARISON_FUNC_ALWAYS,
                BorderColor: D3D12_STATIC_BORDER_COLOR_TRANSPARENT_BLACK,
                MaxLOD: f32::MAX,
                ShaderRegister: 0,
                ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
                ..Default::default()
            };
            let samplers = [sampler, D3D12_STATIC_SAMPLER_DESC { Filter: D3D12_FILTER_MIN_MAG_MIP_POINT, ShaderRegister: 1, ..sampler }];
            let rs_desc = D3D12_ROOT_SIGNATURE_DESC {
                NumParameters: params.len() as u32,
                pParameters: params.as_ptr(),
                NumStaticSamplers: samplers.len() as u32,
                pStaticSamplers: samplers.as_ptr(),
                Flags: D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT,
            };
            let mut blob: Option<ID3DBlob> = None;
            let mut err: Option<ID3DBlob> = None;
            D3D12SerializeRootSignature(&rs_desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, Some(&mut err))
                .map_err(crate::log::err("serialize root signature"))?;
            let blob = blob.ok_or("no root signature blob")?;
            let root_sig: ID3D12RootSignature = device
                .CreateRootSignature(
                    0,
                    std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize()),
                )
                .map_err(crate::log::err("CreateRootSignature"))?;

            let vs_ui = compile("vs_ui", "vs_5_0")?;
            let ps_ui = compile("ps_ui", "ps_5_0")?;
            let ps_osd = compile("ps_osd", "ps_5_0")?;
            let vs_fs = compile("vs_fs", "vs_5_0")?;
            let ps_lens = compile("ps_lens", "ps_5_0")?;
            let layout = [
                D3D12_INPUT_ELEMENT_DESC {
                    SemanticName: PCSTR(c"POSITION".as_ptr() as *const u8),
                    Format: DXGI_FORMAT_R32G32_FLOAT,
                    AlignedByteOffset: 0,
                    InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
                    ..Default::default()
                },
                D3D12_INPUT_ELEMENT_DESC {
                    SemanticName: PCSTR(c"TEXCOORD".as_ptr() as *const u8),
                    Format: DXGI_FORMAT_R32G32_FLOAT,
                    AlignedByteOffset: 8,
                    InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
                    ..Default::default()
                },
                D3D12_INPUT_ELEMENT_DESC {
                    SemanticName: PCSTR(c"COLOR".as_ptr() as *const u8),
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    AlignedByteOffset: 16,
                    InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
                    ..Default::default()
                },
            ];
            let rt_format = desc.Format;
            let make_pso = |vs: &ID3DBlob, ps: &ID3DBlob, blend: bool, with_layout: bool| -> Result<ID3D12PipelineState, String> {
                let mut pso = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root_sig),
                    VS: blob_bytes(vs),
                    PS: blob_bytes(ps),
                    SampleMask: u32::MAX,
                    PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                    NumRenderTargets: 1,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    ..Default::default()
                };
                pso.RTVFormats[0] = rt_format;
                pso.RasterizerState = D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    DepthClipEnable: true.into(),
                    ..Default::default()
                };
                pso.DepthStencilState.DepthEnable = false.into();
                pso.DepthStencilState.StencilEnable = false.into();
                let rt = &mut pso.BlendState.RenderTarget[0];
                rt.BlendEnable = blend.into();
                rt.SrcBlend = D3D12_BLEND_SRC_ALPHA;
                rt.DestBlend = D3D12_BLEND_INV_SRC_ALPHA;
                rt.BlendOp = D3D12_BLEND_OP_ADD;
                rt.SrcBlendAlpha = D3D12_BLEND_ONE;
                rt.DestBlendAlpha = D3D12_BLEND_INV_SRC_ALPHA;
                rt.BlendOpAlpha = D3D12_BLEND_OP_ADD;
                rt.LogicOp = D3D12_LOGIC_OP_NOOP;
                rt.RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;
                if with_layout {
                    pso.InputLayout = D3D12_INPUT_LAYOUT_DESC { pInputElementDescs: layout.as_ptr(), NumElements: layout.len() as u32 };
                }
                device.CreateGraphicsPipelineState(&pso).map_err(crate::log::err("CreateGraphicsPipelineState"))
            };
            let pso_ui = make_pso(&vs_ui, &ps_ui, true, true)?;
            let pso_osd = make_pso(&vs_ui, &ps_osd, true, true)?;
            let pso_lens = make_pso(&vs_fs, &ps_lens, false, false)?;

            let mut frames = Vec::new();
            for _ in 0..desc.BufferCount.max(1) {
                let alloc: ID3D12CommandAllocator = device
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                    .map_err(crate::log::err("CreateCommandAllocator"))?;
                frames.push(FrameCtx { alloc, fence_value: 0, vb: None, ib: None, staging: Vec::new(), failed: (None, None) });
            }
            let cmd: ID3D12GraphicsCommandList = device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &frames[0].alloc, None)
                .map_err(crate::log::err("CreateCommandList"))?;
            cmd.Close().map_err(crate::log::err("Close"))?;
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).map_err(crate::log::err("CreateFence"))?;
            let fence_event = CreateEventW(None, false, false, None).map_err(crate::log::err("CreateEventW"))?;

            let mut r = Self {
                swapchain,
                queue,
                rtv_size: device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV),
                srv_size: device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV),
                device,
                width: desc.Width,
                height: desc.Height,
                format: desc.Format,
                buffer_count: desc.BufferCount,
                rtv_heap,
                back_buffers: Vec::new(),
                srv_heap,
                root_sig,
                pso_ui,
                pso_osd,
                pso_lens,
                frames,
                cmd,
                fence,
                fence_value: 0,
                fence_event,
                textures: [None, None, None, None],
                scene: None,
                video: None,
                video_failed: false,
                drone: None,
                drone_failed: false,
                recording: false,
                last_time: std::time::Instant::now(),
            };
            r.create_targets(sc)?;
            Ok(r)
        }
    }

    unsafe fn create_targets(&mut self, sc: &IDXGISwapChain3) -> Result<(), String> {
        unsafe {
            // (Another format or number of buffers is another renderer:
            // `present_body`.)
            let desc = sc.GetDesc1().map_err(crate::log::err("GetDesc1"))?;
            self.width = desc.Width;
            self.height = desc.Height;
            self.back_buffers.clear();
            let start = self.rtv_heap.GetCPUDescriptorHandleForHeapStart();
            for i in 0..desc.BufferCount {
                let bb: ID3D12Resource = sc.GetBuffer(i).map_err(crate::log::err(format!("GetBuffer {i}")))?;
                let h = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start.ptr + (i * self.rtv_size) as usize };
                self.device.CreateRenderTargetView(&bb, None, h);
                self.back_buffers.push(bb);
            }
            // The scene copy for the lens, in the back buffer's format.
            let mut scene: Option<ID3D12Resource> = None;
            self.device
                .CreateCommittedResource(
                    &heap_props(D3D12_HEAP_TYPE_DEFAULT),
                    D3D12_HEAP_FLAG_NONE,
                    &tex_desc(self.width, self.height, self.format),
                    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                    None,
                    &mut scene,
                )
                .map_err(crate::log::err("scene texture"))?;
            let scene = scene.ok_or("no scene texture")?;
            self.create_srv(&scene, self.format, SLOT_SCENE);
            self.scene = Some(scene);
            Ok(())
        }
    }

    fn release_targets(&mut self) {
        self.back_buffers.clear();
        self.scene = None;
    }

    unsafe fn create_srv(&self, res: &ID3D12Resource, format: DXGI_FORMAT, slot: u32) {
        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: format,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() },
            },
        };
        let start = unsafe { self.srv_heap.GetCPUDescriptorHandleForHeapStart() };
        let h = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start.ptr + (slot * self.srv_size) as usize };
        unsafe { self.device.CreateShaderResourceView(res, Some(&desc), h) };
    }

    fn srv_gpu(&self, slot: u32) -> D3D12_GPU_DESCRIPTOR_HANDLE {
        let start = unsafe { self.srv_heap.GetGPUDescriptorHandleForHeapStart() };
        D3D12_GPU_DESCRIPTOR_HANDLE { ptr: start.ptr + (slot * self.srv_size) as u64 }
    }

    /// Waits until the GPU has reached `value`. What it still uses must not be
    /// freed or written over, so this gives up only after Windows would have:
    /// it resets a GPU that is stuck for some seconds, and the fence then
    /// counts as reached. (A slow software renderer took more than 2 s.)
    fn wait_for(&self, value: u64) {
        if value == 0 {
            return;
        }
        // (Asked again after each wait: the event may be an earlier wait's
        // that ran out, and without an event it is a matter of time.)
        let start = std::time::Instant::now();
        unsafe {
            while self.fence.GetCompletedValue() < value && start.elapsed().as_secs() < 10 {
                if self.fence.SetEventOnCompletion(value, self.fence_event).is_ok() {
                    WaitForSingleObject(self.fence_event, 2000);
                } else {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
        }
    }

    fn wait_idle(&self) {
        self.wait_for(self.fence_value);
    }

    /// Uploads a libfpv texture when its revision changed.
    unsafe fn update_texture(&mut self, api: &Api, id: u64, slot: u32, fi: usize) -> Result<(), String> {
        unsafe {
            let mut t: fpv::fpv_texture = std::mem::zeroed();
            if (api.fpv_texture_get)(id, &mut t) != fpv::FPV_OK || t.rgba.is_null() || t.width == 0 || t.height == 0 {
                return Ok(());
            }
            let idx = slot as usize;
            if let Some(cur) = &self.textures[idx] {
                if cur.revision == t.revision && cur.width == t.width && cur.height == t.height {
                    return Ok(());
                }
                // Another font (an overlay of another size): the frames in
                // flight read the old one through the descriptor about to be
                // written over, which the GPU may lose the device for.
                self.wait_idle();
            }
            let mut res: Option<ID3D12Resource> = None;
            self.device
                .CreateCommittedResource(
                    &heap_props(D3D12_HEAP_TYPE_DEFAULT),
                    D3D12_HEAP_FLAG_NONE,
                    &tex_desc(t.width, t.height, DXGI_FORMAT_R8G8B8A8_UNORM),
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut res,
                )
                .map_err(crate::log::err("texture"))?;
            let res = res.ok_or("no texture")?;
            let pitch = (t.width * 4 + 255) & !255;
            let size = pitch as u64 * t.height as u64;
            let mut up: Option<ID3D12Resource> = None;
            self.device
                .CreateCommittedResource(
                    &heap_props(D3D12_HEAP_TYPE_UPLOAD),
                    D3D12_HEAP_FLAG_NONE,
                    &buffer_desc(size),
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    None,
                    &mut up,
                )
                .map_err(crate::log::err("texture upload"))?;
            let up = up.ok_or("no upload buffer")?;
            let mut p: *mut c_void = std::ptr::null_mut();
            up.Map(0, None, Some(&mut p)).map_err(crate::log::err("Map"))?;
            for y in 0..t.height as usize {
                std::ptr::copy_nonoverlapping(
                    t.rgba.add(y * t.width as usize * 4),
                    (p as *mut u8).add(y * pitch as usize),
                    t.width as usize * 4,
                );
            }
            up.Unmap(0, None);
            let dst = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&res),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let src = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&up),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                            Width: t.width,
                            Height: t.height,
                            Depth: 1,
                            RowPitch: pitch,
                        },
                    },
                },
            };
            self.cmd.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
            self.cmd.ResourceBarrier(&[transition(
                &res,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            )]);
            self.create_srv(&res, DXGI_FORMAT_R8G8B8A8_UNORM, slot);
            self.frames[fi].staging.push(up);
            self.textures[idx] = Some(Tex { _res: res, revision: t.revision, width: t.width, height: t.height });
            Ok(())
        }
    }

    fn ensure_buf(&self, buf: &mut Option<UploadBuf>, need: usize) -> Result<(), String> {
        if buf.as_ref().is_some_and(|b| b.size >= need) {
            return Ok(());
        }
        let size = need.next_power_of_two().max(64 * 1024);
        let mut res: Option<ID3D12Resource> = None;
        unsafe {
            self.device
                .CreateCommittedResource(
                    &heap_props(D3D12_HEAP_TYPE_UPLOAD),
                    D3D12_HEAP_FLAG_NONE,
                    &buffer_desc(size as u64),
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    None,
                    &mut res,
                )
                .map_err(crate::log::err("upload buffer"))?;
        }
        let res = res.ok_or("no buffer")?;
        let mut p: *mut c_void = std::ptr::null_mut();
        unsafe { res.Map(0, None, Some(&mut p)) }.map_err(crate::log::err("Map"))?;
        *buf = Some(UploadBuf { res, ptr: p as *mut u8, size });
        Ok(())
    }

    /// Draws a libfpv draw list set (OSD or overlay) with the UI pipelines.
    unsafe fn draw_ui(&self, fi: usize, dd: &fpv_draw_data, vb_off: &mut usize, ib_off: &mut usize) {
        unsafe {
            if dd.list_count == 0 || dd.lists.is_null() || dd.total_index_count == 0 {
                return;
            }
            let lists = std::slice::from_raw_parts(dd.lists, dd.list_count as usize);
            let vsize = std::mem::size_of::<fpv::fpv_draw_vertex>();
            // (`frame` made them, with room for all the sets it draws.)
            let (vbr, ibr) = (self.frames[fi].vb.as_ref().unwrap(), self.frames[fi].ib.as_ref().unwrap());
            let (dw, dh) = (dd.display_size[0].max(1.0), dd.display_size[1].max(1.0));
            let sx = self.width as f32 / dw;
            let sy = self.height as f32 / dh;
            let consts: [f32; 12] = [2.0 / dw, -2.0 / dh, -1.0, 1.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0];
            // (As libfpv's reference renderers: the analog font's pixels as they are.)
            let pso = |slot: u32| if slot == SLOT_OSD_FONT { &self.pso_osd } else { &self.pso_ui };
            let mut set: Option<&ID3D12PipelineState> = None;
            self.cmd.SetGraphicsRoot32BitConstants(0, 12, consts.as_ptr() as *const c_void, 0);
            self.cmd.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            let vview = D3D12_VERTEX_BUFFER_VIEW {
                BufferLocation: vbr.res.GetGPUVirtualAddress() + *vb_off as u64,
                SizeInBytes: (dd.total_vertex_count as usize * vsize) as u32,
                StrideInBytes: vsize as u32,
            };
            let iview = D3D12_INDEX_BUFFER_VIEW {
                BufferLocation: ibr.res.GetGPUVirtualAddress() + *ib_off as u64,
                SizeInBytes: dd.total_index_count * 4,
                Format: DXGI_FORMAT_R32_UINT,
            };
            self.cmd.IASetVertexBuffers(0, Some(&[vview]));
            self.cmd.IASetIndexBuffer(Some(&iview));
            let mut vbase = 0usize;
            let mut ibase = 0usize;
            for l in lists {
                if l.vertices.is_null() || l.indices.is_null() {
                    continue;
                }
                // The room is what the set says it has in all: no list past it.
                if vbase + l.vertex_count as usize > dd.total_vertex_count as usize || ibase + l.index_count as usize > dd.total_index_count as usize {
                    break;
                }
                std::ptr::copy_nonoverlapping(
                    l.vertices as *const u8,
                    vbr.ptr.add(*vb_off + vbase * vsize),
                    l.vertex_count as usize * vsize,
                );
                std::ptr::copy_nonoverlapping(
                    l.indices as *const u8,
                    ibr.ptr.add(*ib_off + ibase * 4),
                    l.index_count as usize * 4,
                );
                if !l.commands.is_null() {
                    for c in std::slice::from_raw_parts(l.commands, l.command_count as usize) {
                        if c.index_count == 0 {
                            continue;
                        }
                        let slot = match c.texture_id {
                            fpv::FPV_TEXTURE_OVERLAY_FONT => SLOT_OVERLAY_FONT,
                            fpv::FPV_TEXTURE_OSD_FONT => SLOT_OSD_FONT,
                            fpv::FPV_TEXTURE_OSD_FONT_HD => SLOT_OSD_FONT_HD,
                            _ => continue,
                        };
                        if self.textures[slot as usize].is_none() {
                            continue;
                        }
                        let x1 = (c.clip_rect[0] * sx).max(0.0);
                        let y1 = (c.clip_rect[1] * sy).max(0.0);
                        let x2 = (c.clip_rect[2] * sx).min(self.width as f32);
                        let y2 = (c.clip_rect[3] * sy).min(self.height as f32);
                        if x2 <= x1 || y2 <= y1 {
                            continue;
                        }
                        self.cmd.RSSetScissorRects(&[RECT { left: x1 as i32, top: y1 as i32, right: x2 as i32, bottom: y2 as i32 }]);
                        if set != Some(pso(slot)) {
                            set = Some(pso(slot));
                            self.cmd.SetPipelineState(pso(slot));
                        }
                        self.cmd.SetGraphicsRootDescriptorTable(1, self.srv_gpu(slot));
                        self.cmd.DrawIndexedInstanced(
                            c.index_count,
                            1,
                            ibase as u32 + c.index_offset,
                            (vbase as u32 + c.vertex_offset) as i32,
                            0,
                        );
                    }
                }
                vbase += l.vertex_count as usize;
                ibase += l.index_count as usize;
            }
            *vb_off += (dd.total_vertex_count as usize * vsize + 255) & !255;
            *ib_off += (dd.total_index_count as usize * 4 + 255) & !255;
        }
    }

    unsafe fn frame(&mut self, sc: &IDXGISwapChain3, api: Option<&Api>) -> Result<(), String> {
        unsafe {
            if self.back_buffers.is_empty() {
                self.create_targets(sc)?;
            }
            let desc = sc.GetDesc1().map_err(crate::log::err("GetDesc1"))?;
            if desc.Width != self.width || desc.Height != self.height {
                self.wait_idle();
                self.release_targets();
                self.create_targets(sc)?;
            }
            let now = std::time::Instant::now();
            let dt = now.duration_since(self.last_time).as_secs_f32().clamp(0.0, 0.25);
            self.last_time = now;

            let fi = sc.GetCurrentBackBufferIndex() as usize % self.frames.len();
            self.wait_for(self.frames[fi].fence_value);
            self.frames[fi].staging.clear();
            self.frames[fi].failed = (None, None);
            let alloc = self.frames[fi].alloc.clone();
            alloc.Reset().map_err(crate::log::err("allocator Reset"))?;
            self.cmd.Reset(&alloc, None).map_err(crate::log::err("list Reset"))?;
            self.recording = true;

            // What to draw this frame.
            let (_fpv_view, lens_on, frame, view, scene3d) = shared::with(|s| {
                let fresh = crate::log::elapsed() - s.frame_time < 0.3;
                let on = s.fpv_view && fresh;
                (on, s.lens, if on { Some(s.frame.clone()) } else { None }, s.view, if on { s.scene3d } else { None })
            })
            .unwrap_or((false, false, None, 0, None));

            let mut osd: *const fpv_draw_data = std::ptr::null();
            let mut overlay: *const fpv_draw_data = std::ptr::null();
            if let Some(api) = api {
                self.update_texture(api, fpv::FPV_TEXTURE_OVERLAY_FONT, SLOT_OVERLAY_FONT, fi)?;
                self.update_texture(api, fpv::FPV_TEXTURE_OSD_FONT, SLOT_OSD_FONT, fi)?;
                // Asking for it tells libfpv to draw an HD canvas in it.
                self.update_texture(api, fpv::FPV_TEXTURE_OSD_FONT_HD, SLOT_OSD_FONT_HD, fi)?;
                // The OSD belongs to the goggles: FPV view only. Its look
                // follows the quad's VTX (libfpv ignores the style).
                if let Some(f) = frame.as_ref().filter(|_| view == 0) {
                    osd = (api.fpv_osd_draw_data)(&**f, self.width as f32, self.height as f32, fpv::FPV_OSD_STYLE_ANALOG);
                }
                overlay = (api.fpv_overlay_render)(dt);
                crate::mesh::drawn(overlay.as_ref().map_or(0, |d| d.total_vertex_count));
            }
            // Size this frame's upload buffers for both draw sets.
            {
                let vsize = std::mem::size_of::<fpv::fpv_draw_vertex>();
                let mut need_v = 0usize;
                let mut need_i = 0usize;
                for dd in [osd, overlay] {
                    if !dd.is_null() {
                        need_v += ((*dd).total_vertex_count as usize * vsize + 255) & !255;
                        need_i += ((*dd).total_index_count as usize * 4 + 255) & !255;
                    }
                }
                let mut vb = self.frames[fi].vb.take();
                let mut ib = self.frames[fi].ib.take();
                let r1 = self.ensure_buf(&mut vb, need_v.max(1) * 2);
                let r2 = self.ensure_buf(&mut ib, need_i.max(1) * 2);
                self.frames[fi].vb = vb;
                self.frames[fi].ib = ib;
                r1?;
                r2?;
            }

            let bb = self.back_buffers[fi].clone();
            let rtv = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: self.rtv_heap.GetCPUDescriptorHandleForHeapStart().ptr + fi * self.rtv_size as usize,
            };
            // The video feed (libfpv's goggles) when the player has its effects on.
            let feed = frame.as_ref().filter(|f| view == 0 && f.video_feed.flags != 0 && crate::config::get().video_feed);
            // The drone and its shadow, onto the game's picture before the
            // lens and the video feed take it.
            if let Some(sc) = scene3d.filter(|s| s.model || s.shadow > 0.0 || s.ghost.is_some()) {
                if self.drone.is_none() && !self.drone_failed {
                    let dir = crate::mod_dir().join("libfpv-models");
                    #[cfg(test)]
                    let dir = crate::input::locked(&tests::MODELS).clone().unwrap_or(dir);
                    let made = crate::drone3d::load(&dir, "quad5").and_then(|m| crate::drone3d::Drone3d::new(&self.device, self.format, m));
                    match made {
                        Ok(d) => self.drone = Some(d),
                        Err(e) => {
                            log!("render: no drone model ({e}); the chase and LOS views show no drone");
                            self.drone_failed = true;
                        }
                    }
                }
                if self.drone.as_ref().is_some_and(|d| d.needs_resize(self.width, self.height)) {
                    self.wait_idle();
                }
                if let Some(d) = self.drone.as_mut() {
                    self.cmd.ResourceBarrier(&[transition(&bb, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
                    if let Err(e) = d.draw(&self.device, &self.cmd, rtv, self.width, self.height, &sc) {
                        log!("render: drone model failed: {e}");
                        self.frames[fi].failed.1 = self.drone.take();
                        self.drone_failed = true;
                    }
                    self.cmd.ResourceBarrier(&[transition(&bb, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PRESENT)]);
                }
            }
            if feed.is_some() && self.video.is_none() && !self.video_failed {
                match crate::video::VideoFeed::new(&self.device, self.format) {
                    Ok(v) => {
                        log!("render: video feed ready");
                        self.video = Some(v);
                    }
                    Err(e) => {
                        log!("render: video feed unavailable: {e}");
                        self.video_failed = true;
                    }
                }
            }
            let mut osd_in_signal = false;
            let lens = frame.as_ref().map(|f| f.camera).filter(|c| lens_on && (c.distortion_k1 != 0.0 || c.distortion_k2 != 0.0));
            if let (Some(f), Some(scene), Some(api), true) = (feed, self.scene.clone(), api, self.video.is_some()) {
                // New targets for a new video system or resolution: frames
                // in flight still read the old ones.
                if self.video.as_ref().is_some_and(|v| v.needs_rebuild(&f.video_feed, self.width, self.height)) {
                    let v = &f.video_feed;
                    log!(
                        "render: video feed targets for system {}, flags {:#x}, raster {}x{}",
                        v.system,
                        v.flags,
                        v.raster_width,
                        v.raster_height
                    );
                    self.wait_idle();
                }
                self.cmd.ResourceBarrier(&[
                    transition(&bb, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_COPY_SOURCE),
                    transition(&scene, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_COPY_DEST),
                ]);
                self.cmd.CopyResource(&scene, &bb);
                self.cmd.ResourceBarrier(&[
                    transition(&bb, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET),
                    transition(&scene, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE),
                ]);
                let mut staging = std::mem::take(&mut self.frames[fi].staging);
                let r = self.video.as_mut().unwrap().draw(
                    api,
                    &self.cmd,
                    f,
                    &scene,
                    self.format,
                    self.width,
                    self.height,
                    rtv,
                    &mut staging,
                );
                self.frames[fi].staging = staging;
                match r {
                    Ok(o) => osd_in_signal = o,
                    Err(e) => {
                        log!("render: video feed failed, back to the plain lens: {e}");
                        self.frames[fi].failed.0 = self.video.take();
                        self.video_failed = true;
                    }
                }
                self.setup_rt(rtv);
            } else if let (Some(cam), Some(scene)) = (lens, self.scene.clone()) {
                self.cmd.ResourceBarrier(&[
                    transition(&bb, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_COPY_SOURCE),
                    transition(&scene, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_COPY_DEST),
                ]);
                self.cmd.CopyResource(&scene, &bb);
                self.cmd.ResourceBarrier(&[
                    transition(&bb, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET),
                    transition(&scene, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE),
                ]);
                self.setup_rt(rtv);
                let aspect = self.width as f32 / self.height as f32;
                let consts: [f32; 12] = [
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    cam.distortion_k1,
                    cam.distortion_k2,
                    cam.distortion_zoom.max(0.01),
                    aspect,
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                ];
                self.cmd.SetPipelineState(&self.pso_lens);
                self.cmd.SetGraphicsRoot32BitConstants(0, 12, consts.as_ptr() as *const c_void, 0);
                self.cmd.SetGraphicsRootDescriptorTable(1, self.srv_gpu(SLOT_SCENE));
                self.cmd.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                self.cmd.RSSetScissorRects(&[RECT { left: 0, top: 0, right: self.width as i32, bottom: self.height as i32 }]);
                self.cmd.DrawInstanced(3, 1, 0, 0);
            } else {
                self.cmd.ResourceBarrier(&[transition(&bb, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
                self.setup_rt(rtv);
            }
            let mut vb_off = 0usize;
            let mut ib_off = 0usize;
            if !osd.is_null() && !osd_in_signal {
                self.draw_ui(fi, &*osd, &mut vb_off, &mut ib_off);
            }
            if !overlay.is_null() {
                self.draw_ui(fi, &*overlay, &mut vb_off, &mut ib_off);
            }
            self.cmd.ResourceBarrier(&[transition(&bb, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PRESENT)]);
            self.cmd.Close().map_err(crate::log::err("Close"))?;
            self.recording = false;

            let qraw = self.queue as *mut c_void;
            let queue = ID3D12CommandQueue::from_raw_borrowed(&qraw).unwrap();
            let list: ID3D12CommandList = self.cmd.cast().map_err(crate::log::err("cast"))?;
            queue.ExecuteCommandLists(&[Some(list)]);
            self.fence_value += 1;
            queue.Signal(&self.fence, self.fence_value).map_err(crate::log::err("Signal"))?;
            self.frames[fi].fence_value = self.fence_value;
            Ok(())
        }
    }

    unsafe fn setup_rt(&self, rtv: D3D12_CPU_DESCRIPTOR_HANDLE) {
        unsafe {
            self.cmd.OMSetRenderTargets(1, Some(&rtv), false, None);
            self.cmd.RSSetViewports(&[D3D12_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: self.width as f32,
                Height: self.height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]);
            self.cmd.SetDescriptorHeaps(&[Some(self.srv_heap.clone())]);
            self.cmd.SetGraphicsRootSignature(&self.root_sig);
        }
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        self.wait_idle();
        unsafe {
            // A frame that failed left it open: closed before what it
            // records into goes.
            if self.recording {
                let _ = self.cmd.Close();
            }
            let _ = CloseHandle(self.fence_event);
        }
        let _ = INFINITE;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::faults;
    use std::sync::atomic::AtomicBool;

    /// What the test's libfpv shows: one triangle in the overlay and the
    /// OSD, drawn with a 4x4 font texture.
    fn draw_data() -> &'static fpv_draw_data {
        static DD: OnceLock<usize> = OnceLock::new();
        let a = *DD.get_or_init(|| {
            let v = |x: f32, y: f32| fpv::fpv_draw_vertex { pos: [x, y], uv: [0.0, 0.0], color: 0xffff_ffff };
            let verts: &'static [fpv::fpv_draw_vertex] = Box::leak(Box::new([v(0.0, 0.0), v(32.0, 0.0), v(0.0, 32.0)]));
            let idx: &'static [u32] = Box::leak(Box::new([0u32, 1, 2]));
            let cmd = |texture_id: u64, clip: [f32; 4]| fpv::fpv_draw_cmd { clip_rect: clip, texture_id, index_offset: 0, index_count: 3, vertex_offset: 0 };
            let cmds: &'static [fpv::fpv_draw_cmd] = Box::leak(Box::new([
                cmd(fpv::FPV_TEXTURE_OVERLAY_FONT, [0.0, 0.0, 64.0, 64.0]),
                cmd(fpv::FPV_TEXTURE_OSD_FONT, [0.0, 0.0, 64.0, 64.0]),
                cmd(fpv::FPV_TEXTURE_OSD_FONT_HD, [0.0, 0.0, 64.0, 64.0]),
                // Off screen, an unknown texture, nothing to draw: skipped.
                cmd(fpv::FPV_TEXTURE_OSD_FONT, [100.0, 100.0, 50.0, 50.0]),
                cmd(77, [0.0, 0.0, 64.0, 64.0]),
                fpv::fpv_draw_cmd { index_count: 0, ..cmd(fpv::FPV_TEXTURE_OSD_FONT, [0.0, 0.0, 64.0, 64.0]) },
            ]));
            let list = fpv::fpv_draw_list {
                vertices: verts.as_ptr(),
                vertex_count: 3,
                indices: idx.as_ptr(),
                index_count: 3,
                commands: cmds.as_ptr(),
                command_count: cmds.len() as u32,
                ..unsafe { std::mem::zeroed() }
            };
            let empty = fpv::fpv_draw_list { vertices: std::ptr::null(), ..list };
            let no_commands = fpv::fpv_draw_list { vertex_count: 0, index_count: 0, commands: std::ptr::null(), ..list };
            // More than the set says it has: it would be written past the
            // buffers' end.
            let too_long = fpv::fpv_draw_list { vertex_count: 1 << 24, ..list };
            let lists: &'static [fpv::fpv_draw_list] = Box::leak(Box::new([list, empty, no_commands, too_long]));
            let dd = fpv_draw_data {
                display_size: [64.0, 64.0],
                list_count: lists.len() as u32,
                lists: lists.as_ptr(),
                total_vertex_count: 3,
                total_index_count: 3,
                ..unsafe { std::mem::zeroed() }
            };
            Box::leak(Box::new(dd)) as *const fpv_draw_data as usize
        });
        unsafe { &*(a as *const fpv_draw_data) }
    }

    /// The overlay has nothing to draw this frame.
    static EMPTY: AtomicBool = AtomicBool::new(false);

    /// The overlay is this texture, over the whole screen (0: `draw_data`).
    static QUAD_OF: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn quad(texture_id: u64) -> *const fpv_draw_data {
        let v = |x: f32, y: f32| fpv::fpv_draw_vertex { pos: [x * 64.0, y * 64.0], uv: [x, y], color: 0xffff_ffff };
        let verts: &'static [fpv::fpv_draw_vertex] = Box::leak(Box::new([v(0.0, 0.0), v(1.0, 0.0), v(1.0, 1.0), v(0.0, 1.0)]));
        let idx: &'static [u32] = Box::leak(Box::new([0u32, 1, 2, 0, 2, 3]));
        let cmd = |texture_id, clip_rect| fpv::fpv_draw_cmd { clip_rect, texture_id, index_offset: 0, index_count: 6, vertex_offset: 0 };
        // (The other kind of font before it, off the picture's middle row:
        // each command has its own way to be drawn.)
        let other = if texture_id == fpv::FPV_TEXTURE_OSD_FONT { fpv::FPV_TEXTURE_OVERLAY_FONT } else { fpv::FPV_TEXTURE_OSD_FONT };
        let cmds: &'static [fpv::fpv_draw_cmd] = Box::leak(Box::new([cmd(other, [0.0, 0.0, 64.0, 8.0]), cmd(texture_id, [0.0, 0.0, 64.0, 64.0])]));
        let list = fpv::fpv_draw_list {
            vertices: verts.as_ptr(),
            vertex_count: 4,
            indices: idx.as_ptr(),
            index_count: 6,
            commands: cmds.as_ptr(),
            command_count: 2,
            ..unsafe { std::mem::zeroed() }
        };
        let dd = fpv_draw_data {
            display_size: [64.0, 64.0],
            list_count: 1,
            lists: Box::leak(Box::new(list)),
            total_vertex_count: 4,
            total_index_count: 6,
            ..unsafe { std::mem::zeroed() }
        };
        Box::leak(Box::new(dd))
    }

    unsafe extern "C" fn overlay_render(_dt: f32) -> *const fpv_draw_data {
        if let id @ 1.. = QUAD_OF.load(Ordering::Relaxed) {
            return quad(id);
        }
        static NOTHING: OnceLock<usize> = OnceLock::new();
        if EMPTY.load(Ordering::Relaxed) {
            let dd = fpv_draw_data { total_index_count: 0, ..*draw_data() };
            return *NOTHING.get_or_init(|| Box::leak(Box::new(dd)) as *const _ as usize) as *const fpv_draw_data;
        }
        draw_data()
    }

    unsafe extern "C" fn osd_draw_data(_f: *const fpv::fpv_frame, _w: f32, _h: f32, _style: u32) -> *const fpv_draw_data {
        draw_data()
    }

    static FONT: [u8; 64] = [0xff; 64];
    /// Four columns: black, white, black, white.
    static STRIPES: [u8; 64] = {
        let mut p = [0xff; 64];
        let mut i = 0;
        while i < 64 {
            if i % 8 < 3 {
                p[i] = 0;
            }
            i += 1;
        }
        p
    };
    static WANTS: AtomicBool = AtomicBool::new(false);
    /// libfpv has no font to give.
    static NO_FONT: AtomicBool = AtomicBool::new(false);

    unsafe extern "C" fn texture_get(_id: u64, out: *mut fpv::fpv_texture) -> fpv::fpv_result {
        if NO_FONT.load(Ordering::Relaxed) {
            return -1;
        }
        // 4 TB: a texture that can't be made.
        let side = if BAD_FONT.load(Ordering::Relaxed) { 1 << 20 } else { 4 };
        let revision = FONT_REVISION.load(Ordering::Relaxed);
        let rgba = if QUAD_OF.load(Ordering::Relaxed) == 0 { FONT.as_ptr() } else { STRIPES.as_ptr() };
        unsafe { *out = fpv::fpv_texture { width: side, height: side, rgba, revision, ..std::mem::zeroed() } };
        0
    }
    static BAD_FONT: AtomicBool = AtomicBool::new(false);
    static FONT_REVISION: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

    /// The libfpv every GPU test draws (the hooks keep the first one).
    fn test_api() -> &'static fpv::Api {
        let mut api = fpv::Api::stub();
        api.fpv_overlay_render = overlay_render;
        api.fpv_osd_draw_data = osd_draw_data;
        api.fpv_texture_get = texture_get;
        api.fpv_overlay_wants_input = wants_input;
        Box::leak(Box::new(api))
    }

    /// Runs `f` on a hidden window that the mod draws on. Not where there is
    /// no Direct3D 12: that test is skipped.
    fn on_a_screen(f: impl FnOnce(Screen)) {
        match Screen::new() {
            Some(s) => f(s),
            None => println!("no Direct3D 12 here: skipped"),
        }
    }

    thread_local! {
        static SCREENS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn without_direct3d_12_there_is_no_screen() {
        let screen = |_: Screen| SCREENS.set(SCREENS.get() + 1);
        let (_, hit) = faults::failing(&["D3D12CreateDevice"], 0, || on_a_screen(screen));
        assert!(hit.is_some() && SCREENS.get() == 0);
        on_a_screen(screen);
        assert_eq!(SCREENS.get(), 1);
    }

    /// A hidden window the mod draws on, its first frame drawn. None where
    /// there is no D3D12.
    struct Screen {
        hwnd: HWND,
        device: ID3D12Device,
        queue: ID3D12CommandQueue,
        sc: IDXGISwapChain3,
        _g: crate::testing::Globals,
    }

    impl Screen {
        fn new() -> Option<Screen> {
            let g = crate::testing::globals();
            crate::shared::init();
            shared::with(|s| s.fpv_view = false);
            for f in [&WANTS, &NO_FONT, &BAD_FONT, &EMPTY] {
                f.store(false, Ordering::Relaxed);
            }
            QUAD_OF.store(0, Ordering::Relaxed);
            let (hwnd, device, queue, sc) = unsafe { window_with_swapchain(128, 96) }?;
            install(Some(test_api())).unwrap();
            // Each screen's clock starts past the last one's: `log_every!`
            // keeps its last time per call site, for all threads.
            static START: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
            crate::log::set_clock(3.0e7 + START.fetch_add(1, Ordering::Relaxed) as f64 * 1.0e6);
            RETRY_AT.store(0, Ordering::Relaxed);
            // As at the game's start: no queue yet.
            keep_queue(None);
            let s = Screen { hwnd, device, queue, sc, _g: g };
            unsafe { submit(&s.device, &s.queue) };
            assert!(s.draws(), "the first frame");
            Some(s)
        }

        /// The game resizes: once the GPU is done, as Direct3D asks.
        fn resize(&self, buffers: u32, w: u32, h: u32, format: DXGI_FORMAT) {
            flush(&self.device, &self.queue);
            unsafe { self.sc.ResizeBuffers(buffers, w, h, format, DXGI_SWAP_CHAIN_FLAG(0)) }.unwrap();
        }

        /// The red of the middle row of the next frame, as the mod draws it
        /// (read back before it is shown).
        fn middle_row(&self) -> Vec<u8> {
            let size = 1024 * 96;
            unsafe {
                renderer().as_mut().unwrap().frame(&self.sc, Some(test_api())).unwrap();
                let bb: ID3D12Resource = self.sc.GetBuffer(self.sc.GetCurrentBackBufferIndex()).unwrap();
                let mut back: Option<ID3D12Resource> = None;
                let heap = heap_props(D3D12_HEAP_TYPE_READBACK);
                self.device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &buffer_desc(size), D3D12_RESOURCE_STATE_COPY_DEST, None, &mut back).unwrap();
                let back = back.unwrap();
                let src = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&bb),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                let footprint = D3D12_SUBRESOURCE_FOOTPRINT { Format: DXGI_FORMAT_R8G8B8A8_UNORM, Width: 128, Height: 96, Depth: 1, RowPitch: 1024 };
                let dst = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&back),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT { Offset: 0, Footprint: footprint } },
                };
                let alloc: ID3D12CommandAllocator = self.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
                let list: ID3D12GraphicsCommandList = self.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).unwrap();
                list.ResourceBarrier(&[transition(&bb, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                list.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
                list.ResourceBarrier(&[transition(&bb, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_PRESENT)]);
                list.Close().unwrap();
                self.queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
                flush(&self.device, &self.queue);
                let mut p: *mut c_void = std::ptr::null_mut();
                back.Map(0, None, Some(&mut p)).unwrap();
                let row = std::slice::from_raw_parts((p as *const u8).add(48 * 1024), 128 * 4);
                row.iter().step_by(4).copied().collect()
            }
        }

        /// Presents a frame; whether the mod drew on it.
        fn draws(&self) -> bool {
            // `log_every!` lines are due again.
            crate::log::set_clock(crate::log::elapsed() + 20.0);
            let start = std::time::Instant::now();
            let r = unsafe { self.sc.Present(0, DXGI_PRESENT(0)) };
            assert!(r.is_ok(), "{r:?}: {:?}; {:#?}", unsafe { self.device.GetDeviceRemovedReason() }, crate::log::take_lines());
            // (A frame that fails leaves no renderer.)
            RENDERER.lock().unwrap().as_ref().is_some_and(|r| r.swapchain == self.sc.as_raw() as usize && r.last_time >= start)
        }
    }

    /// Waits until `queue` has done all it was given.
    fn flush(device: &ID3D12Device, queue: &ID3D12CommandQueue) {
        unsafe {
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            // (No event: the call returns once the value is reached.)
            let _ = queue.Signal(&fence, 1).and_then(|()| fence.SetEventOnCompletion(1, HANDLE::default()));
        }
    }

    impl Drop for Screen {
        fn drop(&mut self) {
            // Its renderer holds the back buffers; the last present is done
            // before the swap chain goes.
            renderer().take();
            flush(&self.device, &self.queue);
            let _ = unsafe { DestroyWindow(self.hwnd) };
            let found = complaints(&self.device);
            assert!(std::thread::panicking() || found.is_empty(), "D3D12's debug layer: {found:#?}");
        }
    }

    /// What D3D12's debug layer found wrong since the last call: nothing
    /// where it isn't on (`D3D_DEBUG`) or isn't there (Windows' optional
    /// feature "Graphics Tools").
    fn complaints(device: &ID3D12Device) -> Vec<String> {
        let mut found = Vec::new();
        let Ok(q) = device.cast::<ID3D12InfoQueue>() else { return found };
        unsafe {
            for i in 0..q.GetNumStoredMessages() {
                let mut n = 0usize;
                let _ = q.GetMessage(i, None, &mut n);
                let mut m = vec![0u64; n / 8 + 1];
                let m = m.as_mut_ptr() as *mut D3D12_MESSAGE;
                q.GetMessage(i, Some(m), &mut n).unwrap();
                let m = &*m;
                // (A texture that can't be made is a test's.)
                let wrong = m.Severity.0 <= D3D12_MESSAGE_SEVERITY_ERROR.0 && m.ID != D3D12_MESSAGE_ID_CREATERESOURCEANDHEAP_OUTOFMEMORY_RETURN;
                let text = String::from_utf8_lossy(std::slice::from_raw_parts(m.pDescription, m.DescriptionByteLength)).into_owned();
                found.extend(wrong.then_some(text));
            }
            q.ClearStoredMessages();
        }
        found
    }

    #[test]
    fn a_frame_that_fails_is_drawn_again_at_the_next_one() {
        on_a_screen(|s| {
            crate::log::take_lines();
            BAD_FONT.store(true, Ordering::Relaxed);
            assert!(!s.draws());
            assert!(crate::log::take_lines().iter().any(|l| l.starts_with("render: frame failed, starting afresh: texture")));
            // Not every frame: a second later.
            let ready = |log: Vec<String>| log.iter().filter(|l| l.starts_with("render: ready on swap chain")).count();
            for _ in 0..5 {
                unsafe { s.sc.Present(0, DXGI_PRESENT(0)).unwrap() };
            }
            assert_eq!(ready(crate::log::take_lines()), 0);
            assert!(!s.draws());
            assert_eq!(ready(crate::log::take_lines()), 1);
            BAD_FONT.store(false, Ordering::Relaxed);
            assert!(s.draws(), "{:?}", crate::log::take_lines());
            assert!(s.draws());
        });
    }

    /// Everything there is to draw: the feed with the OSD in its signal, the
    /// drone and its shadow, libfpv's overlay.
    fn show_all() {
        show(fpv::FPV_VIDEO_FEED_NOISE | fpv::FPV_VIDEO_FEED_RESOLUTION | fpv::FPV_VIDEO_FEED_OSD_IN_SIGNAL, fpv::FPV_VIDEO_NTSC, 0, 0.2, true);
        shared::with(|s| s.frame_time += 20.0);
    }

    #[test]
    fn whatever_call_fails_the_next_frames_are_drawn() {
        // In a process of its own: with D3D12's debug layer, which can only
        // be switched on before the first device.
        crate::testing::alone("render::tests::alone_every_call_fails_in_turn", &[("D3D_DEBUG", std::path::Path::new("1"))]);
    }

    #[test]
    #[ignore = "in a process of its own: whatever_call_fails_the_next_frames_are_drawn"]
    fn alone_every_call_fails_in_turn() {
        on_a_screen(|s| {
            models();
            faults::watch(&s.sc, &s.queue);
            // (Not the queue's signal: without it the debug layer never knows that
            // the GPU is done, and ends the process.)
            let calls = faults::all_but("Signal");
            let (mut hits, mut all): (Vec<&str>, Vec<String>) = (Vec::new(), Vec::new());
            // Making the renderer, the drone and the video feed, and their first
            // frame: each call of it fails once, then each that makes something
            // says it did and gives nothing.
            for nothing in [false, true] {
                for skip in 0.. {
                    *renderer() = None;
                    RETRY_AT.store(0, Ordering::Relaxed);
                    crate::log::take_lines();
                    show_all();
                    let frame = || unsafe { on_present(s.sc.as_raw(), 0) };
                    let (_, hit) = if nothing { faults::giving_nothing(&calls, skip, frame) } else { faults::failing(&calls, skip, frame) };
                    let Some(hit) = hit else { break };
                    hits.push(hit);
                    let log = crate::log::take_lines();
                    assert!(!log.iter().any(|l| l.contains("panic")), "{hit}: {log:#?}");
                    // Which it was is in the log, but for the few that only leave
                    // this frame out or the display's size as it was (and the
                    // DLL's folder: these tests have a model of their own).
                    let quiet = ["GetModuleFileNameW", "swap chain QueryInterface", "swap chain GetDevice", "GetHwnd", "GetDesc1", "GetClientRect", "GetDpiForWindow"];
                    let said = ["render: init failed: ", "render: frame failed, starting afresh: ", "render: no drone model (", "render: drone model failed: ", "render: video feed unavailable: ", "render: video feed failed, "];
                    assert!(quiet.contains(&hit) || log.iter().any(|l| said.iter().any(|s| l.starts_with(s))), "{hit}: {log:#?}");
                    all.extend(log);
                    show_all();
                    for _ in 0..2 {
                        assert!(s.draws(), "after {hit}: {:#?}", crate::log::take_lines());
                    }
                    assert_eq!(complaints(&s.device), [""; 0], "{hit}, call {skip}");
                }
            }
            // The targets alone, made again after a resize: one the mod was told
            // of, and one it wasn't.
            for told in [true, false] {
                for skip in 0.. {
                    assert!(s.draws(), "{:#?}", crate::log::take_lines());
                    let mut g = renderer();
                    let r = g.as_mut().unwrap();
                    r.wait_idle();
                    if told {
                        r.release_targets();
                    } else {
                        r.width += 8;
                    }
                    drop(g);
                    crate::log::set_clock(crate::log::elapsed() + 20.0);
                    crate::log::take_lines();
                    let (_, hit) = faults::failing(&["GetBuffer"], skip, || unsafe { on_present(s.sc.as_raw(), 0) });
                    if hit.is_none() {
                        assert!(skip == 2, "each of the two buffers: {skip}");
                        break;
                    }
                    assert!(crate::log::take_lines().iter().any(|l| l.starts_with("render: frame failed, starting afresh: GetBuffer")));
                }
            }
            // (The debug layer, where there is one, does find a mistake: a
            // command list closed twice.)
            unsafe {
                let alloc: ID3D12CommandAllocator = s.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
                let list: ID3D12GraphicsCommandList = s.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).unwrap();
                list.Close().unwrap();
                let _ = list.Close();
            }
            assert_eq!(complaints(&s.device).is_empty(), s.device.cast::<ID3D12InfoQueue>().is_err());
            // Each step of the drone's and the feed's making was one of them.
            for want in ["drone model (no root signature blob)", "drone model (no drone vertex buffer)", "drone model failed: no depth buffer", "feed unavailable: no OSD texture"] {
                assert!(all.iter().any(|l| l.contains(want)), "{want}: {all:#?}");
            }
            for call in ["D3DCompile", "D3D12SerializeRootSignature", "CreateCommittedResource", "Map", "GetBuffer", "list Reset", "list Close", "list QueryInterface"] {
                assert!(hits.contains(&call), "{call}: {hits:?}");
            }
            shared::with(|d| d.fpv_view = false);
        });
    }

    #[test]
    fn without_libfpv_the_games_frames_go_on() {
        crate::testing::alone("render::tests::alone_without_libfpv", &[]);
    }

    #[test]
    #[ignore = "in a process of its own: without_libfpv_the_games_frames_go_on"]
    fn alone_without_libfpv() {
        install(None).unwrap();
        on_a_screen(|s| {
            show(0, 0, 0, 0.3, true);
            for _ in 0..3 {
                assert!(s.draws(), "{:#?}", crate::log::take_lines());
            }
            shared::with(|d| d.fpv_view = false);
        });
    }

    #[test]
    fn a_frame_whose_end_the_gpu_wont_tell_is_the_last_of_its_renderer() {
        on_a_screen(|s| {
            faults::watch(&s.sc, &s.queue);
            // (`log_every!`: past any other test's frame that failed.)
            crate::log::set_clock(crate::log::elapsed() + 1.0e5);
            crate::log::take_lines();
            let (_, hit) = faults::failing(&["Signal"], 0, || unsafe { on_present(s.sc.as_raw(), 0) });
            assert!(hit.is_some() && renderer().is_none());
            assert!(crate::log::take_lines().iter().any(|l| l.starts_with("render: frame failed, starting afresh: Signal: ")));
            assert!(s.draws() && s.draws());
        });
    }

    #[test]
    fn waiting_for_the_gpu_ends_when_it_is_done_and_not_before() {
        on_a_screen(|s| {
            faults::watch(&s.sc, &s.queue);
            *renderer() = None;
            // (Longer than one wait for the event, which is 2 s; then a moment.)
            for (i, no_event, held) in [(1, false, 2100), (2, true, 50)] {
                // The GPU held up until the thread lets it go.
                let gate: ID3D12Fence = unsafe { s.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.unwrap();
                unsafe { s.queue.Wait(&gate, i) }.unwrap();
                assert!(s.draws());
                let g = renderer();
                let r = g.as_ref().unwrap();
                let done = || unsafe { r.fence.GetCompletedValue() } >= r.fence_value;
                assert!(!done(), "held up");
                // The event of a wait that ran out, set since.
                unsafe { windows::Win32::System::Threading::SetEvent(r.fence_event) }.unwrap();
                let opens = std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(held));
                    unsafe { gate.Signal(i) }.unwrap();
                });
                if no_event {
                    faults::all_failing(&["SetEventOnCompletion"], 0, || r.wait_idle());
                } else {
                    r.wait_idle();
                }
                assert!(done(), "without an event: {no_event}");
                opens.join().unwrap();
            }
        });
    }

    #[test]
    fn an_install_that_fails_anywhere_says_so_and_a_later_one_works() {
        crate::testing::alone("render::tests::alone_the_install_fails_in_turn", &[]);
    }

    #[test]
    #[ignore = "in a process of its own: an_install_that_fails_anywhere_says_so_and_a_later_one_works"]
    fn alone_the_install_fails_in_turn() {
        let errors = faults::each_install(0, || install(Some(test_api())));
        let functions = ["ExecuteCommandLists", "ResizeBuffers", "ResizeBuffers1", "Present1", "Present"];
        let detours = functions.iter().flat_map(|f| [format!("enable {f}: "), format!("{f} detour: ")]);
        let makes = ["GetModuleHandleW", "CreateWindowExW", "D3D12CreateDevice", "CreateCommandQueue", "CreateDXGIFactory1", "CreateSwapChainForHwnd"];
        for want in detours.chain(makes.iter().map(|m| format!("{m}: "))) {
            assert!(errors.iter().any(|e| e.starts_with(&want)), "{want}: {errors:#?}");
        }
        for nothing in ["D3D12CreateDevice", "CreateCommandQueue", "CreateDXGIFactory1", "CreateSwapChainForHwnd"] {
            faults::giving_nothing(&[nothing], 0, || install(Some(test_api()))).0.unwrap_err();
        }
        assert!(Screen::new().is_some());
    }

    #[test]
    fn a_new_back_buffer_format_count_or_size_is_drawn_on() {
        on_a_screen(|s| {
            // HDR switched on in the game's options; then more buffers.
            for (buffers, w, h) in [(2, 128, 96), (3, 160, 120)] {
                s.resize(buffers, w, h, DXGI_FORMAT_R10G10B10A2_UNORM);
                for i in 0..4 {
                    assert!(s.draws(), "frame {i} with {buffers} buffers: {:?}", crate::log::take_lines());
                }
            }
            // A size the mod wasn't told about.
            RENDERER.lock().unwrap().as_mut().unwrap().width += 8;
            assert!(s.draws() && RENDERER.lock().unwrap().as_ref().unwrap().width == 160);
        });
    }

    #[test]
    fn after_a_resize_the_video_feed_reads_the_new_picture_not_the_freed_one() {
        on_a_screen(|s| {
            // The drone in sight as well: its depth buffer follows the size.
            models();
            for i in 0..5 {
                // The feed's own targets don't change with the window (its
                // resolution effect): only the game's picture is another.
                show(fpv::FPV_VIDEO_FEED_NOISE | fpv::FPV_VIDEO_FEED_RESOLUTION, fpv::FPV_VIDEO_NTSC, 0, 0.2, true);
                shared::with(|d| d.frame_time = crate::log::elapsed() + 20.0);
                assert!(s.draws());
                let g = RENDERER.lock().unwrap();
                let r = g.as_ref().unwrap();
                let scene = r.scene.as_ref().unwrap();
                // (Kept by the feed: its address can't come back as another's.)
                assert_eq!(r.video.as_ref().unwrap().scene_read(), Some(scene));
                drop(g);
                s.resize(0, 128 + 16 * (i % 2), 96, DXGI_FORMAT_UNKNOWN);
                assert!(renderer().as_ref().unwrap().scene.is_none(), "let go for the resize");
            }
            shared::with(|d| d.fpv_view = false);
        });
    }

    #[test]
    fn a_panic_while_drawing_leaves_the_game_resizing_and_the_mod_drawing() {
        on_a_screen(|s| {
            let _ = std::thread::spawn(|| {
                let _r = RENDERER.lock().unwrap();
                panic!("while drawing");
            })
            .join();
            assert!(RENDERER.is_poisoned());
            // The game's resize works only with every back buffer let go.
            s.resize(0, 200, 100, DXGI_FORMAT_UNKNOWN);
            assert!(!RENDERER.is_poisoned() && crate::log::take_lines().contains(&"render: starting afresh after a panic".to_string()));
            assert!(s.draws(), "{:?}", crate::log::take_lines());
            // A panic in a frame stays out of the game's present (here: a
            // renderer that has lost its frames).
            flush(&s.device, &s.queue);
            renderer().as_mut().unwrap().frames.clear();
            crate::log::set_clock(crate::log::elapsed() + 1.0e4);
            unsafe { on_present(s.sc.as_raw(), 0) };
            assert!(RENDERER.is_poisoned() && crate::log::take_lines().iter().any(|l| l.starts_with("render: panic in Present")));
            // (The game always gives its swap chain.)
            unsafe { on_present(std::ptr::null_mut(), 0) };
            crate::log::set_clock(crate::log::elapsed() + 20.0);
            unsafe { on_present(s.sc.as_raw(), 0) };
            assert!(!RENDERER.is_poisoned() && s.draws(), "{:?}", crate::log::take_lines());
        });
    }

    #[test]
    fn only_the_games_own_window_is_drawn_on() {
        on_a_screen(|s| {
            let mut g = crate::testing::FakeGame::new();
            let w = g.singleton::<eldenring::cs::CSWindowImp>();
            w.window_handle = 0x1234;
            assert!(!s.draws(), "another window");
            w.window_handle = s.hwnd.0 as isize;
            assert!(s.draws());
        });
    }

    /// libfpv draws a quad per glyph of the analog OSD's font, side by side in
    /// one texture: smoothed, each would be blurred and have its neighbours'
    /// edges on it.
    #[test]
    fn the_analog_osds_font_is_drawn_pixel_by_pixel_and_the_others_smoothed() {
        on_a_screen(|s| {
            let row = |id| {
                QUAD_OF.store(id, Ordering::Relaxed);
                FONT_REVISION.fetch_add(1, Ordering::Relaxed);
                s.middle_row()
            };
            let osd = row(fpv::FPV_TEXTURE_OSD_FONT);
            let want: Vec<u8> = (0..128).map(|x| if x / 32 % 2 == 0 { 0 } else { 255 }).collect();
            assert_eq!(osd, want);
            for id in [fpv::FPV_TEXTURE_OVERLAY_FONT, fpv::FPV_TEXTURE_OSD_FONT_HD] {
                let row = row(id);
                assert!(row[0] == 0 && row[127] == 255 && row[32].abs_diff(128) < 8, "{id}: {row:?}");
            }
        });
    }

    #[test]
    fn a_new_font_or_none_and_an_empty_overlay_are_drawn_as_they_come() {
        on_a_screen(|s| {
            // libfpv makes its font again (a new size), with frames under way.
            for _ in 0..10 {
                FONT_REVISION.fetch_add(1, Ordering::Relaxed);
                assert!(s.draws());
            }
            assert_eq!(RENDERER.lock().unwrap().as_ref().unwrap().textures[0].as_ref().unwrap().revision, FONT_REVISION.load(Ordering::Relaxed));
            assert_eq!(crate::mesh::DRAWN.load(Ordering::Relaxed), 3, "the mesh knows how much libfpv draws");
            EMPTY.store(true, Ordering::Relaxed);
            assert!(s.draws());
            EMPTY.store(false, Ordering::Relaxed);
            // From the start without a font: its draws are left out.
            RENDERER.lock().unwrap().take();
            NO_FONT.store(true, Ordering::Relaxed);
            assert!(s.draws());
            assert!(RENDERER.lock().unwrap().as_ref().unwrap().textures.iter().all(|t| t.is_none()));
            NO_FONT.store(false, Ordering::Relaxed);
            assert!(s.draws());
        });
    }

    #[test]
    fn without_the_drones_model_the_other_views_say_so_once_and_draw_on() {
        on_a_screen(|s| {
            *crate::input::locked(&MODELS) = Some(crate::testing::temp_dir("no-models"));
            crate::log::take_lines();
            show(0, 0, 0, 0.0, true);
            for _ in 0..3 {
                shared::with(|d| d.frame_time = crate::log::elapsed() + 20.0);
                assert!(s.draws());
            }
            let log = crate::log::take_lines();
            assert_eq!(log.iter().filter(|l| l.starts_with("render: no drone model (quad5.obj")).count(), 1, "{log:?}");
            shared::with(|d| d.fpv_view = false);
        });
    }

    #[test]
    fn a_queue_of_another_device_is_never_drawn_on() {
        on_a_screen(|s| {
            let q = LAST_DIRECT_QUEUE.load(Ordering::Relaxed);
            // Something else in the game's process works on another GPU (here:
            // the PC's own next to the software one; none on CI).
            let mut other: Option<ID3D12Device> = None;
            let _ = unsafe { D3D12CreateDevice(None, D3D_FEATURE_LEVEL_11_0, &mut other) };
            for other in other.iter().filter(|d| d.as_raw() != s.device.as_raw()) {
                let desc = D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() };
                let queue: ID3D12CommandQueue = unsafe { other.CreateCommandQueue(&desc) }.unwrap();
                unsafe { submit(other, &queue) };
                assert_eq!(LAST_DIRECT_QUEUE.load(Ordering::Relaxed), q, "still the game's");
                assert!(s.draws());
                // Submitted there before the game's first present: not drawn on.
                keep_queue(Some(&queue));
                SCREEN_DEVICE.store(0, Ordering::Relaxed);
                assert!(!s.draws());
                assert_ne!(LAST_DIRECT_QUEUE.load(Ordering::Relaxed), queue.as_raw() as usize);
                unsafe { submit(&s.device, &s.queue) };
                assert!(s.draws(), "once the game submits");
            }
            unsafe { s.device.GetDeviceRemovedReason() }.unwrap();
        });
    }

    #[test]
    fn work_on_a_copy_queue_is_not_the_games_drawing() {
        on_a_screen(|s| {
            let q = LAST_DIRECT_QUEUE.load(Ordering::Relaxed);
            unsafe {
                let kind = D3D12_COMMAND_LIST_TYPE_COPY;
                let copy: ID3D12CommandQueue = s.device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: kind, ..Default::default() }).unwrap();
                let alloc: ID3D12CommandAllocator = s.device.CreateCommandAllocator(kind).unwrap();
                let list: ID3D12GraphicsCommandList = s.device.CreateCommandList(0, kind, &alloc, None).unwrap();
                list.Close().unwrap();
                copy.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
            }
            assert_eq!(LAST_DIRECT_QUEUE.load(Ordering::Relaxed), q);
            assert!(s.draws());
        });
    }

    /// The drone's model next to the DLL (here: the test executable).
    fn models() {
        let models = crate::testing::temp_dir("models");
        std::fs::write(models.join("quad5.mtl"), "newmtl frame\nKd 0.1 0.2 0.3\nNs 10\nnewmtl disc\nKd 1 1 1\nd 0.4\n").unwrap();
        std::fs::write(
            models.join("quad5.obj"),
            "o body\n\nusemtl frame\nv 0.1 0 0\nv 0 0 0.1\nv 0 0.1 0\nv 0.1 0.1 0.1\nf 1 2 3 4\no prop_still_2\nf 1 2 3\no prop_spin_2\nusemtl disc\nf 1 2 3\n",
        )
        .unwrap();
        *crate::input::locked(&MODELS) = Some(models);
    }

    /// Where the drone's model is for the tests of this process ([`models`];
    /// None: next to the DLL, as in the game).
    pub static MODELS: Mutex<Option<std::path::PathBuf>> = Mutex::new(None);

    /// The current frame's feed changed by `f`.
    fn feed_with(f: impl FnOnce(&mut fpv::fpv_frame)) {
        shared::with(|s| f(&mut s.frame));
    }

    /// How many times the video feed's targets were made in `log`.
    fn rebuilds(log: &[String]) -> usize {
        log.iter().filter(|l| l.contains("render: video feed targets")).count()
    }

    unsafe extern "C" fn wants_input() -> std::ffi::c_int {
        WANTS.load(Ordering::Relaxed) as std::ffi::c_int
    }

    /// A hidden window with a D3D12 device, queue and swap chain, or None
    /// where D3D12 isn't there (CI runners without a GPU or WARP).
    unsafe fn window_with_swapchain(w: u32, h: u32) -> Option<(HWND, ID3D12Device, ID3D12CommandQueue, IDXGISwapChain3)> {
        unsafe {
            // WARP, the software renderer: the same on every PC and on CI.
            if std::env::var("D3D_DEBUG").is_ok() {
                let mut d: Option<ID3D12Debug> = None;
                D3D12GetDebugInterface(&mut d).unwrap();
                d.unwrap().EnableDebugLayer();
            }
            let factory: IDXGIFactory4 = CreateDXGIFactory1().unwrap();
            let warp: IDXGIAdapter = factory.EnumWarpAdapter().unwrap();
            let mut device: Option<ID3D12Device> = None;
            let _ = D3D12CreateDevice(&warp, D3D_FEATURE_LEVEL_11_0, &mut device);
            let device = device?;
            let hinst = GetModuleHandleW(None).unwrap();
            let class = w!("libfpv_eldenring_test");
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(dummy_wndproc),
                hInstance: hinst.into(),
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassExW(&wc);
            let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), class, w!("test"), WS_OVERLAPPEDWINDOW, 0, 0, w as i32, h as i32, None, None, Some(hinst.into()), None).unwrap();
            let queue: ID3D12CommandQueue =
                device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() }).unwrap();
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: w,
                Height: h,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                ..Default::default()
            };
            let sc: IDXGISwapChain1 = factory.CreateSwapChainForHwnd(&queue, hwnd, &desc, None, None).unwrap();
            Some((hwnd, device, queue, sc.cast().unwrap()))
        }
    }

    /// The game submits work on its direct queue (the hook keeps it).
    unsafe fn submit(device: &ID3D12Device, queue: &ID3D12CommandQueue) {
        unsafe {
            let alloc: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).unwrap();
            list.Close().unwrap();
            queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
            // (Done with before its allocator goes.)
            flush(device, queue);
        }
    }

    fn show(feed: u32, system: u32, frozen: u32, k1: f32, scene: bool) {
        shared::with(|s| {
            s.fpv_view = true;
            s.frame_time = crate::log::elapsed();
            s.lens = true;
            s.view = 0;
            let mut f = crate::testing::frame_at(glam::Vec3::ZERO);
            f.video_feed.flags = feed;
            f.video_feed.system = system;
            f.video_feed.frozen = frozen;
            f.video_feed.line_count = 240;
            f.video_feed.raster_width = 320;
            f.video_feed.raster_height = 240;
            f.camera.distortion_k1 = k1;
            s.frame = f;
            s.scene3d = scene.then(|| shared::Scene3d {
                cam_pos: [0.0, 1.0, -3.0],
                right: [1.0, 0.0, 0.0],
                up: [0.0, 1.0, 0.0],
                forward: [0.0, 0.0, 1.0],
                fov_y: 1.0,
                rot: [0.0, 0.0, 0.0, 1.0],
                model: true,
                ground: [0.0, -1.0, 0.0],
                normal: [0.0, 1.0, 0.0],
                shadow: 0.5,
                ..Default::default()
            });
        });
    }

    #[test]
    fn presents_draw_the_feed_the_lens_the_drone_and_libfpvs_ui() {
        on_a_screen(|s| {
            // (With the screen, which one test at a time has: another one's
            // models, or none, would take their place.)
            models();
            let (hwnd, device, queue, sc) = (s.hwnd, &s.device, &s.queue, &s.sc);
            // As at the game's start: no queue and no renderer yet.
            *renderer() = None;
            keep_queue(None);
            // (`Screen::new`'s lines are part of the log looked at below.)
            let mut kept = crate::log::take_lines();
            RETRY_AT.store(0, Ordering::Relaxed);
            unsafe {
                // Before the game submitted on its queue: nothing drawn yet.
                sc.Present(0, DXGI_PRESENT(0)).unwrap();
                submit(device, queue);
                // Analog with the OSD in the signal, the drone model and shadow.
                show(fpv::FPV_VIDEO_FEED_NOISE | fpv::FPV_VIDEO_FEED_RESOLUTION | fpv::FPV_VIDEO_FEED_OSD_IN_SIGNAL, fpv::FPV_VIDEO_NTSC, 0, 0.2, true);
                sc.Present(0, DXGI_PRESENT(0)).unwrap();
                // The props spinning (their blur discs), one broken; then
                // neither the model nor its shadow.
                shared::with(|s| {
                    let d = s.scene3d.as_mut().unwrap();
                    (d.rpm, d.prop_damage) = ([20000.0; 4], [0.0, 0.0, 1.0, 0.0]);
                });
                sc.Present(0, DXGI_PRESENT(0)).unwrap();
                shared::with(|s| s.scene3d.as_mut().unwrap().rpm[2] = 20000.0);
                shared::with(|s| s.scene3d.as_mut().unwrap().prop_damage[2] = 0.0);
                sc.Present(0, DXGI_PRESENT(0)).unwrap();
                // The model without its shadow (no ground in sight), the shadow
                // without the model (the FPV view), then neither.
                for (model, shadow) in [(true, 0.0), (false, 0.5), (false, 0.0)] {
                    shared::with(|s| {
                        let d = s.scene3d.as_mut().unwrap();
                        (d.model, d.shadow) = (model, shadow);
                    });
                    sc.Present(0, DXGI_PRESENT(0)).unwrap();
                }
                // A ghost by itself, its props spinning, one of them broken.
                shared::with(|s| {
                    s.scene3d.as_mut().unwrap().ghost = Some(shared::Ghost3d {
                        pos: [1.0, 0.0, 2.0],
                        rot: [0.0, 0.0, 0.0, 1.0],
                        rpm: [20000.0; 4],
                        prop_damage: [0.0, 1.0, 0.0, 0.0],
                    });
                });
                sc.Present(0, DXGI_PRESENT(0)).unwrap();
                assert!(renderer().as_ref().is_some_and(|r| r.drone.is_some()), "the drone was drawn");
                // PAL, frozen; then digital; then the plain lens; then nothing.
                show(fpv::FPV_VIDEO_FEED_NOISE, fpv::FPV_VIDEO_PAL, 1, 0.2, false);
                sc.Present(0, DXGI_PRESENT(0)).unwrap();
                show(fpv::FPV_VIDEO_FEED_RESOLUTION, fpv::FPV_VIDEO_DIGITAL, 0, 0.0, false);
                sc.Present(0, DXGI_PRESENT(0)).unwrap();
                // Back and forth between the systems, a frame each: new targets
                // while the last frame may still use the old ones.
                for system in [fpv::FPV_VIDEO_NTSC, fpv::FPV_VIDEO_PAL, fpv::FPV_VIDEO_DIGITAL, fpv::FPV_VIDEO_PAL] {
                    show(fpv::FPV_VIDEO_FEED_NOISE | fpv::FPV_VIDEO_FEED_RESOLUTION, system, 0, 0.2, false);
                    sc.Present(0, DXGI_PRESENT(0)).unwrap();
                }
                // The same feed frame after frame: its targets stay (making
                // them waits for the GPU); its fields, OSD rows and signal
                // settings change.
                let analog = fpv::FPV_VIDEO_FEED_NOISE | fpv::FPV_VIDEO_FEED_RESOLUTION | fpv::FPV_VIDEO_FEED_OSD_IN_SIGNAL;
                kept.extend(crate::log::take_lines());
                show(analog, fpv::FPV_VIDEO_NTSC, 0, 0.2, false);
                sc.Present(0, DXGI_PRESENT(0)).unwrap();
                let before = crate::log::take_lines();
                for i in 0..4u32 {
                    feed_with(|f| {
                        let v = &mut f.video_feed;
                        v.field = i / 2;
                        v.osd_rows = [13, 16, 0, 16][i as usize];
                        (v.luma_cycles, v.chroma_cycles, v.subcarrier_cycles) = (300.0, 120.0, 227.5);
                        f.camera.distortion_zoom = 1.1;
                        f.osd[i as usize] = b'A';
                    });
                    sc.Present(0, DXGI_PRESENT(0)).unwrap();
                }
                let same = crate::log::take_lines();
                assert!(rebuilds(&before) == 1 && rebuilds(&same) == 0, "{before:#?} {same:#?}");
                // A feed that gives no raster width: the targets' own.
                feed_with(|f| (f.video_feed.raster_width, f.video_feed.raster_height) = (0, 0));
                sc.Present(0, DXGI_PRESENT(0)).unwrap();
                kept.extend(before);
                kept.extend(same);
                // Digital and frozen: the last picture held.
                show(fpv::FPV_VIDEO_FEED_NOISE, fpv::FPV_VIDEO_DIGITAL, 1, 0.0, false);
                sc.Present(0, DXGI_PRESENT(0)).unwrap();
                sc.Present(0, DXGI_PRESENT(0)).unwrap();
                // No OSD font from libfpv: the OSD is left as it was.
                NO_FONT.store(true, Ordering::Relaxed);
                show(analog, fpv::FPV_VIDEO_PAL, 0, 0.2, false);
                feed_with(|f| f.osd[0] = b'B');
                sc.Present(0, DXGI_PRESENT(0)).unwrap();
                NO_FONT.store(false, Ordering::Relaxed);
                show(0, 0, 0, 0.3, false);
                sc.Present(0, DXGI_PRESENT(0)).unwrap();
                shared::with(|s| s.fpv_view = false);
                let _ = sc.Present(0, DXGI_PRESENT_TEST);
                sc.Present(0, DXGI_PRESENT(0)).unwrap();
                // A resize: the back buffers go first.
                flush(device, queue);
                sc.ResizeBuffers(0, 160, 120, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0)).unwrap();
                let masks = [1u32, 1];
                let queues: [Option<windows::core::IUnknown>; 2] = [Some(queue.cast().unwrap()), Some(queue.cast().unwrap())];
                sc.ResizeBuffers1(0, 128, 96, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0), masks.as_ptr(), queues.as_ptr()).unwrap();
                let params = DXGI_PRESENT_PARAMETERS::default();
                sc.Present1(0, DXGI_PRESENT(0), &params).unwrap();
                // The overlay opens: its input comes from the window's messages.
                WANTS.store(true, Ordering::Relaxed);
                sc.Present(0, DXGI_PRESENT(0)).unwrap();
                for (msg, wp) in [
                    (WM_KEYDOWN, 0x41usize),
                    (WM_LBUTTONDOWN, 0),
                    (WM_LBUTTONUP, 0),
                    (WM_RBUTTONDOWN, 0),
                    (WM_RBUTTONUP, 0),
                    (WM_MBUTTONDOWN, 0),
                    (WM_MBUTTONUP, 0),
                    (WM_MOUSEWHEEL, 120 << 16),
                    (WM_CHAR, 'x' as usize),
                    (WM_KEYUP, 0x41),
                    (WM_INPUT, 0),
                    (WM_MOUSEMOVE, 0),
                ] {
                    SendMessageW(hwnd, msg, Some(WPARAM(wp)), Some(LPARAM(0)));
                }
                WANTS.store(false, Ordering::Relaxed);
                sc.Present(0, DXGI_PRESENT(0)).unwrap();
                // Another swap chain: the renderer is made again for it.
                // The game submits on the new swap chain's queue.
                // Its first video frame is digital: no sensor target yet.
                let (_hwnd2, device2, queue2, sc2) = window_with_swapchain(64, 64).unwrap();
                submit(&device2, &queue2);
                show(fpv::FPV_VIDEO_FEED_RESOLUTION, fpv::FPV_VIDEO_DIGITAL, 0, 0.0, false);
                let _ = sc2.Present(0, DXGI_PRESENT(0));
                let _ = sc2.Present(0, DXGI_PRESENT(0));
                shared::with(|s| s.fpv_view = false);
                // Done with both before they go.
                renderer().take();
                flush(device, queue);
                flush(&device2, &queue2);
            }
            let mut log = kept;
            log.extend(crate::log::take_lines());
            for want in ["render: hooks installed", "render: ready on swap chain", "render: video feed ready", "render: back buffers released for a resize", "input: overlay display"] {
                assert!(log.iter().any(|l| l.contains(want)), "{want}: {log:#?}");
            }
            assert!(!log.iter().any(|l| l.contains("failed")), "{log:#?}");
        });
    }

    #[test]
    fn the_ui_shaders_compile() {
        assert!(compile("vs_ui", "vs_5_0").is_ok());
        assert!(compile("ps_ui", "ps_5_0").is_ok());
        assert!(compile("ps_osd", "ps_5_0").is_ok());
    }

    #[test]
    fn the_lens_shaders_compile() {
        assert!(compile("vs_fs", "vs_5_0").is_ok());
        let ps = compile("ps_lens", "ps_5_0").unwrap();
        assert!(blob_bytes(&ps).BytecodeLength > 0);
    }

    #[test]
    fn shader_errors_name_the_entry_point() {
        let e = compile_src("float4 broken(", "main", "ps_5_0").err().unwrap();
        assert!(e.starts_with("D3DCompile main:"), "{e}");
        assert!(compile("no_such_entry", "ps_5_0").is_err());
    }

    #[test]
    fn buffers_are_one_row_of_bytes() {
        let d = buffer_desc(4096);
        assert_eq!(d.Dimension, D3D12_RESOURCE_DIMENSION_BUFFER);
        assert_eq!((d.Width, d.Height, d.DepthOrArraySize, d.MipLevels), (4096, 1, 1, 1));
        assert_eq!(d.Layout, D3D12_TEXTURE_LAYOUT_ROW_MAJOR);
    }

    #[test]
    fn textures_are_single_mip_2d() {
        let d = tex_desc(256, 128, DXGI_FORMAT_R8G8B8A8_UNORM);
        assert_eq!(d.Dimension, D3D12_RESOURCE_DIMENSION_TEXTURE2D);
        assert_eq!((d.Width, d.Height, d.MipLevels, d.SampleDesc.Count), (256, 128, 1, 1));
        assert_eq!(d.Format, DXGI_FORMAT_R8G8B8A8_UNORM);
    }

    #[test]
    fn heaps_are_on_the_first_gpu() {
        let h = heap_props(D3D12_HEAP_TYPE_UPLOAD);
        assert_eq!((h.Type, h.CreationNodeMask, h.VisibleNodeMask), (D3D12_HEAP_TYPE_UPLOAD, 1, 1));
    }

    #[test]
    fn present_inside_present_draws_once() {
        assert!(!IN_PRESENT.with(|c| c.get()));
        {
            let outer = PresentGuard::enter();
            assert!(!outer.0, "the outer call draws");
            {
                let inner = PresentGuard::enter();
                assert!(inner.0, "the inner one doesn't");
            }
            assert!(IN_PRESENT.with(|c| c.get()));
        }
        assert!(!IN_PRESENT.with(|c| c.get()));
    }
}
