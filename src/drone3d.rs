//! The drone model and its shadow, drawn over the game's picture.
//!
//! The model is libfpv's own 5" quad (`quad5`, libfpv's docs/models), read
//! at start from `libfpv-models\quad5.obj` and `.mtl` next to the DLL:
//! libfpv's files, shipped with its other files and not built into the mod.
//! INTEGRATION.md "The drone model" prefers a model the game renders
//! itself; Elden Ring needs a FLVER asset and a param row for that, so the
//! mod draws the triangles itself, the fallback the guide names.
//!
//! - The model shows in the chase and line of sight views when a ray from
//!   the camera reaches the drone (there is no depth buffer of the game's
//!   to test against). The props are blades below 1500 rpm, translucent
//!   discs above, gone once broken.
//! - A replay's ghost (F8 > Replay, "Fly with it") is the model once more,
//!   see-through and bluish, in every view.
//! - The shadow is the model flattened onto the ground under the drone
//!   (a straight-down projection on the plane the rays found), drawn in
//!   every view, before the lens, so it shows in the goggles too: the
//!   height cue the guide asks for. A stencil keeps each pixel from being
//!   darkened twice.

use std::ffi::c_void;
use std::path::Path;

use glam::{Mat3, Quat, Vec3};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::PCSTR;

use crate::log;
use crate::render::{blob_bytes, buffer_desc, compile_src, heap_props, tex_desc};
use crate::shared::Scene3d;

/// Props spin as discs from this speed (libfpv's models/README.md).
const SPIN_RPM: f32 = 1500.0;

/// Test switch (`set shadow_debug N`): 0 normal, 1 the shadow without the
/// stencil, 2 the shadow in opaque magenta without the stencil.
#[cfg(feature = "debug-tools")]
pub static SHADOW_DEBUG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

#[repr(C)]
#[derive(Clone, Copy)]
struct Vertex {
    pos: [f32; 3],
    normal: [f32; 3],
    color: [f32; 4],
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Body,
    Still(usize),
    Spin(usize),
}

struct Part {
    kind: Kind,
    start: u32,
    count: u32,
}

/// The model in libfpv's host axes (X right, Y up, Z forward: Elden Ring's
/// left-handed frame), metres, origin at the drone's centre.
pub struct Mesh {
    verts: Vec<Vertex>,
    parts: Vec<Part>,
}

