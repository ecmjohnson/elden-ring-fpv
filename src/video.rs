//! libfpv's video feed on Direct3D 12: the goggles' picture from
//! `frame.video_feed` (analog noise, sparkles, tearing and rolling, colour
//! loss; digital breakup and freezes; the camera's resolution and aspect with
//! black bars; the analog OSD written into the signal).
//!
//! A port of libfpv's `docs/renderers/fpv_video_d3d9.h` (itself the
//! HLSL translation of `fpv_video_gl3.h`): the shaders are that HLSL moved to
//! shader model 5, with the same GL conventions (picture coordinates 0..1, y
//! up; y flipped only where a texture is read at picture coordinates). The
//! signal is drawn into ping-pong textures only when a new field (analog) or
//! frame (digital) arrives, then scaled into the screen every frame.
//!
//! As of libfpv 1.9.1 an analog field with the resolution effect is drawn at
//! `UP` (2) pixels a sample and a field line each way (1440 x 480 NTSC),
//! the camera's sensor at twice its pixels (1920 x 960), and the link's
//! noise in a pass of its own at the signal's samples (MODE 4), read by the
//! field a sample at a time (libfpv's docs/DECISIONS.md, "Twice the
//! raster").
//!
//! Without the effects (`video_feed.flags == 0`) render.rs draws the plain
//! lens pass instead.

use std::ffi::c_void;
use std::mem::ManuallyDrop;

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::PCSTR;

use crate::fpv::{self, Api, fpv_frame};

const COMMON: &str = r#"
cbuffer V : register(b0) { float4 c0, c1, c2, c3, c4, c5, c6, c7, c8; };
#define raster c0.xy
#define noise c0.z
#define res c0.w
#define osdIn c1.x
#define picAspect c1.y
#define sceneAspect c1.z
#define zoom c1.w
#define kk c2.xy
#define lumaCycles c2.z
#define chromaCycles c2.w
#define subcarrier c3.x
#define sharpen c3.y
#define parity c3.z
#define roll c3.w
#define seed c4.x
#define activeLines c4.y
#define totalLines c4.z
#define blocks c4.w
#define interf c5
#define digital c6.xy
#define softness c6.z
#define osdLines c6.w
#define upset c7
#define direct c8.x
#define osdAspect c8.y
#define samples c8.z
Texture2D scene : register(t0);
Texture2D osd : register(t1);
Texture2D lines : register(t2);
Texture2D history : register(t3);
Texture2D noiseTex : register(t4);
SamplerState sLin : register(s0);

float4 vs_fs(uint id : SV_VertexID) : SV_Position {
    float2 p = float2((id << 1) & 2, id & 2);
    return float4(p * 2.0 - 1.0, 0.0, 1.0);
}
"#;

const SIGNAL: &str = r#"
static const float PI = 3.14159265;
float h13(float3 p) { p = frac(p * 0.1031); p += dot(p, p.zyx + 31.32); return frac((p.x + p.y) * p.z); }
float gn(float3 p) { return (h13(p) + h13(p + float3(17.1, 3.7, 9.3)) - 1.0) * 2.45; }
float glmod(float x, float y) { return x - y * floor(x / y); }
float4 S(Texture2D t, float2 p) { return t.SampleLevel(sLin, float2(p.x, 1.0 - p.y), 0.0); }
float2 sceneUv(float2 p) {
  float2 scale = float2(picAspect, 1.0) / (0.5 * sqrt(picAspect * picAspect + 1.0));
  float2 c = (p - 0.5) * scale; float r2 = dot(c, c);
  float2 d = c * (1.0 + kk.x * r2 + kk.y * r2 * r2) / zoom / scale;
  float s = picAspect / sceneAspect;
  if (s <= 1.0) d.x *= s; else d.y /= s;
  return d + 0.5;
}
float3 tap(float2 p) {
  [branch] if (direct > 0.5) return S(scene, p).rgb;
  float2 s = sceneUv(p);
  float3 c = S(scene, s).rgb;
  return (s.x < 0.0 || s.x > 1.0 || s.y < 0.0 || s.y > 1.0) ? float3(0.0, 0.0, 0.0) : c;
}
float4 osdTexel(float i, float ln) {
  return (i < 0.0 || i >= 360.0 || ln < 0.0 || ln >= osdLines) ? float4(0.0, 0.0, 0.0, 0.0)
                                 : osd.Load(int3(int(i), int(ln), 0));
}
float4 osdChip(float x, float fieldLine) {
  if (res < 0.5) x = (x - 0.5) * picAspect / osdAspect + 0.5;
  if (osdIn < 0.5) return float4(0.0, 0.0, 0.0, 0.0);
  float2 G = float2(1.0, 1.0); float left = 9.0, top = activeLines < 288.0 ? -4.0 : activeLines - osdLines;
  if (osdLines > activeLines) {
    G = float2(0.95, 0.95 * activeLines / osdLines); left = 360.0 * (1.0 - G.x); top = activeLines - osdLines * G.y;
  }
  float gx = (x * 720.0 - left) / (2.0 * G.x) - 0.5;
  float gy = (2.0 * fieldLine + parity + 0.5 - top) / (2.0 * G.y) - 0.5;
  float ix = floor(gx), iy = floor(gy);
  float2 f = saturate((float2(gx - ix, gy - iy) - 0.5) * (2.0 * G) + 0.5);
  return lerp(lerp(osdTexel(ix, iy), osdTexel(ix + 1.0, iy), f.x),
              lerp(osdTexel(ix, iy + 1.0), osdTexel(ix + 1.0, iy + 1.0), f.x), f.y);
}
float luma(float3 c) { return dot(c, float3(0.299, 0.587, 0.114)); }
float3 toYiq(float3 c) {
  return float3(luma(c), dot(c, float3(0.596, -0.274, -0.322)), dot(c, float3(0.211, -0.523, 0.312)));
}
float3 toRgb(float3 y) {
  return float3(dot(y, float3(1.0, 0.956, 0.621)), dot(y, float3(1.0, -0.272, -0.647)), dot(y, float3(1.0, -1.106, 1.703)));
}