/// Reads `<name>.obj` and its `.mtl` (libfpv's models: one object per
/// part, flat colours, `d` for the translucent prop discs). The files'
/// axes are glTF's (+Z forward, +Y up, +X left, right-handed): X is
/// mirrored into the game's left-handed frame.
pub fn load(dir: &Path, name: &str) -> Result<Mesh, String> {
    let obj = std::fs::read_to_string(dir.join(format!("{name}.obj"))).map_err(crate::log::err(format!("{name}.obj")))?;
    let mtl = std::fs::read_to_string(dir.join(format!("{name}.mtl"))).map_err(crate::log::err(format!("{name}.mtl")))?;
    let mut colors: std::collections::HashMap<String, [f32; 4]> = Default::default();
    let mut cur = String::new();
    for l in mtl.lines() {
        let w: Vec<&str> = l.split_whitespace().collect();
        match w.as_slice() {
            ["newmtl", n] => {
                cur = n.to_string();
                colors.insert(cur.clone(), [0.5, 0.5, 0.5, 1.0]);
            }
            ["Kd", r, g, b] => {
                if let Some(c) = colors.get_mut(&cur) {
                    c[0] = r.parse().unwrap_or(0.5);
                    c[1] = g.parse().unwrap_or(0.5);
                    c[2] = b.parse().unwrap_or(0.5);
                }
            }
            ["d", a] => {
                if let Some(c) = colors.get_mut(&cur) {
                    c[3] = a.parse().unwrap_or(1.0);
                }
            }
            _ => {}
        }
    }
    let mirror = |v: [f32; 3]| [-v[0], v[1], v[2]];
    let mut pos: Vec<[f32; 3]> = Vec::new();
    let mut nrm: Vec<[f32; 3]> = Vec::new();
    let mut verts: Vec<Vertex> = Vec::new();
    let mut parts: Vec<Part> = Vec::new();
    let mut color = [0.5, 0.5, 0.5, 1.0];
    let kind_of = |n: &str| -> Option<Kind> {
        if n == "body" {
            return Some(Kind::Body);
        }
        let i = |s: &str| s.parse::<usize>().ok().filter(|i| *i < 4);
        if let Some(r) = n.strip_prefix("prop_still_") {
            return i(r).map(Kind::Still);
        }
        n.strip_prefix("prop_spin_").and_then(i).map(Kind::Spin)
    };
    let three = |w: &[&str]| -> Option<[f32; 3]> {
        Some([w.first()?.parse().ok()?, w.get(1)?.parse().ok()?, w.get(2)?.parse().ok()?])
    };
    for l in obj.lines() {
        let w: Vec<&str> = l.split_whitespace().collect();
        let Some((tag, rest)) = w.split_first() else { continue };
        match *tag {
            "o" => {
                let n = rest.first().copied().unwrap_or("");
                if let Some(p) = parts.last_mut() {
                    p.count = verts.len() as u32 - p.start;
                }
                match kind_of(n) {
                    Some(kind) => parts.push(Part { kind, start: verts.len() as u32, count: 0 }),
                    None => return Err(format!("{name}.obj: unknown part {n}")),
                }
            }
            "v" => pos.push(mirror(three(rest).ok_or("bad v")?)),
            "vn" => nrm.push(mirror(three(rest).ok_or("bad vn")?)),
            "usemtl" => color = colors.get(rest.first().copied().unwrap_or("")).copied().unwrap_or([0.5, 0.5, 0.5, 1.0]),
            "f" => {
                if parts.is_empty() {
                    return Err(format!("{name}.obj: a face before any object"));
                }
                // v/vt/vn, 1-based; a polygon becomes a fan.
                let idx: Vec<(usize, Option<usize>)> = rest
                    .iter()
                    .filter_map(|c| {
                        let mut it = c.split('/');
                        let v = it.next().and_then(|v| v.parse::<usize>().ok()).and_then(|v| v.checked_sub(1))?;
                        let n = it.nth(1).and_then(|n| n.parse::<usize>().ok()).and_then(|n| n.checked_sub(1));
                        Some((v, n))
                    })
                    .collect();
                for k in 1..idx.len().saturating_sub(1) {
                    let tri = [idx[0], idx[k], idx[k + 1]];
                    let p: Vec<Vec3> = tri.iter().map(|(v, _)| pos.get(*v).map(|a| Vec3::from_array(*a))).collect::<Option<_>>().ok_or("face index")?;
                    let flat = (p[1] - p[0]).cross(p[2] - p[0]).normalize_or_zero();
                    for (j, (_, n)) in tri.iter().enumerate() {
                        let normal = n.and_then(|n| nrm.get(n).copied()).unwrap_or(flat.to_array());
                        verts.push(Vertex { pos: p[j].to_array(), normal, color });
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(p) = parts.last_mut() {
        p.count = verts.len() as u32 - p.start;
    }
    if !parts.iter().any(|p| p.kind == Kind::Body) || verts.is_empty() {
        return Err(format!("{name}.obj: no body"));
    }
    Ok(Mesh { verts, parts })
}

const SHADER: &str = r#"
cbuffer C : register(b0) { float4 vp[4]; float4 m[3]; float4 plane; float4 light; float4 tint; };
struct VIn { float3 pos : POSITION; float3 nrm : NORMAL; float4 col : COLOR0; };
struct VOut { float4 pos : SV_POSITION; float4 col : COLOR0; };

VOut vs_drone(VIn i) {
    float4 p = float4(i.pos, 1.0);
    float3 w = float3(dot(m[0], p), dot(m[1], p), dot(m[2], p));
    VOut o;
    if (light.w > 0.5) {
        // Along the light onto the ground plane (camera-relative), a little
        // above it.
        float h = dot(plane.xyz, w) + plane.w;
        float dn = min(dot(plane.xyz, light.xyz), -0.05);
        w = w - light.xyz * (h / dn) + plane.xyz * 0.03;
        o.col = tint;
    } else {
        float3 n = normalize(float3(dot(m[0].xyz, i.nrm), dot(m[1].xyz, i.nrm), dot(m[2].xyz, i.nrm)));
        float lit = tint.x + tint.y * saturate(dot(n, -light.xyz));
        // tint.z: how see-through, tint.w: how much of the ghost's colour.
        o.col = float4(lerp(i.col.rgb, float3(0.35, 0.75, 1.0), tint.w) * lit, i.col.a * (1.0 - tint.z));
    }
    float4 q = float4(w, 1.0);
    o.pos = float4(dot(vp[0], q), dot(vp[1], q), dot(vp[2], q), dot(vp[3], q));
    return o;
}

float4 ps_drone(VOut i) : SV_Target { return i.col; }
"#;

/// Root constants: vp (16), m (12), plane, light, tint (4 each).
const CONSTS: u32 = 40;
const NEAR: f32 = 0.03;
const FAR: f32 = 4000.0;

pub struct Drone3d {
    root_sig: ID3D12RootSignature,
    pso_shadow: ID3D12PipelineState,
    pso_model: ID3D12PipelineState,
    pso_blur: ID3D12PipelineState,
    pso_ghost: ID3D12PipelineState,
    /// `shadow_debug`'s shadow (debug-tools).
    #[cfg(feature = "debug-tools")]
    pso_plain: ID3D12PipelineState,
    vb: ID3D12Resource,
    vb_size: u32,
    parts: Vec<Part>,
    dsv_heap: ID3D12DescriptorHeap,
    depth: Option<(ID3D12Resource, u32, u32)>,
}

impl Drone3d {
    /// # Safety
    /// On the thread that draws, with the device it draws on.
    pub unsafe fn new(device: &ID3D12Device, rt_format: DXGI_FORMAT, mesh: Mesh) -> Result<Self, String> {
        unsafe {
            let params = [D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: CONSTS },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_VERTEX,
            }];
            let rs_desc = D3D12_ROOT_SIGNATURE_DESC {
                NumParameters: params.len() as u32,
                pParameters: params.as_ptr(),
                NumStaticSamplers: 0,
                pStaticSamplers: std::ptr::null(),
                Flags: D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT,
            };
            let mut blob: Option<ID3DBlob> = None;
            let mut err: Option<ID3DBlob> = None;
            D3D12SerializeRootSignature(&rs_desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, Some(&mut err))
                .map_err(crate::log::err("drone root signature"))?;
            let blob = blob.ok_or("no root signature blob")?;
            let root_sig: ID3D12RootSignature = device
                .CreateRootSignature(0, std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize()))
                .map_err(crate::log::err("drone CreateRootSignature"))?;
            let vs = compile_src(SHADER, "vs_drone", "vs_5_0")?;
            let ps = compile_src(SHADER, "ps_drone", "ps_5_0")?;
            let layout = [
                D3D12_INPUT_ELEMENT_DESC {
                    SemanticName: PCSTR(c"POSITION".as_ptr() as *const u8),
                    Format: DXGI_FORMAT_R32G32B32_FLOAT,
                    AlignedByteOffset: 0,
                    InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
                    ..Default::default()
                },
                D3D12_INPUT_ELEMENT_DESC {
                    SemanticName: PCSTR(c"NORMAL".as_ptr() as *const u8),
                    Format: DXGI_FORMAT_R32G32B32_FLOAT,
                    AlignedByteOffset: 12,
                    InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
                    ..Default::default()
                },
                D3D12_INPUT_ELEMENT_DESC {
                    SemanticName: PCSTR(c"COLOR".as_ptr() as *const u8),
                    Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                    AlignedByteOffset: 24,
                    InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
                    ..Default::default()
                },
            ];
            // 0 shadow (stencil once per pixel, no depth), 1 model (depth),
            // 2 the props' discs (depth test, blended, no depth writes),
            // 3 blended with no depth and no stencil (shadow_debug),
            // 4 the ghost (blended, with depth writes: its near side only).
            let make = |mode: u32| -> Result<ID3D12PipelineState, String> {
                let mut pso = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root_sig),
                    VS: blob_bytes(&vs),
                    PS: blob_bytes(&ps),
                    SampleMask: u32::MAX,
                    PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                    NumRenderTargets: 1,
                    DSVFormat: DXGI_FORMAT_D24_UNORM_S8_UINT,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    InputLayout: D3D12_INPUT_LAYOUT_DESC { pInputElementDescs: layout.as_ptr(), NumElements: layout.len() as u32 },
                    ..Default::default()
                };
                pso.RTVFormats[0] = rt_format;
                pso.RasterizerState = D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    DepthClipEnable: true.into(),
                    ..Default::default()
                };
                let ds = &mut pso.DepthStencilState;
                ds.DepthWriteMask = if mode == 1 || mode == 4 { D3D12_DEPTH_WRITE_MASK_ALL } else { D3D12_DEPTH_WRITE_MASK_ZERO };
                ds.DepthFunc = D3D12_COMPARISON_FUNC_LESS;
                ds.DepthEnable = matches!(mode, 1 | 2 | 4).into();
                ds.StencilEnable = (mode == 0).into();
                ds.StencilReadMask = 0xFF;
                ds.StencilWriteMask = 0xFF;
                let face = D3D12_DEPTH_STENCILOP_DESC {
                    StencilFailOp: D3D12_STENCIL_OP_KEEP,
                    StencilDepthFailOp: D3D12_STENCIL_OP_KEEP,
                    StencilPassOp: D3D12_STENCIL_OP_INCR_SAT,
                    StencilFunc: D3D12_COMPARISON_FUNC_EQUAL,
                };
                ds.FrontFace = face;
                ds.BackFace = face;
                let rt = &mut pso.BlendState.RenderTarget[0];
                rt.BlendEnable = (mode != 1).into();
                rt.SrcBlend = D3D12_BLEND_SRC_ALPHA;
                rt.DestBlend = D3D12_BLEND_INV_SRC_ALPHA;
                rt.BlendOp = D3D12_BLEND_OP_ADD;
                rt.SrcBlendAlpha = D3D12_BLEND_ZERO;
                rt.DestBlendAlpha = D3D12_BLEND_ONE;
                rt.BlendOpAlpha = D3D12_BLEND_OP_ADD;
                rt.LogicOp = D3D12_LOGIC_OP_NOOP;
                rt.RenderTargetWriteMask = (D3D12_COLOR_WRITE_ENABLE_RED.0 | D3D12_COLOR_WRITE_ENABLE_GREEN.0 | D3D12_COLOR_WRITE_ENABLE_BLUE.0) as u8;
                device.CreateGraphicsPipelineState(&pso).map_err(crate::log::err(format!("drone pipeline {mode}")))
            };
            let pso_shadow = make(0)?;
            let pso_model = make(1)?;
            let pso_blur = make(2)?;
            let pso_ghost = make(4)?;
            #[cfg(feature = "debug-tools")]
            let pso_plain = make(3)?;

            // The mesh, once, in an upload heap (small and never changes).
            let bytes = std::mem::size_of_val(mesh.verts.as_slice());
            let mut vb: Option<ID3D12Resource> = None;
            device
                .CreateCommittedResource(
                    &heap_props(D3D12_HEAP_TYPE_UPLOAD),
                    D3D12_HEAP_FLAG_NONE,
                    &buffer_desc(bytes as u64),
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    None,
                    &mut vb,
                )
                .map_err(crate::log::err("drone vertex buffer"))?;
            let vb = vb.ok_or("no drone vertex buffer")?;
            let mut p: *mut c_void = std::ptr::null_mut();
            vb.Map(0, None, Some(&mut p)).map_err(crate::log::err("drone vertex Map"))?;
            std::ptr::copy_nonoverlapping(mesh.verts.as_ptr() as *const u8, p as *mut u8, bytes);
            vb.Unmap(0, None);

            let dsv_heap: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_DSV, NumDescriptors: 1, ..Default::default() })
                .map_err(crate::log::err("DSV heap"))?;
            log!(
                "drone model: {} triangles in {} parts",
                mesh.verts.len() / 3,
                mesh.parts.len()
            );
            Ok(Self {
                root_sig,
                pso_shadow,
                pso_model,
                pso_blur,
                pso_ghost,
                #[cfg(feature = "debug-tools")]
                pso_plain,
                vb,
                vb_size: bytes as u32,
                parts: mesh.parts,
                dsv_heap,
                depth: None,
            })
        }
    }

    /// The depth-stencil buffer at the back buffer's size. The caller waits
    /// for the GPU before a size change frees the old one.
    pub fn needs_resize(&self, w: u32, h: u32) -> bool {
        self.depth.as_ref().is_some_and(|(_, dw, dh)| (*dw, *dh) != (w, h))
    }

    unsafe fn ensure_depth(&mut self, device: &ID3D12Device, w: u32, h: u32) -> Result<(), String> {
        if self.depth.as_ref().is_some_and(|(_, dw, dh)| (*dw, *dh) == (w, h)) {
            return Ok(());
        }
        self.depth = None;
        unsafe {
            let mut desc = tex_desc(w, h, DXGI_FORMAT_D24_UNORM_S8_UINT);
            desc.Flags = D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL | D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE;
            let clear = D3D12_CLEAR_VALUE {
                Format: DXGI_FORMAT_D24_UNORM_S8_UINT,
                Anonymous: D3D12_CLEAR_VALUE_0 { DepthStencil: D3D12_DEPTH_STENCIL_VALUE { Depth: 1.0, Stencil: 0 } },
            };
            let mut res: Option<ID3D12Resource> = None;
            device
                .CreateCommittedResource(
                    &heap_props(D3D12_HEAP_TYPE_DEFAULT),
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_DEPTH_WRITE,
                    Some(&clear),
                    &mut res,
                )
                .map_err(crate::log::err("depth buffer"))?;
            let res = res.ok_or("no depth buffer")?;
            device.CreateDepthStencilView(&res, None, self.dsv_heap.GetCPUDescriptorHandleForHeapStart());
            self.depth = Some((res, w, h));
        }
        Ok(())
    }

    /// Draws the shadow (if `s.shadow`), the drone (if `s.model`) and the
    /// ghost (`s.ghost`) onto
    /// the render target `rtv` (already in the render target state). The
    /// renderer calls it only with one of them to draw.
    ///
    /// # Safety
    /// `cmd` is open, and `rtv` lives until the GPU has run it.
    pub unsafe fn draw(
        &mut self,
        device: &ID3D12Device,
        cmd: &ID3D12GraphicsCommandList,
        rtv: D3D12_CPU_DESCRIPTOR_HANDLE,
        w: u32,
        h: u32,
        s: &Scene3d,
    ) -> Result<(), String> {
        unsafe {
            self.ensure_depth(device, w, h)?;
            let dsv = self.dsv_heap.GetCPUDescriptorHandleForHeapStart();
            cmd.ClearDepthStencilView(dsv, D3D12_CLEAR_FLAG_DEPTH | D3D12_CLEAR_FLAG_STENCIL, 1.0, 0, None);
            cmd.OMSetRenderTargets(1, Some(&rtv), false, Some(&dsv));
            cmd.RSSetViewports(&[D3D12_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: w as f32, Height: h as f32, MinDepth: 0.0, MaxDepth: 1.0 }]);
            cmd.RSSetScissorRects(&[windows::Win32::Foundation::RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 }]);
            cmd.SetGraphicsRootSignature(&self.root_sig);
            cmd.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            cmd.IASetVertexBuffers(
                0,
                Some(&[D3D12_VERTEX_BUFFER_VIEW {
                    BufferLocation: self.vb.GetGPUVirtualAddress(),
                    SizeInBytes: self.vb_size,
                    StrideInBytes: std::mem::size_of::<Vertex>() as u32,
                }]),
            );
            cmd.OMSetStencilRef(0);

            let aspect = w as f32 / h.max(1) as f32;
            let mut c = constants(s, aspect);
            let show = |s: &Scene3d, k: Kind| match k {
                Kind::Body => true,
                Kind::Still(i) => s.prop_damage[i] < 1.0 && s.rpm[i] < SPIN_RPM,
                Kind::Spin(i) => s.prop_damage[i] < 1.0 && s.rpm[i] >= SPIN_RPM,
            };
            let set = |c: &[f32; CONSTS as usize]| cmd.SetGraphicsRoot32BitConstants(0, CONSTS, c.as_ptr() as *const c_void, 0);
            if s.shadow > 0.0 {
                // Straight down onto the ground's plane.
                let (tint, pso) = ([0.0, 0.0, 0.0, s.shadow], &self.pso_shadow);
                #[cfg(feature = "debug-tools")]
                let (tint, pso) = match SHADOW_DEBUG.load(std::sync::atomic::Ordering::Relaxed) {
                    0 => (tint, pso),
                    2 => ([1.0, 0.0, 1.0, 1.0], &self.pso_plain),
                    _ => (tint, &self.pso_plain),
                };
                c[32..36].copy_from_slice(&[0.0, -1.0, 0.0, 1.0]);
                c[36..40].copy_from_slice(&tint);
                set(&c);
                cmd.SetPipelineState(pso);
                for p in self.parts.iter().filter(|p| show(s, p.kind)) {
                    cmd.DrawInstanced(p.count, 1, p.start, 0);
                }
            }
            let model = |s: &Scene3d, tint: [f32; 4], pso: &ID3D12PipelineState| {
                let mut c = constants(s, aspect);
                // Light from above, a little from the side; ambient + diffuse.
                let l = Vec3::new(0.35, -1.0, 0.25).normalize();
                c[32..36].copy_from_slice(&[l.x, l.y, l.z, 0.0]);
                c[36..40].copy_from_slice(&tint);
                set(&c);
                cmd.SetPipelineState(pso);
                for p in self.parts.iter().filter(|p| show(s, p.kind) && !matches!(p.kind, Kind::Spin(_))) {
                    cmd.DrawInstanced(p.count, 1, p.start, 0);
                }
                cmd.SetPipelineState(&self.pso_blur);
                for p in self.parts.iter().filter(|p| show(s, p.kind) && matches!(p.kind, Kind::Spin(_))) {
                    cmd.DrawInstanced(p.count, 1, p.start, 0);
                }
            };
            if s.model {
                model(s, [0.45, 0.75, 0.0, 0.0], &self.pso_model);
            }
            if let Some(g) = &s.ghost {
                let there = Scene3d { pos: g.pos, rot: g.rot, rpm: g.rpm, prop_damage: g.prop_damage, ..*s };
                model(&there, [0.6, 0.6, 0.5, 0.7], &self.pso_ghost);
            }
        }
        Ok(())
    }
}