#if MODE == 1
float3 analog(float2 uv) {
  float2 px = floor(uv * raster);
  // With the resolution effect the raster has up x up pixels a signal sample and field
  // line: the camera's picture is drawn at its pixels, the signal's own parts (the OSD
  // chip, the noise, the tears) at the signal's samples and lines, a block of pixels each.
  float up = res > 0.5 ? floor(raster.y / activeLines + 0.5) : 1.0;
  float fromTop = raster.y - 1.0 - px.y;
  float lineF = res > 0.5 ? floor(fromTop / up) : (1.0 - uv.y) * activeLines;
  float sub = res > 0.5 ? fromTop - lineF * up : 0.0;
  float rolled = glmod(lineF + roll * totalLines, totalLines);
  float ln = floor(rolled);
  float4 t0 = float4(0.0, 0.0, 1.0, 1.0), t1 = float4(0.5, 0.5, 0.5, 0.5);
  if (noise > 0.5) {
    t0 = lines.Load(int3(0, int(ln), 0));
    t1 = lines.Load(int3(1, int(ln), 0));
  }
  float shift = noise > 0.5 ? (floor(t1.r * 255.0 + 0.5) * 256.0 + floor(t1.g * 255.0 + 0.5)) / 65535.0 * 0.5 - 0.25 : 0.0;
  bool blank = rolled >= activeLines;
  // a field line's rows read across the sensor's two frame lines it integrates
  float yTop = res > 0.5 ? (2.0 * ln + parity + 2.0 * (sub + 0.5) / up) / (2.0 * activeLines) : rolled / activeLines;
  // x: the picture's own pixel; xn: the signal's sample, for the OSD chip and the noise
  float x = (res > 0.5 ? (px.x + 0.5) / raster.x : uv.x) + shift;
  float xn = (res > 0.5 ? (floor(px.x / up) + 0.5) * up / raster.x : uv.x) + shift;
  float wrap = xn > 1.0 ? -1.035 : (xn < 0.0 ? 1.035 : 0.0);
  x += wrap; xn += wrap;
  bool porch = wrap != 0.0 && (xn < 0.0 || xn > 1.0);
  float2 p = float2(x, 1.0 - yTop);
  float3 yiq;
  float ph = 2.0 * PI * (x * subcarrier + 0.5 * ln + 0.5 * parity);
  float2 carrier = float2(cos(ph), sin(ph));
  [branch] if (res > 0.5) {
    float sl = 0.25 / lumaCycles, sc = 0.35 / chromaCycles;
    float Y = 0.0, Yring = 0.0, wsum = 0.0; float3 wide = float3(0.0, 0.0, 0.0); float wcs = 0.0;
    [loop] for (int i = -3; i <= 3; i++) {
      float fi = float(i); float w = exp(-0.5 * (fi * 0.75) * (fi * 0.75));
      float2 q = p + float2(fi * 0.75 * sl, 0.0);
      float y = luma(tap(q));
      Y += w * y; wsum += w; if (abs(fi) >= 2.0) Yring += y * 0.25;
      wide += w * tap(p + float2(fi * 0.75 * sc + 0.3 * sc, 0.0)); wcs += w;
    }
    Y /= wsum; wide /= wcs;
    Y += 0.6 * sharpen * (Y - Yring);
    Y = lerp(Y, dot(wide, float3(0.299, 0.587, 0.114)), 0.2);
    yiq = float3(Y, toYiq(wide).yz);
    float hp = 0.5 / subcarrier;
    float yc = luma(tap(p));
    float yhf = yc - 0.5 * (luma(tap(p + float2(hp, 0.0))) + luma(tap(p - float2(hp, 0.0))));
    yiq.yz += 0.45 * yhf * carrier;
  } else {
    yiq = toYiq(tap(p));
  }
  float osdA = 0.0;
  [branch] if (osdIn > 0.5 && !blank) {
    float s1 = 1.0 / 720.0;
    float4 oc = osdChip(xn, ln), ol = osdChip(xn - s1, ln), orr = osdChip(xn + s1, ln);
    float4 ol2 = osdChip(xn - 2.0 * s1, ln), or2 = osdChip(xn + 2.0 * s1, ln);
    float a = 0.7 * oc.a + 0.15 * (ol.a + orr.a);
    float oy = 1.1 * (0.7 * oc.r + 0.15 * (ol.r + orr.r));
    float y0 = yiq.x;
    yiq.x = yiq.x * (1.0 - a) + oy;
    yiq.yz *= 1.0 - a;
    osdA = a;
    float2 cx = float2(0.0, 0.0); float cw = 1.0;
    [branch] if (oc.a + ol.a + orr.a + ol2.a + or2.a > 0.0) { cw = 0.0; [loop] for (int j = -4; j <= 4; j++) {
      float fk = float(j), xs = xn + fk * s1;
      float4 o = osdChip(xs, ln);
      float w = exp(-0.08 * fk * fk), phk = 2.0 * PI * (xs * subcarrier + 0.5 * parity);
      cx += w * (o.r + (1.0 - o.a) * y0) * float2(cos(phk), sin(phk)); cw += w;
    } }
    yiq.yz += 0.35 * cx / cw;
  }
  if (porch) yiq = float3(0.0, 0.0, 0.0);
  [branch] if (noise > 0.5) {
    float grain = t0.r * 0.5, density = t0.g * t0.g * t0.g, chroma = t0.b, pic = t0.a;
    float hue = (t1.a - 0.5) * 2.0 * PI + 2.0 * PI * upset.w * xn;
    // the link's noise at this sample of the line (MODE 4, drawn before the field):
    // grain, colour speckle, snow, and the FM click over the sample
    float si = res > 0.5 ? floor(px.x / up) : min(floor(uv.x * samples), samples - 1.0);
    float4 nA = noiseTex.Load(int3(int(si), int(ln), 0));
    float4 nB = noiseTex.Load(int3(int(si + samples), int(ln), 0));
    float g = (nA.r - 0.5) * 4.9, snow = nA.a * 3.0 - 1.0;
    float2 gcol = (nA.gb - 0.5) * 4.9;
    if (blank) { yiq = float3(0.01, 0.0, 0.0); chroma = 0.0; }
    yiq.x = lerp(snow, yiq.x, pic);
    yiq.yz *= pic;
    float cs = cos(hue), sn = sin(hue);
    yiq.yz = float2(cs * yiq.y - sn * yiq.z, sn * yiq.y + cs * yiq.z) * chroma * (1.0 + upset.x);
    yiq.yz += upset.yz * saturate(yiq.x) * chroma;
    yiq.x += grain * g;
    yiq.yz += grain * 1.0 * gcol * chroma;
    [branch] if (osdA > 0.0) {
      float wc = xn * 90.0; float wi = floor(wc), wf = wc - wi; float3 wd = float3(0.0, floor(ln * 0.25), seed);
      float2 wash = lerp(float2(gn(wd + float3(wi, 23.0, 0.0)), gn(wd + float3(wi, 41.0, 0.0))),
                         float2(gn(wd + float3(wi + 1.0, 23.0, 0.0)), gn(wd + float3(wi + 1.0, 41.0, 0.0))), wf);
      yiq.yz += osdA * saturate(yiq.x) * (grain * 3.0 * wash + grain * 2.0 * gcol) * chroma;
    }
    [branch] if (density > 0.0 && nB.r < 0.999) {
      float lum = saturate(yiq.x);
      float dens = density * (0.15 + 1.7 * lum * lum) * smoothstep(0.004, 0.04, density);
      if (nB.r < dens) {
        float pol = nB.a < 0.25 ? (lum < 0.4 ? 1.0 : -1.0) : (nB.a > 0.75 ? 1.0 : -1.0);
        float hueK = 2.0 * PI * nB.g, sat = nB.b;
        yiq.x += pol * (1.0 - 0.6 * sat) * 0.9;
        yiq.yz += float2(cos(hueK), sin(hueK)) * sat * 0.6 * max(chroma, 0.2);
      }
    }
    yiq.x += interf.x * sin(2.0 * PI * (xn * interf.y + ln * interf.z + interf.w));
    yiq.x += t1.b - 0.5;
  }
  return saturate(toRgb(yiq));
}
#endif

#if MODE == 2
float3 boxTap(float2 p, float2 size) {
  float2 o = 0.25 * size;
  return 0.25 * (tap(p + float2(-o.x, -o.y)) + tap(p + float2(o.x, -o.y)) + tap(p + float2(-o.x, o.y)) + tap(p + float2(o.x, o.y)));
}
float3 digitalPix(float2 uv) {
  float2 p = uv;
  float3 c = res > 0.5 ? boxTap(p, 1.0 / raster) : tap(p);
  float2 bsize = 16.0 / digital;
  float2 b = floor(p / bsize);
  [branch] if (softness > 0.0) {
    float2 bc = (b + 0.5) * bsize;
    float3 dc = boxTap(bc, bsize);
    float3 mid = boxTap(p, bsize * 0.5);
    c = lerp(c, lerp(mid, dc, 0.35 * softness), softness);
  }
  [branch] if (noise > 0.5 && blocks > 0.0) {
    float3 q = float3(b, seed);
    float runStart = floor(b.x / 6.0);
    float run = h13(float3(runStart, b.y, seed + 3.1));
    float runLen = 1.0 + floor(h13(float3(runStart, b.y, seed + 9.7)) * 6.0);
    bool inRun = run < blocks * 0.7 && b.x - runStart * 6.0 < runLen;
    [branch] if (inRun || h13(q) < blocks * 0.3) {
      float kind = h13(q + 5.5);
      [branch] if (kind < 0.6) {
        float2 mv = (float2(h13(q + 1.1), h13(q + 2.2)) - 0.5) * bsize * 3.0;
        c = S(history, p + mv).rgb;
      } else if (kind < 0.9) {
        float3 dc = boxTap((b + 0.5) * bsize, bsize);
        float3 y = toYiq(dc);
        y.yz += (float2(h13(float3(runStart, b.y, seed + 3.3)), h13(float3(runStart, b.y, seed + 4.4))) - 0.5) * 0.18;
        float2 f = frac(p / bsize) * 2.0 - 1.0;
        y.x += 0.08 * (h13(q + 6.6) - 0.5) * (f.x + f.y);
        c = toRgb(y);
      } else {
        float2 f = frac(p / bsize);
        float s = cos(PI * floor(h13(q + 7.7) * 8.0) * f.x) * cos(PI * floor(h13(q + 8.8) * 8.0) * f.y);
        c = saturate(boxTap((b + 0.5) * bsize, bsize) + 0.25 * s * float3(0.8, 1.0, 0.7));
      }
    }
  }
  return saturate(c);
}
#endif

#if MODE == 3
float3 sensor(float2 uv) {
  float3 c = float3(0.0, 0.0, 0.0);
  for (int j = 0; j < 4; j++)
    for (int i = 0; i < 4; i++) c += tap(saturate(uv + (float2(i, j) - 1.5) * 0.25 / raster));
  return c / 16.0;
}
#endif

#if MODE == 4
// The link's noise at the signal's own resolution, drawn before an analog field with the
// noise on, so its hashes run once a sample rather than once a pixel of the larger picture.
// raster: two samples' worth of texels across by the field's total lines (a row a
// transmitted line, from the top). Left half: grain, colour speckle (x / 4.9 + 0.5) and snow
// ((s + 1) / 3); right half: the FM click over the sample: its draw (1: none), hue,
// saturation and polarity (0 by brightness, 0.5 dark, 1 bright).
float4 noisePix(float2 uv) {
  float2 px = floor(uv * raster);
  float i = px.x < samples ? px.x : px.x - samples, ln = raster.y - 1.0 - px.y;
  float4 t1 = lines.Load(int3(1, int(ln), 0));
  float shift = (floor(t1.r * 255.0 + 0.5) * 256.0 + floor(t1.g * 255.0 + 0.5)) / 65535.0 * 0.5 - 0.25;
  float xn = (i + 0.5) / samples + shift;
  xn += xn > 1.0 ? -1.035 : (xn < 0.0 ? 1.035 : 0.0);
  float3 sd = float3(0.0, ln, seed);
  if (px.x < samples) {
    // grain: the link's bandwidth stretches it along the line
    float gc = xn * lumaCycles * 2.0; float gi = floor(gc), gf = gc - gi;
    float g = lerp(gn(sd + float3(gi, 0.0, 0.0)), gn(sd + float3(gi + 1.0, 0.0, 0.0)), gf);
    float cc = xn * 360.0; float ci = floor(cc), cf = cc - ci;
    float2 gcol = lerp(float2(gn(sd + float3(ci, 51.0, 0.0)), gn(sd + float3(ci, 77.0, 0.0))),
                       float2(gn(sd + float3(ci + 1.0, 51.0, 0.0)), gn(sd + float3(ci + 1.0, 77.0, 0.0))), cf);
    // no picture: the receiver shows its own noise, coarse grey streaks
    float sc2 = xn * 260.0; float si = floor(sc2), sf = sc2 - si;
    float snow = 0.42 + 0.30 * lerp(gn(sd + float3(si, 9.0, 1.0)), gn(sd + float3(si + 1.0, 9.0, 1.0)), sf) + 0.12 * g;
    return float4(g / 4.9 + 0.5, gcol / 4.9 + 0.5, (snow + 1.0) / 3.0);
  }
  float kc = xn * 360.0, k0 = floor(kc); float4 c = float4(1.0, 0.0, 0.0, 0.0);
  [unroll] for (int j = 0; j < 2; j++) {
    float cell = k0 - float(j);
    float3 cq = sd + float3(cell, 0.0, 33.0);
    float dist = kc - cell - h13(cq + 1.3) * 0.5, len = 0.35 + 0.6 * h13(cq + 2.9), r = h13(cq);
    if (dist >= 0.0 && dist <= len && r < c.r)
      c = float4(r, h13(cq + 7.7), h13(cq + 8.3), h13(cq + 4.7) < 0.85 ? 0.0 : (h13(cq + 6.1) < 0.5 ? 1.0 : 0.5));
  }
  return c;
}
#endif

float4 ps_signal(float4 pos : SV_Position) : SV_Target {
  float2 uv = float2(pos.x / raster.x, 1.0 - pos.y / raster.y);
#if MODE == 4
  return noisePix(uv);
#else
#if MODE == 1
  float3 c = analog(uv);
#elif MODE == 2
  float3 c = digitalPix(uv);
#elif MODE == 3
  float3 c = sensor(uv);
#else
  float3 c = tap(uv);
#endif
  return float4(c, 1.0);
#endif
}
"#;

const PRESENT: &str = r#"
// c0 = the picture: x, y (from the bottom), width, height; c1 = field lines,
// parity (0 lines = progressive), framebuffer height; c2.xy = texture size.
float4 ps_present(float4 pos : SV_Position) : SV_Target {
  float2 fc = float2(pos.x, c1.z - pos.y);
  float2 p = (fc - c0.xy) / c0.zw;
  if (p.x < 0.0 || p.x > 1.0 || p.y < 0.0 || p.y > 1.0) return float4(0.0, 0.0, 0.0, 1.0);
  if (c1.x > 0.0) {
    float fromTop = (1.0 - p.y) * c1.x - 0.5 * c1.y;
    p.y = 1.0 - fromTop / c1.x;
  }
  float2 texSize = c2.xy;
  float2 t = p * texSize - 0.5; float2 i = floor(t);
  float2 f = saturate((t - i - 0.5) * max(c0.zw / texSize, float2(1.0, 1.0)) + 0.5);
  float2 q = (i + f + 0.5) / texSize;
  return float4(scene.SampleLevel(sLin, float2(q.x, 1.0 - q.y), 0.0).rgb, 1.0);
}
"#;

fn compile(src: &str, defines: &[(&str, &str)], entry: &str, target: &str) -> Result<ID3DBlob, String> {
    let mut defs: Vec<(std::ffi::CString, std::ffi::CString)> = defines
        .iter()
        .map(|(n, v)| (std::ffi::CString::new(*n).unwrap(), std::ffi::CString::new(*v).unwrap()))
        .collect();
    let mut macros: Vec<D3D_SHADER_MACRO> = defs
        .iter_mut()
        .map(|(n, v)| D3D_SHADER_MACRO { Name: PCSTR(n.as_ptr() as *const u8), Definition: PCSTR(v.as_ptr() as *const u8) })
        .collect();
    macros.push(D3D_SHADER_MACRO::default());
    let entry_c = std::ffi::CString::new(entry).unwrap();
    let target_c = std::ffi::CString::new(target).unwrap();
    let mut code: Option<ID3DBlob> = None;
    let mut err: Option<ID3DBlob> = None;
    let r = unsafe {
        D3DCompile(
            src.as_ptr() as *const c_void,
            src.len(),
            PCSTR(c"libfpv_eldenring_video.hlsl".as_ptr() as *const u8),
            Some(macros.as_ptr()),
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
        return Err(format!("D3DCompile {entry} {defines:?}: {e} {msg}"));
    }
    code.ok_or(String::from("no shader code"))
}

fn bytecode(b: &ID3DBlob) -> D3D12_SHADER_BYTECODE {
    D3D12_SHADER_BYTECODE { pShaderBytecode: unsafe { b.GetBufferPointer() }, BytecodeLength: unsafe { b.GetBufferSize() } }
}

fn heap_props(t: D3D12_HEAP_TYPE) -> D3D12_HEAP_PROPERTIES {
    D3D12_HEAP_PROPERTIES { Type: t, CreationNodeMask: 1, VisibleNodeMask: 1, ..Default::default() }
}

fn tex_desc(w: u32, h: u32, flags: D3D12_RESOURCE_FLAGS) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: w as u64,
        Height: h,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: flags,
        ..Default::default()
    }
}