/// The root constants for a frame: the camera's view-projection on
/// camera-relative positions, the drone's model matrix, the ground plane.
#[rustfmt::skip]
fn constants(s: &Scene3d, aspect: f32) -> [f32; CONSTS as usize] {
    let (r, u, f) = (Vec3::from_array(s.right), Vec3::from_array(s.up), Vec3::from_array(s.forward));
    let ty = (s.fov_y * 0.5).tan().max(1e-3);
    let (sx, sy) = (1.0 / (ty * aspect), 1.0 / ty);
    let a = FAR / (FAR - NEAR);
    let b = -NEAR * FAR / (FAR - NEAR);
    let cam = Vec3::from_array(s.cam_pos);
    let rot = Mat3::from_quat(Quat::from_array(s.rot).normalize());
    let t = Vec3::from_array(s.pos) - cam;
    let (x, y, z) = (rot.x_axis, rot.y_axis, rot.z_axis);
    let n = Vec3::from_array(s.normal).normalize_or(Vec3::Y);
    let g = Vec3::from_array(s.ground) - cam;
    [
        // vp rows
        r.x * sx, r.y * sx, r.z * sx, 0.0,
        u.x * sy, u.y * sy, u.z * sy, 0.0,
        f.x * a, f.y * a, f.z * a, b,
        f.x, f.y, f.z, 0.0,
        // model rows: local -> camera-relative
        x.x, y.x, z.x, t.x,
        x.y, y.y, z.y, t.y,
        x.z, y.z, z.z, t.z,
        // ground plane: dot(n, w) + d = 0
        n.x, n.y, n.z, -n.dot(g),
        // light, tint: set per pass
        0.0, -1.0, 0.0, 0.0,
        0.0, 0.0, 0.0, 0.0,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    const MTL: &str = "newmtl frame\nKd 0.1 0.2 0.3\nnewmtl disc\nKd 1 1 1\nd 0.4\n";

    /// Writes `name.obj` and `name.mtl` into a fresh folder for one test.
    fn files(test: &str, obj: &str) -> std::path::PathBuf {
        let dir = crate::testing::temp_dir(&format!("model-{test}"));
        std::fs::write(dir.join("quad.obj"), obj).unwrap();
        std::fs::write(dir.join("quad.mtl"), MTL).unwrap();
        dir
    }

    const OBJ: &str = "mtllib quad.mtl\no body\nusemtl frame\nv 1 0 0\nv 0 0 1\nv 0 1 0\nv 1 1 1\nf 1 2 3 4\no prop_spin_2\nusemtl disc\nf 1 2 3\n";

    #[test]
    fn parts_and_triangles_load() {
        let m = load(&files("parts", OBJ), "quad").unwrap();
        assert_eq!(m.parts.len(), 2);
        assert_eq!((m.parts[0].kind, m.parts[0].start, m.parts[0].count), (Kind::Body, 0, 6));
        assert_eq!((m.parts[1].kind, m.parts[1].start, m.parts[1].count), (Kind::Spin(2), 6, 3));
        assert_eq!(m.verts.len(), 9);
    }

    #[test]
    fn x_is_mirrored_into_the_games_frame() {
        let m = load(&files("mirror", OBJ), "quad").unwrap();
        assert_eq!(m.verts[0].pos, [-1.0, 0.0, 0.0]);
    }

    #[test]
    fn colours_and_translucency_come_from_the_mtl() {
        let m = load(&files("colours", OBJ), "quad").unwrap();
        assert_eq!(m.verts[0].color, [0.1, 0.2, 0.3, 1.0]);
        assert_eq!(m.verts[6].color, [1.0, 1.0, 1.0, 0.4]);
    }

    #[test]
    fn faces_with_normals_use_them() {
        let obj = "mtllib quad.mtl\no body\nusemtl frame\nv 1 0 0\nv 0 0 1\nv 0 1 0\nvn 0 1 0\nf 1//1 2//1 3//x\n";
        let m = load(&files("vn", obj), "quad").unwrap();
        assert_eq!(m.verts[0].normal, [0.0, 1.0, 0.0]);
        assert_ne!(m.verts[2].normal, [0.0, 1.0, 0.0], "a normal that doesn't read: the flat one");
    }

    #[test]
    fn faces_without_normals_get_a_flat_one() {
        let m = load(&files("normals", OBJ), "quad").unwrap();
        let n = Vec3::from_array(m.verts[0].normal);
        assert!((n.length() - 1.0).abs() < 1e-4);
    }

    #[test]
    fn colours_before_any_material_and_unread_values_are_greys() {
        let dir = files("mtl-odd", OBJ);
        std::fs::write(dir.join("quad.mtl"), "Kd 1 0 0\nd 0.1\nnewmtl frame\nKd x 0.2 y\nd z\nnewmtl disc\n").unwrap();
        let m = load(&dir, "quad").unwrap();
        assert_eq!(m.verts[0].color, [0.5, 0.2, 0.5, 1.0]);
        assert_eq!(m.verts[6].color, [0.5, 0.5, 0.5, 1.0]);
        // No object at all: no body.
        assert!(load(&files("empty", "v 0 0 0\n"), "quad").err().unwrap().contains("no body"));
    }

    #[test]
    fn bad_models_are_refused() {
        assert!(load(&files("unknown", "o wing\nv 0 0 0\n"), "quad").err().unwrap().contains("unknown part wing"));
        assert!(load(&files("early", "v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n"), "quad").err().unwrap().contains("before any object"));
        assert!(load(&files("nobody", "o prop_still_0\nv 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n"), "quad").err().unwrap().contains("no body"));
        assert!(load(&std::env::temp_dir().join("elden-ring-fpv-no-model"), "quad").is_err());
        let no_mtl = files("no-mtl", OBJ);
        std::fs::remove_file(no_mtl.join("quad.mtl")).unwrap();
        assert!(load(&no_mtl, "quad").err().unwrap().starts_with("quad.mtl: "));
        // Fewer than three numbers, or none, in a corner or a normal.
        for line in ["", " 1", " 1 2", " x 0 0", " 0 y 0", " 0 0 z"] {
            assert_eq!(load(&files("bad-v", &format!("o body\nv{line}\n")), "quad").err().unwrap(), "bad v");
            assert_eq!(load(&files("bad-vn", &format!("o body\nvn{line}\n")), "quad").err().unwrap(), "bad vn");
        }
        // A face with a corner that isn't there.
        let three = "o body\nv 0 0 0\nv 1 0 0\nv 0 1 0\n";
        assert_eq!(load(&files("face-index", &format!("{three}f 1 2 9\n")), "quad").err().unwrap(), "face index");
    }

    #[test]
    fn a_corner_that_doesnt_read_is_left_out_of_its_face() {
        // By name, before the first (they count from 1), and no number.
        let obj = "o body\nv 0 0 0\nv 1 0 0\nv 0 1 0\nv 1 1 0\nf 1 a 2 0 3 /1\nf a 1 2\n";
        let m = load(&files("odd-corners", obj), "quad").unwrap();
        assert_eq!(m.verts.len(), 3, "a triangle, and no face of two corners");
        assert_eq!(m.verts.iter().map(|v| v.pos).collect::<Vec<_>>(), [[0.0, 0.0, 0.0], [-1.0, 0.0, 0.0], [0.0, 1.0, 0.0]]);
    }

    #[test]
    fn the_drone_sits_where_the_scene_puts_it() {
        let s = Scene3d {
            cam_pos: [10.0, 0.0, 0.0],
            right: [1.0, 0.0, 0.0],
            up: [0.0, 1.0, 0.0],
            forward: [0.0, 0.0, 1.0],
            fov_y: 90f32.to_radians(),
            pos: [10.0, 1.0, 5.0],
            rot: [0.0, 0.0, 0.0, 1.0],
            normal: [0.0, 1.0, 0.0],
            ground: [10.0, -1.0, 5.0],
            ..Default::default()
        };
        let c = constants(&s, 2.0);
        // model rows: identity rotation, camera-relative translation
        assert_eq!([c[19], c[23], c[27]], [0.0, 1.0, 5.0]);
        assert_eq!([c[16], c[21], c[26]], [1.0, 1.0, 1.0]);
        // 90° vertical FOV: y scale 1, x scale 1/aspect
        assert!((c[5] - 1.0).abs() < 1e-5 && (c[0] - 0.5).abs() < 1e-5);
        // the ground plane: y = -1 below the camera
        assert_eq!([c[28], c[29], c[30], c[31]], [0.0, 1.0, 0.0, 1.0]);
    }
}