fn barrier(res: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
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

/// Descriptor tables in the video feed's own shader-visible heap: `TABLE`
/// SRVs each (t0 source, t1 OSD chip, t2 lines, t3 history, t4 noise).
const TABLE: u32 = 5;
const T_SIGNAL: [u32; 4] = [0, 5, 10, 15]; // [src scene|sensor][history 0|1]: scene/h1, scene/h0, sensor/h1, sensor/h0
const T_SENSOR: u32 = 20; // scene -> sensor
const T_PRESENT: [u32; 2] = [25, 30]; // signal 0, signal 1
const T_NOISE: u32 = 35; // lines -> noise
const SRV_COUNT: u32 = 40;
const OSD_MAX_LINES: u32 = 288;
/// An analog field with the resolution effect: pixels a signal sample and a
/// field line, each way (libfpv's FPV_VIDEO_D3D9_UP).
const UP: u32 = 2;
/// Render target views: the two signal textures, the sensor, the noise.
const RTV_SENSOR: u32 = 2;
const RTV_NOISE: u32 = 3;

/// The signal's samples a line (the noise texture is two texels each).
fn samples_of(raster_width: u32) -> u32 {
    if (1..=2048).contains(&raster_width) { raster_width } else { 720 }
}

/// The signal texture: an analog field (with the resolution effect: `UP`
/// pixels a sample and a line), a digital frame, or the picture's pixels.
fn raster_size(res: bool, mode: usize, raster: (u32, u32), active: u32, picture: (u32, u32)) -> (u32, u32) {
    let (w, h) = match (res, mode) {
        (true, 1) => (raster.0 * UP, active * UP),
        (true, 2) => raster,
        _ => picture,
    };
    (w.max(1), h.max(1))
}

/// The OSD chip's picture (360 font pixels by `rows` x 18 lines, RGBA):
/// the grid's glyphs from libfpv's font (16 glyphs of 12 x 18 a row).
/// Glyphs the font doesn't hold are left clear.
fn osd_chip(osd: &[u8], rows: usize, font: &fpv::fpv_texture) -> Vec<u8> {
    let mut px = vec![0u8; 360 * rows * 18 * 4];
    if font.rgba.is_null() || font.width < 16 * 12 {
        return px;
    }
    let len = font.width as usize * font.height as usize * 4;
    let src = unsafe { std::slice::from_raw_parts(font.rgba, len) };
    for r in 0..rows {
        for c in 0..fpv::FPV_OSD_COLS {
            let g = osd.get(r * fpv::FPV_OSD_COLS + c).copied().unwrap_or(0) as usize;
            if g == 0 || g == b' ' as usize {
                continue;
            }
            for y in 0..18usize {
                let src_row = (g / 16) * 18 + y;
                if src_row >= font.height as usize {
                    continue;
                }
                let from = (src_row * font.width as usize + (g % 16) * 12) * 4;
                let to = ((r * 18 + y) * 360 + c * 12) * 4;
                px[to..to + 48].copy_from_slice(&src[from..from + 48]);
            }
        }
    }
    px
}

/// Where the picture goes on an `fb_w`x`fb_h` back buffer (x, y, width,
/// height) and the picture's aspect: the whole buffer, or with the
/// resolution effect, the feed's own aspect, centred.
fn picture_rect(vf: &fpv::fpv_video_feed, fb_w: u32, fb_h: u32) -> (f32, f32, f32, f32, f32) {
    let res = vf.flags & fpv::FPV_VIDEO_FEED_RESOLUTION != 0;
    let (mut rx, mut ry, mut rw, mut rh) = (0.0f32, 0.0f32, fb_w as f32, fb_h as f32);
    let mut pic_aspect = fb_w as f32 / fb_h as f32;
    let shown = shown_aspect(vf);
    if res && vf.picture_aspect > 0.1 {
        pic_aspect = vf.picture_aspect;
        if rw / rh > shown {
            rw = rh * shown;
            rx = (fb_w as f32 - rw) * 0.5;
        } else {
            rh = rw / shown;
            ry = (fb_h as f32 - rh) * 0.5;
        }
    }
    (rx, ry, rw, rh, pic_aspect)
}

/// The feed's effects: 0 none, 1 an analog signal's, 2 a digital one's.
fn mode_of(vf: &fpv::fpv_video_feed) -> usize {
    match (vf.flags, vf.system) {
        (0, _) => 0,
        (_, fpv::FPV_VIDEO_DIGITAL) => 2,
        _ => 1,
    }
}

/// The aspect the goggles show the picture at.
fn shown_aspect(vf: &fpv::fpv_video_feed) -> f32 {
    if vf.display_aspect > 0.1 {
        vf.display_aspect
    } else if vf.picture_aspect > 0.1 {
        vf.picture_aspect
    } else {
        4.0 / 3.0
    }
}

/// The targets the feed draws through on an `fb_w`x`fb_h` back buffer:
/// the signal; the sensor (analog with the resolution effect: its frame
/// lines, 480 or 576, a third wider than the field, times UP); the link's
/// noise (analog with noise: two texels a sample, a row a line).
fn target_sizes(vf: &fpv::fpv_video_feed, fb_w: u32, fb_h: u32) -> ((u32, u32), Option<(u32, u32)>, Option<(u32, u32)>) {
    let flags = vf.flags;
    let res = flags & fpv::FPV_VIDEO_FEED_RESOLUTION != 0;
    let noise = flags & fpv::FPV_VIDEO_FEED_NOISE != 0;
    let mode = mode_of(vf);
    let pal = vf.system == fpv::FPV_VIDEO_PAL;
    let (active, total) = if pal { (288, 313) } else { (240, 263) };
    let (_, _, rw, rh, _) = picture_rect(vf, fb_w, fb_h);
    let (w, h) = raster_size(res, mode, (vf.raster_width, vf.raster_height), active, (rw as u32, rh as u32));
    let sensor = (res && mode == 1).then_some((w * 4 / 3, 2 * active * UP));
    let noise = (noise && mode == 1).then_some((2 * samples_of(vf.raster_width), total));
    ((w, h), sensor, noise)
}

pub struct VideoFeed {
    device: ID3D12Device,
    root_sig: ID3D12RootSignature,
    pso_signal: [ID3D12PipelineState; 4],
    pso_noise: ID3D12PipelineState,
    pso_sensor_rgba: ID3D12PipelineState,
    pso_present: ID3D12PipelineState,
    srv_heap: ID3D12DescriptorHeap,
    srv_size: u32,
    rtv_heap: ID3D12DescriptorHeap,
    rtv_size: u32,
    signal: [Option<ID3D12Resource>; 2],
    raster: (u32, u32),
    sensor: Option<ID3D12Resource>,
    sensor_size: (u32, u32),
    noise: Option<ID3D12Resource>,
    noise_size: (u32, u32),
    osd_tex: ID3D12Resource,
    lines_tex: ID3D12Resource,
    osd_grid: [u8; fpv::FPV_OSD_ROWS * fpv::FPV_OSD_COLS],
    osd_lines: u32,
    osd_valid: bool,
    scene: Option<ID3D12Resource>,
    cur: usize,
    have: bool,
    field: u32,
    flags: u32,
}

unsafe impl Send for VideoFeed {}

impl VideoFeed {
    /// `rt_format`: the back buffer's format (the present pass draws into it).
    ///
    /// # Safety
    /// On the thread that draws, with the device it draws on.
    pub unsafe fn new(device: &ID3D12Device, rt_format: DXGI_FORMAT) -> Result<Self, String> {
        unsafe {
            let srv_heap: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: SRV_COUNT,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    ..Default::default()
                })
                .map_err(crate::log::err("video SRV heap"))?;
            let rtv_heap: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                    NumDescriptors: 4,
                    ..Default::default()
                })
                .map_err(crate::log::err("video RTV heap"))?;
            let range = D3D12_DESCRIPTOR_RANGE {
                RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
                NumDescriptors: TABLE,
                BaseShaderRegister: 0,
                RegisterSpace: 0,
                OffsetInDescriptorsFromTableStart: 0,
            };
            let params = [
                D3D12_ROOT_PARAMETER {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                    Anonymous: D3D12_ROOT_PARAMETER_0 {
                        Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: 36 },
                    },
                    ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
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
                MaxLOD: f32::MAX,
                ShaderRegister: 0,
                ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
                ..Default::default()
            };
            let rs = D3D12_ROOT_SIGNATURE_DESC {
                NumParameters: params.len() as u32,
                pParameters: params.as_ptr(),
                NumStaticSamplers: 1,
                pStaticSamplers: &sampler,
                Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
            };
            let mut blob: Option<ID3DBlob> = None;
            let mut err: Option<ID3DBlob> = None;
            D3D12SerializeRootSignature(&rs, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, Some(&mut err))
                .map_err(crate::log::err("video root signature"))?;
            let blob = blob.ok_or("no root signature blob")?;
            let root_sig: ID3D12RootSignature = device
                .CreateRootSignature(0, std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize()))
                .map_err(crate::log::err("video CreateRootSignature"))?;

            let vs = compile(COMMON, &[], "vs_fs", "vs_5_0")?;
            let signal_src = format!("{COMMON}{SIGNAL}");
            let present_src = format!("{COMMON}{PRESENT}");
            let make = |ps: &ID3DBlob, fmt: DXGI_FORMAT| -> Result<ID3D12PipelineState, String> {
                let mut d = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root_sig),
                    VS: bytecode(&vs),
                    PS: bytecode(ps),
                    SampleMask: u32::MAX,
                    PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                    NumRenderTargets: 1,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    ..Default::default()
                };
                d.RTVFormats[0] = fmt;
                d.RasterizerState = D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    DepthClipEnable: true.into(),
                    ..Default::default()
                };
                d.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;
                device.CreateGraphicsPipelineState(&d).map_err(crate::log::err("video PSO"))
            };
            let mut signal = Vec::new();
            for mode in ["0", "1", "2", "3"] {
                let ps = compile(&signal_src, &[("MODE", mode)], "ps_signal", "ps_5_0")?;
                signal.push(make(&ps, DXGI_FORMAT_R8G8B8A8_UNORM)?);
            }
            let pso_noise = make(&compile(&signal_src, &[("MODE", "4")], "ps_signal", "ps_5_0")?, DXGI_FORMAT_R8G8B8A8_UNORM)?;
            let ps_present = compile(&present_src, &[], "ps_present", "ps_5_0")?;
            let pso_present = make(&ps_present, rt_format)?;
            let pso_sensor_rgba = signal[3].clone();

            let mut osd_tex: Option<ID3D12Resource> = None;
            device
                .CreateCommittedResource(
                    &heap_props(D3D12_HEAP_TYPE_DEFAULT),
                    D3D12_HEAP_FLAG_NONE,
                    &tex_desc(360, OSD_MAX_LINES, D3D12_RESOURCE_FLAG_NONE),
                    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                    None,
                    &mut osd_tex,
                )
                .map_err(crate::log::err("OSD chip texture"))?;
            let mut lines_tex: Option<ID3D12Resource> = None;
            device
                .CreateCommittedResource(
                    &heap_props(D3D12_HEAP_TYPE_DEFAULT),
                    D3D12_HEAP_FLAG_NONE,
                    &tex_desc(2, fpv::FPV_VIDEO_MAX_LINES as u32, D3D12_RESOURCE_FLAG_NONE),
                    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                    None,
                    &mut lines_tex,
                )
                .map_err(crate::log::err("lines texture"))?;
            let v = Self {
                srv_size: device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV),
                rtv_size: device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV),
                device: device.clone(),
                root_sig,
                pso_signal: [signal[0].clone(), signal[1].clone(), signal[2].clone(), signal[3].clone()],
                pso_noise,
                pso_sensor_rgba,
                pso_present,
                srv_heap,
                rtv_heap,
                signal: [None, None],
                raster: (0, 0),
                sensor: None,
                sensor_size: (0, 0),
                noise: None,
                noise_size: (0, 0),
                osd_tex: osd_tex.ok_or("no OSD texture")?,
                lines_tex: lines_tex.ok_or("no lines texture")?,
                osd_grid: [0; fpv::FPV_OSD_ROWS * fpv::FPV_OSD_COLS],
                osd_lines: 0,
                osd_valid: false,
                scene: None,
                cur: 0,
                have: false,
                field: 0,
                flags: 0,
            };
            Ok(v)
        }
    }

    fn srv_cpu(&self, slot: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        let s = unsafe { self.srv_heap.GetCPUDescriptorHandleForHeapStart() };
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: s.ptr + (slot * self.srv_size) as usize }
    }

    fn srv_gpu(&self, slot: u32) -> D3D12_GPU_DESCRIPTOR_HANDLE {
        let s = unsafe { self.srv_heap.GetGPUDescriptorHandleForHeapStart() };
        D3D12_GPU_DESCRIPTOR_HANDLE { ptr: s.ptr + (slot * self.srv_size) as u64 }
    }

    fn rtv(&self, i: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        let s = unsafe { self.rtv_heap.GetCPUDescriptorHandleForHeapStart() };
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: s.ptr + (i * self.rtv_size) as usize }
    }

    unsafe fn srv(&self, res: Option<&ID3D12Resource>, format: DXGI_FORMAT, slot: u32) {
        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: format,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() } },
        };
        unsafe { self.device.CreateShaderResourceView(res, Some(&desc), self.srv_cpu(slot)) };
    }

    /// The game's picture the tables point at.
    #[cfg(test)]
    pub fn scene_read(&self) -> Option<&ID3D12Resource> {
        self.scene.as_ref()
    }

    /// Rewrites every table (after a resource was made).
    unsafe fn write_tables(&self, scene: &ID3D12Resource, scene_format: DXGI_FORMAT) {
        unsafe {
            let fmt = DXGI_FORMAT_R8G8B8A8_UNORM;
            let osd = Some(&self.osd_tex);
            let lines = Some(&self.lines_tex);
            let sig = |i: usize| self.signal[i].as_ref();
            let sensor = self.sensor.as_ref().or(Some(scene));
            let sensor_fmt = if self.sensor.is_some() { fmt } else { scene_format };
            // without the noise texture, t4 is the lines (never read then)
            let noise = self.noise.as_ref().or(lines);
            // [src][history]: scene/h1, scene/h0, sensor/h1, sensor/h0
            let tables = [
                (T_SIGNAL[0], Some(scene), scene_format, sig(1)),
                (T_SIGNAL[1], Some(scene), scene_format, sig(0)),
                (T_SIGNAL[2], sensor, sensor_fmt, sig(1)),
                (T_SIGNAL[3], sensor, sensor_fmt, sig(0)),
                (T_SENSOR, Some(scene), scene_format, sig(0)),
                (T_PRESENT[0], sig(0), fmt, sig(1)),
                (T_PRESENT[1], sig(1), fmt, sig(0)),
                (T_NOISE, lines, fmt, None),
            ];
            for (base, src, src_fmt, hist) in tables {
                self.srv(src, src_fmt, base);
                self.srv(osd, fmt, base + 1);
                self.srv(lines, fmt, base + 2);
                self.srv(hist.or(src), if hist.is_some() { fmt } else { src_fmt }, base + 3);
                self.srv(noise, fmt, base + 4);
            }
        }
    }

    unsafe fn target(&self, w: u32, h: u32) -> Result<ID3D12Resource, String> {
        let mut r: Option<ID3D12Resource> = None;
        unsafe {
            self.device
                .CreateCommittedResource(
                    &heap_props(D3D12_HEAP_TYPE_DEFAULT),
                    D3D12_HEAP_FLAG_NONE,
                    &tex_desc(w, h, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET),
                    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                    None,
                    &mut r,
                )
                .map_err(crate::log::err(format!("video target {w}x{h}")))?;
        }
        r.ok_or(String::from("no target"))
    }

    /// Uploads `rows` rows of `row_bytes` into `dst` (RGBA8) through a new
    /// upload buffer, which goes into `staging` until the frame completes.
    unsafe fn upload(
        &self,
        cmd: &ID3D12GraphicsCommandList,
        dst: &ID3D12Resource,
        width: u32,
        rows: u32,
        data: &[u8],
        staging: &mut Vec<ID3D12Resource>,
    ) -> Result<(), String> {
        unsafe {
            let row_bytes = width * 4;
            let pitch = (row_bytes + 255) & !255;
            let size = pitch as u64 * rows as u64;
            let mut up: Option<ID3D12Resource> = None;
            self.device
                .CreateCommittedResource(
                    &heap_props(D3D12_HEAP_TYPE_UPLOAD),
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                        Width: size.max(256),
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                        ..Default::default()
                    },
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    None,
                    &mut up,
                )
                .map_err(crate::log::err("video upload"))?;
            let up = up.ok_or("no upload buffer")?;
            let mut p: *mut c_void = std::ptr::null_mut();
            up.Map(0, None, Some(&mut p)).map_err(crate::log::err("Map"))?;
            for y in 0..rows as usize {
                let src = &data[y * row_bytes as usize..(y + 1) * row_bytes as usize];
                std::ptr::copy_nonoverlapping(src.as_ptr(), (p as *mut u8).add(y * pitch as usize), row_bytes as usize);
            }
            up.Unmap(0, None);
            cmd.ResourceBarrier(&[barrier(dst, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_COPY_DEST)]);
            let d = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(dst),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let s = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&up),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                            Width: width,
                            Height: rows,
                            Depth: 1,
                            RowPitch: pitch,
                        },
                    },
                },
            };
            cmd.CopyTextureRegion(&d, 0, 0, 0, &s, None);
            cmd.ResourceBarrier(&[barrier(dst, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE)]);
            staging.push(up);
            Ok(())
        }
    }

    unsafe fn pass(
        &self,
        cmd: &ID3D12GraphicsCommandList,
        pso: &ID3D12PipelineState,
        rtv: D3D12_CPU_DESCRIPTOR_HANDLE,
        w: u32,
        h: u32,
        table: u32,
        consts: &[f32; 36],
    ) {
        unsafe {
            cmd.OMSetRenderTargets(1, Some(&rtv), false, None);
            cmd.RSSetViewports(&[D3D12_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: w as f32, Height: h as f32, MinDepth: 0.0, MaxDepth: 1.0 }]);
            cmd.RSSetScissorRects(&[RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 }]);
            cmd.SetPipelineState(pso);
            cmd.SetGraphicsRoot32BitConstants(0, 36, consts.as_ptr() as *const c_void, 0);
            cmd.SetGraphicsRootDescriptorTable(1, self.srv_gpu(table));
            cmd.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            cmd.DrawInstanced(3, 1, 0, 0);
        }
    }

    /// `draw` makes its targets again for this feed (the first frame, or
    /// the player changed the video system, its effects or resolution):
    /// the caller waits for the GPU first, as frames in flight still use
    /// the old targets and their descriptors.
    pub fn needs_rebuild(&self, vf: &fpv::fpv_video_feed, fb_w: u32, fb_h: u32) -> bool {
        let (raster, sensor, noise) = target_sizes(vf, fb_w, fb_h);
        raster != self.raster
            || self.signal[0].is_none()
            || sensor.is_some_and(|s| s != self.sensor_size || self.sensor.is_none())
            || noise.is_some_and(|n| n != self.noise_size || self.noise.is_none())
    }

    /// Draws the goggles' picture into the back buffer (`bb_rtv`, in
    /// RENDER_TARGET state). `scene` holds the game's frame (the back buffer
    /// copy, PIXEL_SHADER_RESOURCE). Returns whether the OSD went into the
    /// signal (then the caller draws no OSD on top).
    ///
    /// # Safety
    /// The command list is open, and what it is given lives until the GPU has
    /// run it.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn draw(
        &mut self,
        api: &Api,
        cmd: &ID3D12GraphicsCommandList,
        f: &fpv_frame,
        scene: &ID3D12Resource,
        scene_format: DXGI_FORMAT,
        fb_w: u32,
        fb_h: u32,
        bb_rtv: D3D12_CPU_DESCRIPTOR_HANDLE,
        staging: &mut Vec<ID3D12Resource>,
    ) -> Result<bool, String> {
        unsafe {
            let vf = &f.video_feed;
            let flags = vf.flags;
            let noise = flags & fpv::FPV_VIDEO_FEED_NOISE != 0;
            let res = flags & fpv::FPV_VIDEO_FEED_RESOLUTION != 0;
            let mode = mode_of(vf);
            let osd_in = mode == 1 && flags & fpv::FPV_VIDEO_FEED_OSD_IN_SIGNAL != 0;
            let pal = vf.system == fpv::FPV_VIDEO_PAL;
            let active: f32 = if pal { 288.0 } else { 240.0 };
            let total: f32 = if pal { 313.0 } else { 263.0 };

            let (rx, ry, rw, rh, pic_aspect) = picture_rect(vf, fb_w, fb_h);
            let samples = samples_of(vf.raster_width);
            let ((w, h), sensor_size, noise_size) = target_sizes(vf, fb_w, fb_h);

            let mut rewrite = self.scene.as_ref() != Some(scene);
            if (w, h) != self.raster || self.signal[0].is_none() {
                self.signal = [Some(self.target(w, h)?), Some(self.target(w, h)?)];
                self.raster = (w, h);
                self.have = false;
                for i in 0..2 {
                    self.device.CreateRenderTargetView(self.signal[i].as_ref(), None, self.rtv(i as u32));
                }
                rewrite = true;
            }
            let sensor = sensor_size.is_some();
            if let Some((sw, sh)) = sensor_size {
                if (sw, sh) != self.sensor_size || self.sensor.is_none() {
                    self.sensor = Some(self.target(sw, sh)?);
                    self.sensor_size = (sw, sh);
                    self.device.CreateRenderTargetView(self.sensor.as_ref(), None, self.rtv(RTV_SENSOR));
                    rewrite = true;
                }
            }
            let noisy = noise_size.is_some();
            if let Some((nw, nh)) = noise_size {
                if (nw, nh) != self.noise_size || self.noise.is_none() {
                    self.noise = Some(self.target(nw, nh)?);
                    self.noise_size = (nw, nh);
                    self.device.CreateRenderTargetView(self.noise.as_ref(), None, self.rtv(RTV_NOISE));
                    rewrite = true;
                }
            }
            if rewrite {
                self.write_tables(scene, scene_format);
                self.scene = Some(scene.clone());
            }

            cmd.SetDescriptorHeaps(&[Some(self.srv_heap.clone())]);
            cmd.SetGraphicsRootSignature(&self.root_sig);

            let fresh = !self.have || vf.field != self.field || flags != self.flags;
            let hold = mode == 2 && noise && vf.frozen != 0 && self.have;
            let osd_rows = if vf.osd_rows != 0 {
                if (vf.osd_rows as usize) < fpv::FPV_OSD_ROWS { 13 } else { fpv::FPV_OSD_ROWS as u32 }
            } else if active >= 288.0 {
                fpv::FPV_OSD_ROWS as u32
            } else {
                13
            };
            let osd_lines = osd_rows * 18;
            if fresh && !hold {
                if osd_in && (!self.osd_valid || self.osd_lines != osd_lines || self.osd_grid != f.osd) {
                    let mut font: fpv::fpv_texture = std::mem::zeroed();
                    if (api.fpv_texture_get)(fpv::FPV_TEXTURE_OSD_FONT, &mut font) == fpv::FPV_OK && !font.rgba.is_null() {
                        let px = osd_chip(&f.osd, osd_rows as usize, &font);
                        self.upload(cmd, &self.osd_tex, 360, osd_lines, &px, staging)?;
                        self.osd_grid = f.osd;
                        self.osd_lines = osd_lines;
                        self.osd_valid = true;
                    }
                }
                if noise && mode == 1 {
                    let rows = vf.line_count.min(fpv::FPV_VIDEO_MAX_LINES as u32).max(1);
                    self.upload(cmd, &self.lines_tex, 2, rows, &vf.lines[..rows as usize * 8], staging)?;
                }
                let scene_aspect = fb_w as f32 / fb_h as f32;
                let zoom = if f.camera.distortion_zoom > 0.0 { f.camera.distortion_zoom } else { 1.0 };
                let mut c = [0f32; 36];
                // the link's noise, once a field: the field reads it a sample at a time
                if noisy {
                    let n = self.noise.as_ref().unwrap();
                    let (nw, nh) = self.noise_size;
                    c[0] = nw as f32;
                    c[1] = nh as f32;
                    c[10] = if vf.luma_cycles > 1.0 { vf.luma_cycles } else { 250.0 };
                    c[16] = vf.seed;
                    c[34] = samples as f32;
                    cmd.ResourceBarrier(&[barrier(n, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
                    self.pass(cmd, &self.pso_noise, self.rtv(RTV_NOISE), nw, nh, T_NOISE, &c);
                    cmd.ResourceBarrier(&[barrier(n, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE)]);
                    c = [0f32; 36];
                }
                if sensor {
                    let s = self.sensor.as_ref().unwrap();
                    let (sw, sh) = self.sensor_size;
                    c[0] = sw as f32;
                    c[1] = sh as f32;
                    c[5] = pic_aspect;
                    c[6] = scene_aspect;
                    c[7] = zoom;
                    c[8] = f.camera.distortion_k1;
                    c[9] = f.camera.distortion_k2;
                    cmd.ResourceBarrier(&[barrier(s, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
                    self.pass(cmd, &self.pso_sensor_rgba, self.rtv(RTV_SENSOR), sw, sh, T_SENSOR, &c);
                    cmd.ResourceBarrier(&[barrier(s, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE)]);
                }
                let next = if self.have { 1 - self.cur } else { self.cur };
                let target = self.signal[next].clone().unwrap();
                c = [0f32; 36];
                c[0] = w as f32;
                c[1] = h as f32;
                c[2] = noise as u32 as f32;
                c[3] = res as u32 as f32;
                c[4] = osd_in as u32 as f32;
                c[5] = pic_aspect;
                c[6] = scene_aspect;
                c[7] = zoom;
                c[8] = f.camera.distortion_k1;
                c[9] = f.camera.distortion_k2;
                c[10] = if vf.luma_cycles > 1.0 { vf.luma_cycles } else { 250.0 };
                c[11] = if vf.chroma_cycles > 1.0 { vf.chroma_cycles } else { 53.0 };
                c[12] = if vf.subcarrier_cycles > 1.0 { vf.subcarrier_cycles } else { 188.5 };
                c[13] = vf.sharpening;
                c[14] = (vf.field_parity & 1) as f32;
                c[15] = vf.roll;
                c[16] = vf.seed;
                c[17] = active;
                c[18] = total;
                c[19] = vf.block_errors;
                c[20..24].copy_from_slice(&vf.interference);
                c[24] = if vf.raster_width != 0 { vf.raster_width as f32 } else { w as f32 };
                c[25] = if vf.raster_height != 0 { vf.raster_height as f32 } else { h as f32 };
                c[26] = if noise { vf.softness } else { 0.0 };
                c[27] = osd_lines as f32;
                if noise {
                    c[28] = vf.chroma_boost;
                    c[29] = vf.chroma_tint[0];
                    c[30] = vf.chroma_tint[1];
                    c[31] = vf.hue_sweep;
                }
                c[32] = sensor as u32 as f32;
                c[33] = shown_aspect(vf);
                c[34] = samples as f32;
                // tables: [scene|sensor][history = the other signal texture]
                let table = match (sensor, next) {
                    (false, 0) => T_SIGNAL[0],
                    (false, _) => T_SIGNAL[1],
                    (true, 0) => T_SIGNAL[2],
                    (true, _) => T_SIGNAL[3],
                };
                cmd.ResourceBarrier(&[barrier(&target, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
                self.pass(cmd, &self.pso_signal[mode], self.rtv(next as u32), w, h, table, &c);
                cmd.ResourceBarrier(&[barrier(&target, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE)]);
                self.cur = next;
                self.have = true;
                self.field = vf.field;
                self.flags = flags;
            }

            // The goggles: the signal scaled into the picture, black around it.
            let mut c = [0f32; 36];
            c[0] = rx;
            c[1] = ry;
            c[2] = rw;
            c[3] = rh;
            c[4] = if res && mode == 1 { active } else { 0.0 };
            c[5] = (vf.field_parity & 1) as f32;
            c[6] = fb_h as f32;
            c[8] = w as f32;
            c[9] = h as f32;
            self.pass(cmd, &self.pso_present, bb_rtv, fb_w, fb_h, T_PRESENT[self.cur], &c);
            Ok(osd_in)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(flags: u32, system: u32) -> fpv::fpv_video_feed {
        let mut vf: fpv::fpv_video_feed = unsafe { std::mem::zeroed() };
        (vf.flags, vf.system, vf.raster_width, vf.raster_height, vf.picture_aspect) = (flags, system, 720, 480, 4.0 / 3.0);
        vf
    }

    #[test]
    fn each_video_system_has_its_own_targets() {
        use fpv::{FPV_VIDEO_DIGITAL as DIGITAL, FPV_VIDEO_FEED_NOISE as NOISE, FPV_VIDEO_FEED_RESOLUTION as RES, FPV_VIDEO_NTSC as NTSC, FPV_VIDEO_PAL as PAL};
        assert_eq!([mode_of(&feed(0, NTSC)), mode_of(&feed(0, DIGITAL)), mode_of(&feed(NOISE, PAL)), mode_of(&feed(RES, DIGITAL))], [0, 0, 1, 2]);
        assert_eq!(target_sizes(&feed(0, NTSC), 1920, 1080), ((1920, 1080), None, None), "no effect: the window's size");
        let ntsc = target_sizes(&feed(NOISE | RES, NTSC), 1920, 1080);
        let pal = target_sizes(&feed(NOISE | RES, PAL), 1920, 1080);
        assert_eq!(ntsc.0, (720 * UP, 240 * UP));
        assert_eq!(ntsc.1, Some((720 * UP * 4 / 3, 480 * UP)));
        assert_eq!((ntsc.2.unwrap().1, pal.2.unwrap().1), (263, 313), "a noise row a line");
        assert_ne!(ntsc.0, pal.0, "a new system: new targets");
        assert_eq!(target_sizes(&feed(RES, DIGITAL), 1920, 1080), ((720, 480), None, None));
        // Without the resolution effect: the whole back buffer, no sensor.
        assert_eq!(target_sizes(&feed(NOISE, NTSC), 1920, 1080).0, (1920, 1080));
        assert_eq!(target_sizes(&feed(NOISE, NTSC), 1920, 1080).1, None);
        // The picture keeps its aspect, centred.
        assert_eq!(picture_rect(&feed(RES, NTSC), 1920, 1080), (240.0, 0.0, 1440.0, 1080.0, 4.0 / 3.0));
        let mut wide = feed(RES, NTSC);
        wide.display_aspect = 16.0 / 9.0;
        assert_eq!(shown_aspect(&wide), 16.0 / 9.0);
        assert_eq!(shown_aspect(&feed(0, NTSC)), 4.0 / 3.0);
    }

    #[test]
    fn the_fullscreen_vertex_shader_compiles() {
        assert!(compile(COMMON, &[], "vs_fs", "vs_5_0").is_ok());
    }

    #[test]
    fn every_signal_mode_compiles() {
        let src = format!("{COMMON}{SIGNAL}");
        for mode in ["0", "1", "2", "3", "4"] {
            let ps = compile(&src, &[("MODE", mode)], "ps_signal", "ps_5_0");
            assert!(ps.is_ok(), "MODE {mode}: {:?}", ps.err());
        }
    }

    #[test]
    fn a_shader_that_doesnt_compile_says_where() {
        let e = compile("float4 broken(", &[("MODE", "1")], "ps_signal", "ps_5_0").err().unwrap();
        assert!(e.starts_with("D3DCompile ps_signal [(\"MODE\", \"1\")]:") && e.contains("libfpv_eldenring_video.hlsl"), "{e}");
    }

    #[test]
    fn the_present_shader_compiles() {
        let ps = compile(&format!("{COMMON}{PRESENT}"), &[], "ps_present", "ps_5_0").unwrap();
        assert!(bytecode(&ps).BytecodeLength > 0);
    }

    #[test]
    fn descriptor_tables_dont_overlap() {
        let mut starts: Vec<u32> = T_SIGNAL.iter().chain(T_PRESENT.iter()).copied().collect();
        starts.extend([T_SENSOR, T_NOISE]);
        starts.sort();
        for w in starts.windows(2) {
            assert!(w[1] - w[0] >= TABLE, "tables of {TABLE} at {} and {}", w[0], w[1]);
        }
        assert!(starts.last().unwrap() + TABLE <= SRV_COUNT);
    }

    #[test]
    fn feed_textures_are_rgba8_with_their_flags() {
        let d = tex_desc(640, 480, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET);
        assert_eq!((d.Width, d.Height, d.Format), (640, 480, DXGI_FORMAT_R8G8B8A8_UNORM));
        assert_eq!(d.Flags, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET);
        assert_eq!(heap_props(D3D12_HEAP_TYPE_DEFAULT).Type, D3D12_HEAP_TYPE_DEFAULT);
    }

    #[test]
    fn osd_lines_fit_a_pal_picture() {
        assert!(OSD_MAX_LINES >= 288 && OSD_MAX_LINES as usize <= crate::fpv::FPV_VIDEO_MAX_LINES);
    }

    #[test]
    fn an_analog_field_with_the_resolution_effect_is_drawn_at_twice_its_samples() {
        assert_eq!(raster_size(true, 1, (720, 0), 240, (1920, 1080)), (1440, 480));
        assert_eq!(raster_size(true, 1, (720, 0), 288, (1920, 1080)), (1440, 576));
    }

    #[test]
    fn digital_frames_and_plain_pictures_keep_their_size() {
        assert_eq!(raster_size(true, 2, (1280, 720), 240, (1920, 1080)), (1280, 720));
        assert_eq!(raster_size(false, 1, (720, 0), 240, (1440, 1080)), (1440, 1080));
        assert_eq!(raster_size(true, 0, (720, 0), 240, (0, 0)), (1, 1));
    }

    #[test]
    fn the_noise_is_drawn_at_the_signals_samples() {
        assert_eq!(samples_of(720), 720);
        assert_eq!(samples_of(0), 720);
        assert_eq!(samples_of(4096), 720);
    }

    #[test]
    fn with_the_resolution_effect_the_picture_keeps_its_aspect_centred() {
        let vf = feed(fpv::FPV_VIDEO_FEED_RESOLUTION, fpv::FPV_VIDEO_NTSC);
        // A wide screen: bars left and right.
        assert_eq!(picture_rect(&vf, 1600, 900), (200.0, 0.0, 1200.0, 900.0, 4.0 / 3.0));
        // A tall one: bars above and below.
        assert_eq!(picture_rect(&vf, 800, 900), (0.0, 150.0, 800.0, 600.0, 4.0 / 3.0));
        // Shown at the goggles' aspect when the feed gives one.
        let mut wide = vf;
        wide.display_aspect = 16.0 / 9.0;
        assert_eq!(picture_rect(&wide, 1600, 900), (0.0, 0.0, 1600.0, 900.0, 4.0 / 3.0));
        // Without the effect: the whole screen.
        assert_eq!(picture_rect(&feed(fpv::FPV_VIDEO_FEED_NOISE, fpv::FPV_VIDEO_NTSC), 1600, 900), (0.0, 0.0, 1600.0, 900.0, 1600.0 / 900.0));
        assert_eq!(shown_aspect(&unsafe { std::mem::zeroed() }), 4.0 / 3.0);
    }

    /// A font of 16 x 16 glyphs (12 x 18): each glyph's pixels are its code.
    fn font() -> (Vec<u8>, fpv::fpv_texture) {
        let (w, h) = (16 * 12, 16 * 18);
        let mut px = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                px[(y * w + x) * 4] = ((y / 18) * 16 + x / 12) as u8;
                px[(y * w + x) * 4 + 3] = 255;
            }
        }
        let t = fpv::fpv_texture { width: w as u32, height: h as u32, rgba: px.as_ptr(), revision: 1 };
        (px, t)
    }

    #[test]
    fn the_osd_chip_draws_each_glyph_of_the_grid_from_the_font() {
        let (_px, f) = font();
        let mut osd = [0u8; fpv::FPV_OSD_ROWS * fpv::FPV_OSD_COLS];
        osd[0] = b'A';
        osd[fpv::FPV_OSD_COLS + 29] = 0xff;
        osd[2] = b' ';
        let chip = osd_chip(&osd, 13, &f);
        assert_eq!(chip.len(), 360 * 13 * 18 * 4);
        let at = |x: usize, y: usize| (chip[(y * 360 + x) * 4], chip[(y * 360 + x) * 4 + 3]);
        assert_eq!(at(0, 0), (b'A', 255));
        assert_eq!(at(11, 17), (b'A', 255));
        assert_eq!(at(12, 0), (0, 0), "an empty cell");
        assert_eq!(at(24, 0), (0, 0), "a space");
        assert_eq!(at(29 * 12 + 11, 18 + 17), (0xff, 255), "the last glyph, last cell of row 2");
    }

    #[test]
    fn glyphs_past_a_small_font_are_left_clear() {
        let osd = [b'A'; fpv::FPV_OSD_ROWS * fpv::FPV_OSD_COLS];
        // Too narrow for 16 glyphs a row: nothing read.
        let small = [0xffu8; 64];
        let narrow = fpv::fpv_texture { width: 4, height: 4, rgba: small.as_ptr(), revision: 1 };
        assert!(osd_chip(&osd, 16, &narrow).iter().all(|b| *b == 0));
        // Too short for the glyph's row: its lines past the end are clear.
        let (px, mut f) = font();
        f.height = 4 * 18 + 9;
        f.rgba = px.as_ptr();
        let chip = osd_chip(&osd, 1, &f);
        assert_eq!(chip[(8 * 360) * 4], b'A');
        assert_eq!(chip[(9 * 360) * 4 + 3], 0);
        assert!(osd_chip(&osd, 1, &fpv::fpv_texture { rgba: std::ptr::null(), ..f }).iter().all(|b| *b == 0));
    }
}
