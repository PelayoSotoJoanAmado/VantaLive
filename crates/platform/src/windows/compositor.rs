// SPDX-License-Identifier: GPL-3.0-only
//! Compositor GPU D3D11 multicapa para el lienzo de Midulive en Windows.
//!
//! Soporta composición en orden Z (`layers[0]` = fondo, último = frente) con:
//! - Escritorio DXGI (`LayerKind::Desktop`) con rotación de monitor (0°/90°/180°/270°) y
//!   filtrado Catmull-Rom bicúbico (o muestreo 1:1 exacto sin rotación).
//! - Fondos sólidos o degradados lineales orientados (`LayerKind::SolidOrGradient`).
//! - Capas de imagen RGBA/BGRA (`LayerKind::ImageRgba`) con caché GPU por `id` +
//!   re-subida condicional por `(version, width, height, is_bgra)` y poda automática de IDs obsoletos.
//! - Rotación arbitraria alrededor del centro, esquinas redondeadas anti-aliased por SDF,
//!   opacidad por capa y alpha blending straight o premultiplied.

use super::capture::{CaptureRect, CaptureScaleMode, CaptureTransform, DisplayRotation};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::Arc;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_BLEND_DESC, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD,
    D3D11_BLEND_SRC_ALPHA, D3D11_BUFFER_DESC, D3D11_COLOR_WRITE_ENABLE_ALL,
    D3D11_COMPARISON_NEVER, D3D11_CULL_NONE, D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_LINEAR,
    D3D11_RASTERIZER_DESC, D3D11_RENDER_TARGET_BLEND_DESC, D3D11_RENDER_TARGET_VIEW_DESC,
    D3D11_RENDER_TARGET_VIEW_DESC_0, D3D11_RTV_DIMENSION_TEXTURE2D, D3D11_SAMPLER_DESC,
    D3D11_SUBRESOURCE_DATA, D3D11_TEX2D_RTV, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_VIEWPORT, ID3D11BlendState, ID3D11Buffer, ID3D11Device,
    ID3D11DeviceContext, ID3D11Multithread, ID3D11PixelShader, ID3D11RasterizerState,
    ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
    ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM,
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::core::{Interface, PCSTR};

/// Guardia RAII sobre `ID3D11Multithread::Enter` / `Leave` para ejecutar secuencias completas
/// de estado del contexto inmediato (`OMSetRenderTargets` → `Draw` → unbind) de forma atómica
/// entre el hilo del compositor y los hilos de lectura del preview sin parpadeos negros.
pub(crate) struct D3d11ContextLock {
    mt: Option<ID3D11Multithread>,
}

impl D3d11ContextLock {
    pub(crate) fn acquire(context: &ID3D11DeviceContext) -> Self {
        let mt = context.cast::<ID3D11Multithread>().ok();
        if let Some(ref m) = mt {
            // SAFETY: `m` es un `ID3D11Multithread` válido obtenido del contexto inmediato;
            // cada `Enter()` se empareja determinísticamente con `Leave()` en `Drop`.
            unsafe {
                m.Enter();
            }
        }
        Self { mt }
    }
}

impl Drop for D3d11ContextLock {
    fn drop(&mut self) {
        if let Some(ref m) = self.mt {
            // SAFETY: Empareja exactamente el `Enter()` ejecutado en `D3d11ContextLock::acquire`.
            unsafe {
                m.Leave();
            }
        }
    }
}

/// Color de fondo / letterbox (`#0D0F14`) en RGBA normalizado para `ClearRenderTargetView`.
pub const LETTERBOX_BG_RGBA: [f32; 4] = [13.0 / 255.0, 15.0 / 255.0, 20.0 / 255.0, 1.0];

const LAYER_KIND_DESKTOP: u32 = 0;
const LAYER_KIND_GRADIENT: u32 = 1;
const LAYER_KIND_IMAGE: u32 = 2;

const COMPOSITOR_HLSL: &str = r#"
Texture2D<float4> src_tex : register(t0);
SamplerState lin_sampler : register(s0);

cbuffer LayerParams : register(b0) {
    float4 rect_center_size; // (center_x, center_y, dst_w, dst_h) in output px
    float4 out_rot;          // (out_w, out_h, cos(rot), sin(rot))
    float4 src_size;         // (raw_w, raw_h, 1/raw_w, 1/raw_h)
    float4 color_a;          // top_left RGBA
    float4 color_b;          // bottom_right RGBA
    float4 style;            // (corner_radius, opacity, grad_dir_x, grad_dir_y)
    float4 crop_uv;          // (crop_left, crop_top, crop_right, crop_bottom) in [0..0.49]
    uint4  flags;            // x=kind (0:Desktop,1:Gradient,2:Image), y=disp_rot(0..3), z=exact_1to1, w=premultiplied
};

struct VsOut {
    float4 pos      : SV_Position;
    float2 uv       : TEXCOORD0;
    float2 local_px : TEXCOORD1;
};

VsOut vs_main(uint vid : SV_VertexID) {
    static const float2 QUAD_UV[6] = {
        float2(0.0, 0.0),
        float2(1.0, 0.0),
        float2(0.0, 1.0),
        float2(1.0, 0.0),
        float2(1.0, 1.0),
        float2(0.0, 1.0)
    };
    float2 uv = QUAD_UV[vid];
    float2 local_px = (uv - 0.5) * rect_center_size.zw;

    float c = out_rot.z;
    float s = out_rot.w;
    float2 rot_px = float2(
        local_px.x * c - local_px.y * s,
        local_px.x * s + local_px.y * c
    );
    float2 canvas_px = rect_center_size.xy + rot_px;
    float2 ndc = float2(
        (canvas_px.x / max(out_rot.x, 1.0)) * 2.0 - 1.0,
        1.0 - (canvas_px.y / max(out_rot.y, 1.0)) * 2.0
    );

    VsOut o;
    o.pos = float4(ndc, 0.0, 1.0);
    o.uv = uv;
    o.local_px = local_px;
    return o;
}

float4 sample_catmull_rom(float2 uv) {
    float2 tex_size = src_size.xy;
    float2 inv_size = src_size.zw;
    float2 sample_pos = uv * tex_size;
    float2 tex_pos1 = floor(sample_pos - 0.5) + 0.5;
    float2 f = sample_pos - tex_pos1;

    float2 w0 = f * (-0.5 + f * (1.0 - 0.5 * f));
    float2 w1 = 1.0 + f * f * (-2.5 + 1.5 * f);
    float2 w2 = f * (0.5 + f * (2.0 - 1.5 * f));
    float2 w3 = f * f * (-0.5 + 0.5 * f);

    float2 w12 = w1 + w2;
    float2 offset12 = w2 / max(w12, float2(1e-5, 1e-5));

    float2 tc0 = (tex_pos1 - 1.0) * inv_size;
    float2 tc3 = (tex_pos1 + 2.0) * inv_size;
    float2 tc12 = (tex_pos1 + offset12) * inv_size;

    float4 result = 0.0;
    result += src_tex.SampleLevel(lin_sampler, float2(tc12.x, tc0.y), 0) * (w12.x * w0.y);
    result += src_tex.SampleLevel(lin_sampler, float2(tc0.x, tc12.y), 0) * (w0.x * w12.y);
    result += src_tex.SampleLevel(lin_sampler, float2(tc12.x, tc12.y), 0) * (w12.x * w12.y);
    result += src_tex.SampleLevel(lin_sampler, float2(tc3.x, tc12.y), 0) * (w3.x * w12.y);
    result += src_tex.SampleLevel(lin_sampler, float2(tc12.x, tc3.y), 0) * (w12.x * w3.y);

    float weight_sum = (w12.x * w0.y) + (w0.x * w12.y) + (w12.x * w12.y)
                     + (w3.x * w12.y) + (w12.x * w3.y);
    return result / max(weight_sum, 1e-5);
}

float rounded_rect_mask(float2 local_px, float2 size_px, float radius) {
    if (radius <= 0.001) {
        return 1.0;
    }
    float2 half_size = size_px * 0.5;
    float r = clamp(radius, 0.0, min(half_size.x, half_size.y));
    float2 q = abs(local_px) - (half_size - r);
    float dist = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
    return saturate(0.5 - dist);
}

float4 ps_main(VsOut i) : SV_Target {
    float mask = rounded_rect_mask(i.local_px, rect_center_size.zw, style.x);
    float factor = saturate(style.y) * mask;
    if (factor <= 0.0001) {
        discard;
    }

    if (flags.x == 0u) {
        float2 u = lerp(crop_uv.xy, 1.0 - crop_uv.zw, i.uv);
        float2 raw_uv;
        if (flags.y == 1u) {
            raw_uv = float2(u.y, 1.0 - u.x);
        } else if (flags.y == 2u) {
            raw_uv = float2(1.0 - u.x, 1.0 - u.y);
        } else if (flags.y == 3u) {
            raw_uv = float2(1.0 - u.y, u.x);
        } else {
            raw_uv = u;
        }
        float4 c = (flags.z != 0u)
            ? src_tex.SampleLevel(lin_sampler, raw_uv, 0)
            : sample_catmull_rom(raw_uv);
        return float4(saturate(c.rgb), factor);
    }

    if (flags.x == 1u) {
        float2 dir = style.zw;
        float span = max(abs(dir.x) + abs(dir.y), 1e-5);
        float t = saturate(dot(i.uv - 0.5, dir) / span + 0.5);
        float4 g = lerp(color_a, color_b, t);
        return float4(saturate(g.rgb), saturate(g.a) * factor);
    }

    float2 img_uv = lerp(crop_uv.xy, 1.0 - crop_uv.zw, i.uv);
    float4 img = src_tex.SampleLevel(lin_sampler, img_uv, 0);
    if (flags.w != 0u) {
        return float4(saturate(img.rgb * factor), saturate(img.a * factor));
    }
    return float4(saturate(img.rgb), saturate(img.a * factor));
}
"#;

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct LayerCbData {
    rect_center_size: [f32; 4],
    out_rot: [f32; 4],
    src_size: [f32; 4],
    color_a: [f32; 4],
    color_b: [f32; 4],
    style: [f32; 4],
    crop_uv: [f32; 4],
    flags: [u32; 4],
}

/// Datos de una capa de imagen CPU → GPU versionada.
#[derive(Clone, Debug)]
pub struct ImageLayerData {
    pub id: u64,
    pub version: u64,
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    pub premultiplied: bool,
    pub is_bgra: bool,
}

/// Tipo de contenido de una capa en el compositor GPU.
#[derive(Clone, Debug)]
pub enum LayerKind {
    Desktop {
        rotation: DisplayRotation,
    },
    SolidOrGradient {
        top_left: [f32; 4],
        bottom_right: [f32; 4],
        angle_rad: f32,
    },
    ImageRgba(Arc<ImageLayerData>),
    /// Cámara web capturada vía Media Foundation (`IMFSourceReader`) y subida a textura D3D11 en VRAM.
    Camera {
        device_id: String,
    },
    /// Ventana Win32 específica capturada zero-copy vía `Windows.Graphics.Capture` en GPU.
    Window {
        hwnd_id: u64,
    },
    /// Página web renderizada offscreen vía WebView2 con soporte de fondo transparente.
    Web {
        url: String,
        width: u32,
        height: u32,
        reload_nonce: u64,
    },
}

/// Mapa de texturas GPU en vivo (cámara/ventana) indexadas por `LayerSpec::id`.
pub(crate) type LiveTextureMap = HashMap<u64, (ID3D11Texture2D, u32, u32)>;

/// Especificación declarativa de una capa a componer en el lienzo GPU.
#[derive(Clone, Debug)]
pub struct LayerSpec {
    pub id: u64,
    pub kind: LayerKind,
    pub visible: bool,
    pub mode: CaptureScaleMode,
    pub use_native_size: bool,
    pub scale_x: f32,
    pub scale_y: f32,
    pub offset_x: f32,
    pub offset_y: f32,
    pub rotation: f32,
    pub corner_radius: f32,
    pub opacity: f32,
    /// Recorte normalizado `[left, top, right, bottom]` en `0.0..=0.49` (0 % coste GPU extra).
    pub crop: [f32; 4],
}

impl LayerSpec {
    /// Construye una capa `Desktop` equivalente a un `CaptureTransform` clásico.
    pub fn desktop(id: u64, rotation: DisplayRotation, transform: CaptureTransform) -> Self {
        let t = transform.sanitized();
        Self {
            id,
            kind: LayerKind::Desktop { rotation },
            visible: true,
            mode: t.mode,
            use_native_size: false,
            scale_x: t.scale_x,
            scale_y: t.scale_y,
            offset_x: t.offset_x,
            offset_y: t.offset_y,
            rotation: 0.0,
            corner_radius: 0.0,
            opacity: 1.0,
            crop: [0.0; 4],
        }
    }
}

/// Sanitiza un recorte `[left, top, right, bottom]` garantizando al menos 10 % visible por eje.
pub fn sanitize_crop(crop: [f32; 4]) -> [f32; 4] {
    let clamp = |v: f32| if v.is_finite() { v.clamp(0.0, 0.49) } else { 0.0 };
    let mut l = clamp(crop[0]);
    let mut t = clamp(crop[1]);
    let mut r = clamp(crop[2]);
    let mut b = clamp(crop[3]);
    if l + r > 0.90 {
        let scale = 0.90 / (l + r);
        l *= scale;
        r *= scale;
    }
    if t + b > 0.90 {
        let scale = 0.90 / (t + b);
        t *= scale;
        b *= scale;
    }
    [l, t, r, b]
}

/// Aplica un recorte normalizado `[left, top, right, bottom]` sobre un rectángulo sin deformar escala.
pub fn apply_crop_to_rect(rect: CaptureRect, crop: [f32; 4]) -> CaptureRect {
    let [cl, ct, cr, cb] = sanitize_crop(crop);
    if cl == 0.0 && ct == 0.0 && cr == 0.0 && cb == 0.0 {
        return rect;
    }
    let w = rect.width().max(1) as f32;
    let h = rect.height().max(1) as f32;
    let left = rect.left + (w * cl).round() as i32;
    let top = rect.top + (h * ct).round() as i32;
    let right = (rect.left + (w * (1.0 - cr)).round() as i32).max(left + 1);
    let bottom = (rect.top + (h * (1.0 - cb)).round() as i32).max(top + 1);
    CaptureRect {
        left,
        top,
        right,
        bottom,
    }
}

/// Calcula el rectángulo destino de una capa en píxeles del lienzo `out_w x out_h`.
#[allow(clippy::too_many_arguments)]
pub fn compute_layer_rect(
    natural_w: u32,
    natural_h: u32,
    out_w: u32,
    out_h: u32,
    mode: CaptureScaleMode,
    use_native_size: bool,
    scale_x: f32,
    scale_y: f32,
    offset_x: f32,
    offset_y: f32,
) -> CaptureRect {
    let sx = if scale_x.is_finite() {
        scale_x.clamp(0.05, 4.0)
    } else {
        1.0
    };
    let sy = if scale_y.is_finite() {
        scale_y.clamp(0.05, 4.0)
    } else {
        1.0
    };
    let ox = if offset_x.is_finite() {
        offset_x.clamp(-2.0, 2.0)
    } else {
        0.0
    };
    let oy = if offset_y.is_finite() {
        offset_y.clamp(-2.0, 2.0)
    } else {
        0.0
    };

    let nw = natural_w.max(1) as f32;
    let nh = natural_h.max(1) as f32;
    let ow = out_w.max(1) as f32;
    let oh = out_h.max(1) as f32;

    let base_scale = if use_native_size {
        (out_w.min(out_h) as f32 / 1080.0).max(0.1)
    } else {
        match mode {
            CaptureScaleMode::Fit => (ow / nw).min(oh / nh),
            CaptureScaleMode::Fill => (ow / nw).max(oh / nh),
        }
    };

    let dst_w = (nw * base_scale * sx).round().max(1.0);
    let dst_h = (nh * base_scale * sy).round().max(1.0);

    let center_x = ow * 0.5 + ox * (ow * 0.5);
    let center_y = oh * 0.5 + oy * (oh * 0.5);
    let left = (center_x - dst_w * 0.5).round() as i32;
    let top = (center_y - dst_h * 0.5).round() as i32;
    CaptureRect {
        left,
        top,
        right: left + dst_w as i32,
        bottom: top + dst_h as i32,
    }
}

struct CachedImageTexture {
    version: u64,
    width: u32,
    height: u32,
    is_bgra: bool,
    _texture: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
}

/// Compositor GPU D3D11 multicapa sobre un target BGRA (`ID3D11RenderTargetView`).
pub struct CanvasCompositor {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    rasterizer: ID3D11RasterizerState,
    sampler: ID3D11SamplerState,
    blend_straight: ID3D11BlendState,
    blend_premul: ID3D11BlendState,
    cb: ID3D11Buffer,
    cached_desktop_srv: Option<(ID3D11Texture2D, ID3D11ShaderResourceView)>,
    live_srv_cache: HashMap<u64, (ID3D11Texture2D, ID3D11ShaderResourceView)>,
    image_cache: HashMap<u64, CachedImageTexture>,
}

impl CanvasCompositor {
    pub fn new(device: &ID3D11Device) -> Result<Self, String> {
        let compile = |entry: PCSTR, target: PCSTR| -> Result<ID3DBlob, String> {
            let mut code: Option<ID3DBlob> = None;
            let mut errors: Option<ID3DBlob> = None;
            let src = COMPOSITOR_HLSL.as_bytes();
            // SAFETY: `src` es UTF-8 válido en memoria y `entry`/`target` son literales terminados en nulo.
            let res = unsafe {
                D3DCompile(
                    src.as_ptr().cast::<c_void>(),
                    src.len(),
                    PCSTR(c"compositor.hlsl".as_ptr().cast::<u8>()),
                    None,
                    None,
                    entry,
                    target,
                    0,
                    0,
                    &mut code,
                    Some(&mut errors),
                )
            };
            if let Err(err) = res {
                let detail = errors
                    .as_ref()
                    .map(|blob| {
                        // SAFETY: `blob` es un `ID3DBlob` de diagnóstico válido devuelto por `D3DCompile`.
                        let bytes = unsafe {
                            std::slice::from_raw_parts(
                                blob.GetBufferPointer().cast::<u8>(),
                                blob.GetBufferSize(),
                            )
                        };
                        String::from_utf8_lossy(bytes).trim().to_string()
                    })
                    .unwrap_or_default();
                return Err(format!("D3DCompile(compositor) failed: {err} {detail}"));
            }
            code.ok_or_else(|| "D3DCompile(compositor) returned null blob".to_string())
        };

        let vs_blob = compile(
            PCSTR(c"vs_main".as_ptr().cast::<u8>()),
            PCSTR(c"vs_5_0".as_ptr().cast::<u8>()),
        )?;
        let ps_blob = compile(
            PCSTR(c"ps_main".as_ptr().cast::<u8>()),
            PCSTR(c"ps_5_0".as_ptr().cast::<u8>()),
        )?;

        // SAFETY: `vs_blob` es bytecode DXBC válido devuelto por `D3DCompile`.
        let vs_bytes = unsafe {
            std::slice::from_raw_parts(
                vs_blob.GetBufferPointer().cast::<u8>(),
                vs_blob.GetBufferSize(),
            )
        };
        let mut vs: Option<ID3D11VertexShader> = None;
        // SAFETY: `device` es COM válido y `vs_bytes` es bytecode `vs_5_0` válido.
        unsafe {
            device
                .CreateVertexShader(vs_bytes, None, Some(&mut vs))
                .map_err(|e| format!("CreateVertexShader(compositor) failed: {e}"))?;
        }
        let vs = vs.ok_or_else(|| "CreateVertexShader(compositor) returned null".to_string())?;

        // SAFETY: `ps_blob` es bytecode DXBC válido devuelto por `D3DCompile`.
        let ps_bytes = unsafe {
            std::slice::from_raw_parts(
                ps_blob.GetBufferPointer().cast::<u8>(),
                ps_blob.GetBufferSize(),
            )
        };
        let mut ps: Option<ID3D11PixelShader> = None;
        // SAFETY: `device` es COM válido y `ps_bytes` es bytecode `ps_5_0` válido.
        unsafe {
            device
                .CreatePixelShader(ps_bytes, None, Some(&mut ps))
                .map_err(|e| format!("CreatePixelShader(compositor) failed: {e}"))?;
        }
        let ps = ps.ok_or_else(|| "CreatePixelShader(compositor) returned null".to_string())?;

        let rast_desc = D3D11_RASTERIZER_DESC {
            FillMode: D3D11_FILL_SOLID,
            CullMode: D3D11_CULL_NONE,
            FrontCounterClockwise: false.into(),
            DepthBias: 0,
            DepthBiasClamp: 0.0,
            SlopeScaledDepthBias: 0.0,
            DepthClipEnable: true.into(),
            ScissorEnable: false.into(),
            MultisampleEnable: false.into(),
            AntialiasedLineEnable: false.into(),
        };
        let mut rasterizer: Option<ID3D11RasterizerState> = None;
        // SAFETY: `device` es COM válido y `rast_desc` es POD válido.
        unsafe {
            device
                .CreateRasterizerState(&rast_desc, Some(&mut rasterizer))
                .map_err(|e| format!("CreateRasterizerState(compositor) failed: {e}"))?;
        }
        let rasterizer = rasterizer
            .ok_or_else(|| "CreateRasterizerState(compositor) returned null".to_string())?;

        let samp_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            MipLODBias: 0.0,
            MaxAnisotropy: 1,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            BorderColor: [0.0; 4],
            MinLOD: 0.0,
            MaxLOD: f32::MAX,
        };
        let mut sampler: Option<ID3D11SamplerState> = None;
        // SAFETY: `device` es COM válido y `samp_desc` es POD válido.
        unsafe {
            device
                .CreateSamplerState(&samp_desc, Some(&mut sampler))
                .map_err(|e| format!("CreateSamplerState(compositor) failed: {e}"))?;
        }
        let sampler =
            sampler.ok_or_else(|| "CreateSamplerState(compositor) returned null".to_string())?;

        let make_blend = |premultiplied: bool| -> Result<ID3D11BlendState, String> {
            let mut rt = [D3D11_RENDER_TARGET_BLEND_DESC::default(); 8];
            rt[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: if premultiplied {
                    D3D11_BLEND_ONE
                } else {
                    D3D11_BLEND_SRC_ALPHA
                },
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            let desc = D3D11_BLEND_DESC {
                AlphaToCoverageEnable: false.into(),
                IndependentBlendEnable: false.into(),
                RenderTarget: rt,
            };
            let mut state: Option<ID3D11BlendState> = None;
            // SAFETY: `device` es COM válido y `desc` es POD válido.
            unsafe {
                device
                    .CreateBlendState(&desc, Some(&mut state))
                    .map_err(|e| format!("CreateBlendState(compositor) failed: {e}"))?;
            }
            state.ok_or_else(|| "CreateBlendState(compositor) returned null".to_string())
        };
        let blend_straight = make_blend(false)?;
        let blend_premul = make_blend(true)?;

        let init_cb = LayerCbData {
            rect_center_size: [960.0, 540.0, 1920.0, 1080.0],
            out_rot: [1920.0, 1080.0, 1.0, 0.0],
            src_size: [1920.0, 1080.0, 1.0 / 1920.0, 1.0 / 1080.0],
            color_a: [0.0; 4],
            color_b: [0.0; 4],
            style: [0.0, 1.0, 1.0, 0.0],
            crop_uv: [0.0; 4],
            flags: [0; 4],
        };
        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: std::mem::size_of::<LayerCbData>() as u32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let cb_init = D3D11_SUBRESOURCE_DATA {
            pSysMem: (&init_cb as *const LayerCbData).cast::<c_void>(),
            SysMemPitch: 0,
            SysMemSlicePitch: 0,
        };
        let mut cb: Option<ID3D11Buffer> = None;
        // SAFETY: `cb_desc.ByteWidth` es múltiplo de 16 y `init_cb` es válido durante la llamada.
        unsafe {
            device
                .CreateBuffer(&cb_desc, Some(&cb_init), Some(&mut cb))
                .map_err(|e| format!("CreateBuffer(compositor cb) failed: {e}"))?;
        }
        let cb = cb.ok_or_else(|| "CreateBuffer(compositor cb) returned null".to_string())?;

        Ok(Self {
            vs,
            ps,
            rasterizer,
            sampler,
            blend_straight,
            blend_premul,
            cb,
            cached_desktop_srv: None,
            live_srv_cache: HashMap::new(),
            image_cache: HashMap::new(),
        })
    }

    /// Número de texturas de imagen actualmente cacheadas en VRAM.
    pub fn cached_image_count(&self) -> usize {
        self.image_cache.len()
    }

    /// Copia 1:1 cualquier textura DXGI (BGRA, sRGB, HDR/10-bit) sobre `dst_rtv`.
    pub fn blit_1to1(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        src: &ID3D11Texture2D,
        dst_rtv: &ID3D11RenderTargetView,
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        let layer = LayerSpec::desktop(0, DisplayRotation::Identity, CaptureTransform::default());
        self.composite_layers_inner(
            device,
            context,
            Some((src, width, height)),
            None,
            dst_rtv,
            width,
            height,
            &[layer],
            false,
        )
    }

    /// Envoltorio compatible con la composición clásica de una sola capa `Desktop`.
    #[allow(clippy::too_many_arguments)]
    pub fn composite(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        src: &ID3D11Texture2D,
        dst_rtv: &ID3D11RenderTargetView,
        raw_width: u32,
        raw_height: u32,
        rotation: DisplayRotation,
        out_width: u32,
        out_height: u32,
        transform: CaptureTransform,
    ) -> Result<(), String> {
        let layer = LayerSpec::desktop(0, rotation, transform);
        self.composite_layers(
            device,
            context,
            Some((src, raw_width, raw_height)),
            dst_rtv,
            out_width,
            out_height,
            &[layer],
        )
    }

    /// Compone una lista de capas en orden Z (`layers[0]` = fondo, último = frente)
    /// sobre `dst_rtv`, limpiando antes a `#0D0F14` y podando IDs de imagen no presentes.
    #[allow(clippy::too_many_arguments)]
    pub fn composite_layers(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        desktop_tex: Option<(&ID3D11Texture2D, u32, u32)>,
        dst_rtv: &ID3D11RenderTargetView,
        out_width: u32,
        out_height: u32,
        layers: &[LayerSpec],
    ) -> Result<(), String> {
        self.composite_layers_inner(
            device,
            context,
            desktop_tex,
            None,
            dst_rtv,
            out_width,
            out_height,
            layers,
            true,
        )
    }

    /// Compone capas incluyendo texturas GPU en vivo (`Camera` / `Window`) y podando la caché.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn composite_layers_with_live(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        desktop_tex: Option<(&ID3D11Texture2D, u32, u32)>,
        live_textures: &LiveTextureMap,
        dst_rtv: &ID3D11RenderTargetView,
        out_width: u32,
        out_height: u32,
        layers: &[LayerSpec],
    ) -> Result<(), String> {
        self.composite_layers_inner(
            device,
            context,
            desktop_tex,
            Some(live_textures),
            dst_rtv,
            out_width,
            out_height,
            layers,
            true,
        )
    }

    /// Compone capas sin podar la caché (útil al componer lienzo horizontal + vertical en el mismo frame).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn composite_layers_no_prune(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        desktop_tex: Option<(&ID3D11Texture2D, u32, u32)>,
        live_textures: Option<&LiveTextureMap>,
        dst_rtv: &ID3D11RenderTargetView,
        out_width: u32,
        out_height: u32,
        layers: &[LayerSpec],
    ) -> Result<(), String> {
        self.composite_layers_inner(
            device,
            context,
            desktop_tex,
            live_textures,
            dst_rtv,
            out_width,
            out_height,
            layers,
            false,
        )
    }

    /// Elimina de la caché GPU cualquier imagen o SRV en vivo cuyo `id` no esté en ninguno de los slices provistos.
    pub(crate) fn prune_unused_images(&mut self, layer_slices: &[&[LayerSpec]]) {
        if self.image_cache.is_empty() && self.live_srv_cache.is_empty() {
            return;
        }
        let mut active_img_ids = HashSet::new();
        let mut active_live_ids = HashSet::new();
        for slice in layer_slices {
            for layer in *slice {
                match &layer.kind {
                    LayerKind::ImageRgba(img) => {
                        active_img_ids.insert(img.id);
                    }
                    LayerKind::Camera { .. } | LayerKind::Window { .. } | LayerKind::Web { .. } => {
                        active_live_ids.insert(layer.id);
                    }
                    LayerKind::Desktop { .. } | LayerKind::SolidOrGradient { .. } => {}
                }
            }
        }
        self.image_cache.retain(|id, _| active_img_ids.contains(id));
        self.live_srv_cache
            .retain(|id, _| active_live_ids.contains(id));
    }

    #[allow(clippy::too_many_arguments)]
    fn composite_layers_inner(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        desktop_tex: Option<(&ID3D11Texture2D, u32, u32)>,
        live_textures: Option<&LiveTextureMap>,
        dst_rtv: &ID3D11RenderTargetView,
        out_width: u32,
        out_height: u32,
        layers: &[LayerSpec],
        prune_cache: bool,
    ) -> Result<(), String> {
        if prune_cache {
            self.prune_unused_images(&[layers]);
        }

        // Serializa toda la secuencia Clear + capas + unbind frente a los hilos de preview.
        let _ctx_lock = D3d11ContextLock::acquire(context);

        // 1. Limpia siempre todo el lienzo al color de fondo `#0D0F14`.
        // SAFETY: `dst_rtv` es un `ID3D11RenderTargetView` válido del `device`.
        unsafe {
            context.ClearRenderTargetView(dst_rtv, &LETTERBOX_BG_RGBA);
        }

        if out_width == 0 || out_height == 0 || layers.is_empty() {
            return Ok(());
        }

        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: out_width as f32,
            Height: out_height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        let rtvs = [Some(dst_rtv.clone())];
        let cbs = [Some(self.cb.clone())];
        let samplers = [Some(self.sampler.clone())];

        // SAFETY: Todos los objetos D3D11 pertenecen a `device` y permanecen vivos durante el bucle.
        unsafe {
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.IASetInputLayout(None);
            context.RSSetState(&self.rasterizer);
            context.RSSetViewports(Some(&[viewport]));
            context.OMSetRenderTargets(Some(&rtvs), None);
            context.VSSetShader(&self.vs, None);
            context.PSSetShader(&self.ps, None);
            context.VSSetConstantBuffers(0, Some(&cbs));
            context.PSSetConstantBuffers(0, Some(&cbs));
            context.PSSetSamplers(0, Some(&samplers));
        }

        let mut draw_err: Option<String> = None;

        for layer in layers {
            if !layer.visible {
                continue;
            }
            let opacity = if layer.opacity.is_finite() {
                layer.opacity.clamp(0.0, 1.0)
            } else {
                1.0
            };
            if opacity <= 0.0001 {
                continue;
            }
            let rot = if layer.rotation.is_finite() {
                layer.rotation
            } else {
                0.0
            };
            let corner_radius = if layer.corner_radius.is_finite() {
                layer.corner_radius.max(0.0)
            } else {
                0.0
            };

            match &layer.kind {
                LayerKind::Desktop { rotation } => {
                    let Some((src, raw_w, raw_h)) = desktop_tex else {
                        continue;
                    };
                    if raw_w == 0 || raw_h == 0 {
                        continue;
                    }
                    let srv = match self.ensure_desktop_srv(device, src) {
                        Ok(s) => s,
                        Err(e) => {
                            draw_err = Some(e);
                            break;
                        }
                    };
                    let (upright_w, upright_h) = rotation.upright_size(raw_w, raw_h);
                    let crop = sanitize_crop(layer.crop);
                    let has_crop = crop != [0.0; 4];
                    let rect = apply_crop_to_rect(
                        compute_layer_rect(
                            upright_w,
                            upright_h,
                            out_width,
                            out_height,
                            layer.mode,
                            layer.use_native_size,
                            layer.scale_x,
                            layer.scale_y,
                            layer.offset_x,
                            layer.offset_y,
                        ),
                        crop,
                    );
                    let dst_w = rect.width() as f32;
                    let dst_h = rect.height() as f32;
                    if dst_w <= 0.0 || dst_h <= 0.0 {
                        continue;
                    }
                    let exact_1to1 = u32::from(
                        !has_crop
                            && rot.abs() < 1e-5
                            && rect.width() as u32 == upright_w
                            && rect.height() as u32 == upright_h,
                    );
                    let rot_code = match rotation {
                        DisplayRotation::Identity => 0u32,
                        DisplayRotation::Rotate90 => 1u32,
                        DisplayRotation::Rotate180 => 2u32,
                        DisplayRotation::Rotate270 => 3u32,
                    };
                    let cb_data = LayerCbData {
                        rect_center_size: [
                            rect.left as f32 + dst_w * 0.5,
                            rect.top as f32 + dst_h * 0.5,
                            dst_w,
                            dst_h,
                        ],
                        out_rot: [out_width as f32, out_height as f32, rot.cos(), rot.sin()],
                        src_size: [
                            raw_w as f32,
                            raw_h as f32,
                            1.0 / raw_w as f32,
                            1.0 / raw_h as f32,
                        ],
                        color_a: [0.0; 4],
                        color_b: [0.0; 4],
                        style: [corner_radius, opacity, 1.0, 0.0],
                        crop_uv: crop,
                        flags: [LAYER_KIND_DESKTOP, rot_code, exact_1to1, 0],
                    };
                    self.draw_quad(context, &cb_data, Some(&srv), false);
                }
                LayerKind::SolidOrGradient {
                    top_left,
                    bottom_right,
                    angle_rad,
                } => {
                    let rect = compute_layer_rect(
                        out_width,
                        out_height,
                        out_width,
                        out_height,
                        layer.mode,
                        layer.use_native_size,
                        layer.scale_x,
                        layer.scale_y,
                        layer.offset_x,
                        layer.offset_y,
                    );
                    let dst_w = rect.width() as f32;
                    let dst_h = rect.height() as f32;
                    if dst_w <= 0.0 || dst_h <= 0.0 {
                        continue;
                    }
                    let ang = if angle_rad.is_finite() {
                        *angle_rad
                    } else {
                        0.0
                    };
                    let cb_data = LayerCbData {
                        rect_center_size: [
                            rect.left as f32 + dst_w * 0.5,
                            rect.top as f32 + dst_h * 0.5,
                            dst_w,
                            dst_h,
                        ],
                        out_rot: [out_width as f32, out_height as f32, rot.cos(), rot.sin()],
                        src_size: [1.0, 1.0, 1.0, 1.0],
                        color_a: *top_left,
                        color_b: *bottom_right,
                        style: [corner_radius, opacity, ang.cos(), ang.sin()],
                        crop_uv: [0.0; 4],
                        flags: [LAYER_KIND_GRADIENT, 0, 0, 0],
                    };
                    self.draw_quad(context, &cb_data, None, false);
                }
                LayerKind::ImageRgba(img) => {
                    let expected_bytes = (img.width as usize)
                        .saturating_mul(img.height as usize)
                        .saturating_mul(4);
                    if img.width == 0 || img.height == 0 || img.pixels.len() < expected_bytes {
                        continue;
                    }
                    let srv = match self.ensure_image_srv(device, img) {
                        Ok(s) => s,
                        Err(e) => {
                            draw_err = Some(e);
                            break;
                        }
                    };
                    let crop = sanitize_crop(layer.crop);
                    let rect = apply_crop_to_rect(
                        compute_layer_rect(
                            img.width,
                            img.height,
                            out_width,
                            out_height,
                            layer.mode,
                            layer.use_native_size,
                            layer.scale_x,
                            layer.scale_y,
                            layer.offset_x,
                            layer.offset_y,
                        ),
                        crop,
                    );
                    let dst_w = rect.width() as f32;
                    let dst_h = rect.height() as f32;
                    if dst_w <= 0.0 || dst_h <= 0.0 {
                        continue;
                    }
                    let cb_data = LayerCbData {
                        rect_center_size: [
                            rect.left as f32 + dst_w * 0.5,
                            rect.top as f32 + dst_h * 0.5,
                            dst_w,
                            dst_h,
                        ],
                        out_rot: [out_width as f32, out_height as f32, rot.cos(), rot.sin()],
                        src_size: [
                            img.width as f32,
                            img.height as f32,
                            1.0 / img.width as f32,
                            1.0 / img.height as f32,
                        ],
                        color_a: [0.0; 4],
                        color_b: [0.0; 4],
                        style: [corner_radius, opacity, 1.0, 0.0],
                        crop_uv: crop,
                        flags: [LAYER_KIND_IMAGE, 0, 0, u32::from(img.premultiplied)],
                    };
                    self.draw_quad(context, &cb_data, Some(&srv), img.premultiplied);
                }
                LayerKind::Camera { .. } | LayerKind::Window { .. } => {
                    let Some((src, raw_w, raw_h)) =
                        live_textures.and_then(|map| map.get(&layer.id))
                    else {
                        continue;
                    };
                    let raw_w = *raw_w;
                    let raw_h = *raw_h;
                    if raw_w == 0 || raw_h == 0 {
                        continue;
                    }
                    let srv = match self.ensure_live_srv(device, layer.id, src) {
                        Ok(s) => s,
                        Err(e) => {
                            draw_err = Some(e);
                            break;
                        }
                    };
                    let crop = sanitize_crop(layer.crop);
                    let has_crop = crop != [0.0; 4];
                    let rect = apply_crop_to_rect(
                        compute_layer_rect(
                            raw_w,
                            raw_h,
                            out_width,
                            out_height,
                            layer.mode,
                            layer.use_native_size,
                            layer.scale_x,
                            layer.scale_y,
                            layer.offset_x,
                            layer.offset_y,
                        ),
                        crop,
                    );
                    let dst_w = rect.width() as f32;
                    let dst_h = rect.height() as f32;
                    if dst_w <= 0.0 || dst_h <= 0.0 {
                        continue;
                    }
                    let exact_1to1 = u32::from(
                        !has_crop
                            && rot.abs() < 1e-5
                            && rect.width() as u32 == raw_w
                            && rect.height() as u32 == raw_h,
                    );
                    let cb_data = LayerCbData {
                        rect_center_size: [
                            rect.left as f32 + dst_w * 0.5,
                            rect.top as f32 + dst_h * 0.5,
                            dst_w,
                            dst_h,
                        ],
                        out_rot: [out_width as f32, out_height as f32, rot.cos(), rot.sin()],
                        src_size: [
                            raw_w as f32,
                            raw_h as f32,
                            1.0 / raw_w as f32,
                            1.0 / raw_h as f32,
                        ],
                        color_a: [0.0; 4],
                        color_b: [0.0; 4],
                        style: [corner_radius, opacity, 1.0, 0.0],
                        crop_uv: crop,
                        flags: [LAYER_KIND_DESKTOP, 0, exact_1to1, 0],
                    };
                    self.draw_quad(context, &cb_data, Some(&srv), false);
                }
                LayerKind::Web { .. } => {
                    let Some((src, raw_w, raw_h)) =
                        live_textures.and_then(|map| map.get(&layer.id))
                    else {
                        continue;
                    };
                    let raw_w = *raw_w;
                    let raw_h = *raw_h;
                    if raw_w == 0 || raw_h == 0 {
                        continue;
                    }
                    let srv = match self.ensure_live_srv(device, layer.id, src) {
                        Ok(s) => s,
                        Err(e) => {
                            draw_err = Some(e);
                            break;
                        }
                    };
                    let crop = sanitize_crop(layer.crop);
                    let rect = apply_crop_to_rect(
                        compute_layer_rect(
                            raw_w,
                            raw_h,
                            out_width,
                            out_height,
                            layer.mode,
                            layer.use_native_size,
                            layer.scale_x,
                            layer.scale_y,
                            layer.offset_x,
                            layer.offset_y,
                        ),
                        crop,
                    );
                    let dst_w = rect.width() as f32;
                    let dst_h = rect.height() as f32;
                    if dst_w <= 0.0 || dst_h <= 0.0 {
                        continue;
                    }
                    // Usamos `LAYER_KIND_IMAGE` con alpha straight para preservar la transparencia
                    // real del fondo WebView2 (`DefaultBackgroundColor = 0`).
                    let cb_data = LayerCbData {
                        rect_center_size: [
                            rect.left as f32 + dst_w * 0.5,
                            rect.top as f32 + dst_h * 0.5,
                            dst_w,
                            dst_h,
                        ],
                        out_rot: [out_width as f32, out_height as f32, rot.cos(), rot.sin()],
                        src_size: [
                            raw_w as f32,
                            raw_h as f32,
                            1.0 / raw_w as f32,
                            1.0 / raw_h as f32,
                        ],
                        color_a: [0.0; 4],
                        color_b: [0.0; 4],
                        style: [corner_radius, opacity, 1.0, 0.0],
                        crop_uv: crop,
                        flags: [LAYER_KIND_IMAGE, 0, 0, 0],
                    };
                    self.draw_quad(context, &cb_data, Some(&srv), false);
                }
            }
        }

        // SAFETY: Desvinculamos recursos y render target al finalizar la composición.
        unsafe {
            context.PSSetShaderResources(0, Some(&[None]));
            context.OMSetBlendState(None, None, 0xFFFF_FFFF);
            context.OMSetRenderTargets(None, None);
        }

        if let Some(err) = draw_err {
            return Err(err);
        }
        Ok(())
    }

    fn draw_quad(
        &self,
        context: &ID3D11DeviceContext,
        cb_data: &LayerCbData,
        srv: Option<&ID3D11ShaderResourceView>,
        premultiplied: bool,
    ) {
        let blend = if premultiplied {
            &self.blend_premul
        } else {
            &self.blend_straight
        };
        let srvs = [srv.cloned()];
        // SAFETY: `self.cb` tiene tamaño `size_of::<LayerCbData>()`, `blend` pertenece al mismo
        // `ID3D11Device` y `Draw(6, 0)` dibuja exactamente los 6 vértices del quad en `vs_main`.
        unsafe {
            context.UpdateSubresource(
                &self.cb,
                0,
                None,
                (cb_data as *const LayerCbData).cast::<c_void>(),
                0,
                0,
            );
            context.OMSetBlendState(blend, None, 0xFFFF_FFFF);
            context.PSSetShaderResources(0, Some(&srvs));
            context.Draw(6, 0);
        }
    }

    fn ensure_desktop_srv(
        &mut self,
        device: &ID3D11Device,
        src: &ID3D11Texture2D,
    ) -> Result<ID3D11ShaderResourceView, String> {
        if let Some((cached_tex, cached_srv)) = self.cached_desktop_srv.as_ref()
            && cached_tex == src
        {
            return Ok(cached_srv.clone());
        }
        let mut srv: Option<ID3D11ShaderResourceView> = None;
        // SAFETY: `device` y `src` son COM válidos; `None` crea la SRV con el formato nativo de `src`.
        unsafe {
            device
                .CreateShaderResourceView(src, None, Some(&mut srv))
                .map_err(|e| format!("CreateShaderResourceView(compositor desktop) failed: {e}"))?;
        }
        let srv =
            srv.ok_or_else(|| "CreateShaderResourceView(compositor desktop) returned null".to_string())?;
        self.cached_desktop_srv = Some((src.clone(), srv.clone()));
        Ok(srv)
    }

    fn ensure_live_srv(
        &mut self,
        device: &ID3D11Device,
        layer_id: u64,
        src: &ID3D11Texture2D,
    ) -> Result<ID3D11ShaderResourceView, String> {
        if let Some((cached_tex, cached_srv)) = self.live_srv_cache.get(&layer_id)
            && cached_tex == src
        {
            return Ok(cached_srv.clone());
        }
        let mut srv: Option<ID3D11ShaderResourceView> = None;
        // SAFETY: `device` y `src` son COM válidos; crea la SRV nativa para la textura en vivo.
        unsafe {
            device
                .CreateShaderResourceView(src, None, Some(&mut srv))
                .map_err(|e| {
                    format!("CreateShaderResourceView(compositor live id={layer_id}) failed: {e}")
                })?;
        }
        let srv = srv.ok_or_else(|| {
            format!("CreateShaderResourceView(compositor live id={layer_id}) returned null")
        })?;
        self.live_srv_cache
            .insert(layer_id, (src.clone(), srv.clone()));
        Ok(srv)
    }

    fn ensure_image_srv(
        &mut self,
        device: &ID3D11Device,
        img: &ImageLayerData,
    ) -> Result<ID3D11ShaderResourceView, String> {
        if let Some(entry) = self.image_cache.get(&img.id)
            && entry.version == img.version
            && entry.width == img.width
            && entry.height == img.height
            && entry.is_bgra == img.is_bgra
        {
            return Ok(entry.srv.clone());
        }

        let format = if img.is_bgra {
            DXGI_FORMAT_B8G8R8A8_UNORM
        } else {
            DXGI_FORMAT_R8G8B8A8_UNORM
        };
        let desc = D3D11_TEXTURE2D_DESC {
            Width: img.width,
            Height: img.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: img.pixels.as_ptr().cast::<c_void>(),
            SysMemPitch: img.width * 4,
            SysMemSlicePitch: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        // SAFETY: `device` es COM válido y `img.pixels` fue validado con al menos `width * height * 4` bytes.
        unsafe {
            device
                .CreateTexture2D(&desc, Some(&init), Some(&mut tex))
                .map_err(|e| format!("CreateTexture2D(compositor image id={}) failed: {e}", img.id))?;
        }
        let tex = tex.ok_or_else(|| {
            format!("CreateTexture2D(compositor image id={}) returned null", img.id)
        })?;

        let mut srv: Option<ID3D11ShaderResourceView> = None;
        // SAFETY: `tex` tiene `D3D11_BIND_SHADER_RESOURCE` y formato RGBA/BGRA UNORM válido.
        unsafe {
            device
                .CreateShaderResourceView(&tex, None, Some(&mut srv))
                .map_err(|e| {
                    format!(
                        "CreateShaderResourceView(compositor image id={}) failed: {e}",
                        img.id
                    )
                })?;
        }
        let srv = srv.ok_or_else(|| {
            format!(
                "CreateShaderResourceView(compositor image id={}) returned null",
                img.id
            )
        })?;

        self.image_cache.insert(
            img.id,
            CachedImageTexture {
                version: img.version,
                width: img.width,
                height: img.height,
                is_bgra: img.is_bgra,
                _texture: tex,
                srv: srv.clone(),
            },
        );
        Ok(srv)
    }
}

const NV12_CONVERTER_HLSL: &str = r#"
Texture2D<float4> bgra_tex : register(t0);
SamplerState lin_sampler   : register(s0);

struct VsOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VsOut vs_nv12(uint vid : SV_VertexID) {
    float2 uv = float2((vid << 1) & 2u, vid & 2u);
    VsOut o;
    o.pos = float4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    o.uv = uv;
    return o;
}

// ITU-R BT.709 Full-Range RGB [0..1] -> Limited-Range Y [16..235]/255.
float ps_nv12_y(VsOut i) : SV_Target {
    int3 px = int3(int2(i.pos.xy), 0);
    float3 rgb = saturate(bgra_tex.Load(px).rgb);
    float luma = dot(rgb, float3(0.2126, 0.7152, 0.0722));
    return (16.0 + 219.0 * luma) / 255.0;
}

// ITU-R BT.709 Full-Range RGB [0..1] -> Limited-Range CbCr [16..240]/255 con filtro caja 2x2.
float2 ps_nv12_uv(VsOut i) : SV_Target {
    float3 rgb = saturate(bgra_tex.SampleLevel(lin_sampler, i.uv, 0.0).rgb);
    float luma = dot(rgb, float3(0.2126, 0.7152, 0.0722));
    float cb = (rgb.b - luma) / 1.8556;
    float cr = (rgb.r - luma) / 1.5748;
    return float2(128.0 + 224.0 * cb, 128.0 + 224.0 * cr) / 255.0;
}
"#;

/// Superficie destino `DXGI_FORMAT_NV12` con vistas de renderizado D3D11.1 para plano Y (`R8_UNORM`)
/// y plano UV intercalado (`R8G8_UNORM`), evitando por completo `ID3D11VideoProcessor`.
pub(crate) struct Nv12RenderTarget {
    pub(crate) texture: ID3D11Texture2D,
    rtv_y: ID3D11RenderTargetView,
    rtv_uv: ID3D11RenderTargetView,
    width: u32,
    height: u32,
}

impl Nv12RenderTarget {
    pub(crate) fn new(device: &ID3D11Device, width: u32, height: u32) -> Result<Self, String> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        // SAFETY: `device` es COM válido; asigna textura NV12 en VRAM con soporte RTV + SRV.
        unsafe {
            device
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .map_err(|e| format!("CreateTexture2D(NV12 target) failed: {e}"))?;
        }
        let tex = tex.ok_or_else(|| "CreateTexture2D(NV12 target) returned null".to_string())?;
        Self::from_texture(device, tex, width, height)
    }

    pub(crate) fn from_texture(
        device: &ID3D11Device,
        texture: ID3D11Texture2D,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        let y_desc = D3D11_RENDER_TARGET_VIEW_DESC {
            Format: DXGI_FORMAT_R8_UNORM,
            ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 },
            },
        };
        let mut rtv_y: Option<ID3D11RenderTargetView> = None;
        // SAFETY: D3D11.1+ soporta RTV `R8_UNORM` sobre el plano Y (luminancia) de `DXGI_FORMAT_NV12`.
        unsafe {
            device
                .CreateRenderTargetView(&texture, Some(&y_desc), Some(&mut rtv_y))
                .map_err(|e| format!("CreateRenderTargetView(NV12 Y) failed: {e}"))?;
        }
        let rtv_y = rtv_y.ok_or_else(|| "CreateRenderTargetView(NV12 Y) returned null".to_string())?;

        let uv_desc = D3D11_RENDER_TARGET_VIEW_DESC {
            Format: DXGI_FORMAT_R8G8_UNORM,
            ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 },
            },
        };
        let mut rtv_uv: Option<ID3D11RenderTargetView> = None;
        // SAFETY: D3D11.1+ soporta RTV `R8G8_UNORM` sobre el plano UV (crominancia) de `DXGI_FORMAT_NV12`.
        unsafe {
            device
                .CreateRenderTargetView(&texture, Some(&uv_desc), Some(&mut rtv_uv))
                .map_err(|e| format!("CreateRenderTargetView(NV12 UV) failed: {e}"))?;
        }
        let rtv_uv =
            rtv_uv.ok_or_else(|| "CreateRenderTargetView(NV12 UV) returned null".to_string())?;

        Ok(Self {
            texture,
            rtv_y,
            rtv_uv,
            width,
            height,
        })
    }
}

/// Conversor GPU BGRA → NV12 BT.709 (rango vídeo 16–235 / 16–240) implementado con Pixel Shaders
/// HLSL puros en los núcleos 3D de Direct3D 11 (estilo OBS Studio), sin tocar `ID3D11VideoProcessor`
/// ni competir con el motor hardware VCN de decodificación de vídeo en navegadores/juegos.
pub(crate) struct Nv12ShaderConverter {
    vs: ID3D11VertexShader,
    ps_y: ID3D11PixelShader,
    ps_uv: ID3D11PixelShader,
    sampler_linear: ID3D11SamplerState,
    rasterizer: ID3D11RasterizerState,
}

impl Nv12ShaderConverter {
    pub(crate) fn new(device: &ID3D11Device) -> Result<Self, String> {
        let compile = |entry: PCSTR, target: PCSTR| -> Result<ID3DBlob, String> {
            let mut code: Option<ID3DBlob> = None;
            let mut errs: Option<ID3DBlob> = None;
            let src = NV12_CONVERTER_HLSL.as_bytes();
            // SAFETY: `src` apunta a bytes HLSL estáticos válidos durante toda la llamada `D3DCompile`.
            let res = unsafe {
                D3DCompile(
                    src.as_ptr().cast::<c_void>(),
                    src.len(),
                    PCSTR(c"nv12_converter.hlsl".as_ptr().cast::<u8>()),
                    None,
                    None,
                    entry,
                    target,
                    0,
                    0,
                    &mut code,
                    Some(&mut errs),
                )
            };
            if let Err(err) = res {
                let detail = errs
                    .map(|blob| {
                        // SAFETY: `blob` es un `ID3DBlob` válido devuelto por `D3DCompile`.
                        let bytes = unsafe {
                            std::slice::from_raw_parts(
                                blob.GetBufferPointer().cast::<u8>(),
                                blob.GetBufferSize(),
                            )
                        };
                        String::from_utf8_lossy(bytes).trim().to_string()
                    })
                    .unwrap_or_default();
                return Err(format!("D3DCompile(nv12_converter) failed: {err} {detail}"));
            }
            code.ok_or_else(|| "D3DCompile(nv12_converter) returned null blob".to_string())
        };

        let vs_blob = compile(
            PCSTR(c"vs_nv12".as_ptr().cast::<u8>()),
            PCSTR(c"vs_5_0".as_ptr().cast::<u8>()),
        )?;
        let ps_y_blob = compile(
            PCSTR(c"ps_nv12_y".as_ptr().cast::<u8>()),
            PCSTR(c"ps_5_0".as_ptr().cast::<u8>()),
        )?;
        let ps_uv_blob = compile(
            PCSTR(c"ps_nv12_uv".as_ptr().cast::<u8>()),
            PCSTR(c"ps_5_0".as_ptr().cast::<u8>()),
        )?;

        let mut vs: Option<ID3D11VertexShader> = None;
        // SAFETY: `vs_blob` contiene bytecode `vs_5_0` válido.
        unsafe {
            let bytes = std::slice::from_raw_parts(
                vs_blob.GetBufferPointer().cast::<u8>(),
                vs_blob.GetBufferSize(),
            );
            device
                .CreateVertexShader(bytes, None, Some(&mut vs))
                .map_err(|e| format!("CreateVertexShader(nv12) failed: {e}"))?;
        }
        let vs = vs.ok_or_else(|| "CreateVertexShader(nv12) returned null".to_string())?;

        let mut ps_y: Option<ID3D11PixelShader> = None;
        // SAFETY: `ps_y_blob` contiene bytecode `ps_5_0` válido.
        unsafe {
            let bytes = std::slice::from_raw_parts(
                ps_y_blob.GetBufferPointer().cast::<u8>(),
                ps_y_blob.GetBufferSize(),
            );
            device
                .CreatePixelShader(bytes, None, Some(&mut ps_y))
                .map_err(|e| format!("CreatePixelShader(nv12_y) failed: {e}"))?;
        }
        let ps_y = ps_y.ok_or_else(|| "CreatePixelShader(nv12_y) returned null".to_string())?;

        let mut ps_uv: Option<ID3D11PixelShader> = None;
        // SAFETY: `ps_uv_blob` contiene bytecode `ps_5_0` válido.
        unsafe {
            let bytes = std::slice::from_raw_parts(
                ps_uv_blob.GetBufferPointer().cast::<u8>(),
                ps_uv_blob.GetBufferSize(),
            );
            device
                .CreatePixelShader(bytes, None, Some(&mut ps_uv))
                .map_err(|e| format!("CreatePixelShader(nv12_uv) failed: {e}"))?;
        }
        let ps_uv = ps_uv.ok_or_else(|| "CreatePixelShader(nv12_uv) returned null".to_string())?;

        let samp_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            MipLODBias: 0.0,
            MaxAnisotropy: 1,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            BorderColor: [0.0; 4],
            MinLOD: 0.0,
            MaxLOD: f32::MAX,
        };
        let mut sampler_linear: Option<ID3D11SamplerState> = None;
        // SAFETY: `samp_desc` es un POD válido para muestreo bilineal CLAMP.
        unsafe {
            device
                .CreateSamplerState(&samp_desc, Some(&mut sampler_linear))
                .map_err(|e| format!("CreateSamplerState(nv12) failed: {e}"))?;
        }
        let sampler_linear =
            sampler_linear.ok_or_else(|| "CreateSamplerState(nv12) returned null".to_string())?;

        let rast_desc = D3D11_RASTERIZER_DESC {
            FillMode: D3D11_FILL_SOLID,
            CullMode: D3D11_CULL_NONE,
            FrontCounterClockwise: false.into(),
            DepthBias: 0,
            DepthBiasClamp: 0.0,
            SlopeScaledDepthBias: 0.0,
            DepthClipEnable: true.into(),
            ScissorEnable: false.into(),
            MultisampleEnable: false.into(),
            AntialiasedLineEnable: false.into(),
        };
        let mut rasterizer: Option<ID3D11RasterizerState> = None;
        // SAFETY: `rast_desc` es un POD válido sin culling.
        unsafe {
            device
                .CreateRasterizerState(&rast_desc, Some(&mut rasterizer))
                .map_err(|e| format!("CreateRasterizerState(nv12) failed: {e}"))?;
        }
        let rasterizer =
            rasterizer.ok_or_else(|| "CreateRasterizerState(nv12) returned null".to_string())?;

        Ok(Self {
            vs,
            ps_y,
            ps_uv,
            sampler_linear,
            rasterizer,
        })
    }

    pub(crate) fn convert(
        &self,
        context: &ID3D11DeviceContext,
        bgra_srv: &ID3D11ShaderResourceView,
        dst: &Nv12RenderTarget,
    ) {
        let _ctx_lock = D3d11ContextLock::acquire(context);
        let vp_y = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: dst.width as f32,
            Height: dst.height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        let vp_uv = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: (dst.width / 2).max(1) as f32,
            Height: (dst.height / 2).max(1) as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };

        // SAFETY: Todos los shaders, RTVs y SRV pertenecen al mismo `ID3D11Device`.
        // Desvinculamos RTV/SRV antes y después para evitar conflictos de recurso simultáneo.
        unsafe {
            context.OMSetRenderTargets(None, None);
            context.PSSetShaderResources(0, Some(&[None]));
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.RSSetState(&self.rasterizer);
            context.OMSetBlendState(None, None, 0xFFFF_FFFF);
            context.VSSetShader(&self.vs, None);
            context.PSSetSamplers(0, Some(&[Some(self.sampler_linear.clone())]));

            // Pasada 1: Plano Y (luminancia BT.709 1:1).
            context.RSSetViewports(Some(&[vp_y]));
            context.OMSetRenderTargets(Some(&[Some(dst.rtv_y.clone())]), None);
            context.PSSetShader(&self.ps_y, None);
            context.PSSetShaderResources(0, Some(&[Some(bgra_srv.clone())]));
            context.Draw(3, 0);

            // Pasada 2: Plano UV (crominancia BT.709 2x2 submuestreada).
            context.RSSetViewports(Some(&[vp_uv]));
            context.OMSetRenderTargets(Some(&[Some(dst.rtv_uv.clone())]), None);
            context.PSSetShader(&self.ps_uv, None);
            context.Draw(3, 0);

            context.PSSetShaderResources(0, Some(&[None]));
            context.OMSetRenderTargets(None, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows::gpu::GpuDevice;
    use crate::windows::preview::PreviewRenderer;
    use windows::Win32::Graphics::Direct3D11::D3D11_BIND_RENDER_TARGET;

    fn create_bgra_target(
        device: &ID3D11Device,
        w: u32,
        h: u32,
    ) -> (ID3D11Texture2D, ID3D11RenderTargetView) {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        // SAFETY: `device` es COM válido; crea textura BGRA en VRAM para tests offscreen.
        unsafe {
            device
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .expect("CreateTexture2D(target)");
        }
        let tex = tex.expect("target tex");
        let mut rtv: Option<ID3D11RenderTargetView> = None;
        // SAFETY: `tex` tiene `D3D11_BIND_RENDER_TARGET`.
        unsafe {
            device
                .CreateRenderTargetView(&tex, None, Some(&mut rtv))
                .expect("CreateRenderTargetView(target)");
        }
        (tex, rtv.expect("target rtv"))
    }

    fn create_solid_bgra_texture(
        device: &ID3D11Device,
        w: u32,
        h: u32,
        bgra: [u8; 4],
    ) -> ID3D11Texture2D {
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        for chunk in pixels.as_chunks_mut::<4>().0 {
            *chunk = bgra;
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast::<c_void>(),
            SysMemPitch: w * 4,
            SysMemSlicePitch: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        // SAFETY: `device` es COM válido y `pixels` contiene exactamente `w * h * 4` bytes.
        unsafe {
            device
                .CreateTexture2D(&desc, Some(&init), Some(&mut tex))
                .expect("CreateTexture2D(solid)");
        }
        tex.expect("solid tex")
    }

    fn pixel_bgra(bytes: &[u8], w: u32, x: u32, y: u32) -> [u8; 4] {
        let off = ((y as usize) * (w as usize) + (x as usize)) * 4;
        [bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]]
    }

    fn assert_bgra_near(actual: [u8; 4], expected: [u8; 4], tol: u8, label: &str) {
        for ch in 0..4 {
            let diff = actual[ch].abs_diff(expected[ch]);
            assert!(
                diff <= tol,
                "{label}: channel {ch} mismatch: actual={actual:?} vs expected={expected:?} (diff={diff} > {tol})"
            );
        }
    }

    #[test]
    fn multi_layer_16_9_composites_gradient_desktop_and_rounded_rgba_overlay() {
        let gpu = GpuDevice::new().expect("GPU D3D11 should initialize");
        let out_w = 320u32;
        let out_h = 180u32;
        let (dst_tex, dst_rtv) = create_bgra_target(gpu.device(), out_w, out_h);

        // Textura "desktop" verde puro (BGRA: B=0, G=255, R=0, A=255), 160x90.
        let desktop_tex = create_solid_bgra_texture(gpu.device(), 160, 90, [0, 255, 0, 255]);

        // Overlay RGBA rojo puro al 50% de alpha (RGBA: R=255, G=0, B=0, A=128), 80x80.
        let ov_w = 80u32;
        let ov_h = 80u32;
        let mut ov_pixels = vec![0u8; (ov_w * ov_h * 4) as usize];
        for px in ov_pixels.as_chunks_mut::<4>().0 {
            *px = [255, 0, 0, 128];
        }
        let overlay = Arc::new(ImageLayerData {
            id: 42,
            version: 1,
            width: ov_w,
            height: ov_h,
            pixels: ov_pixels,
            premultiplied: false,
            is_bgra: false,
        });

        let layers = vec![
            // Capa 0: Degradado horizontal (angle=0): azul puro a la izquierda -> amarillo a la derecha.
            LayerSpec {
                id: 1,
                kind: LayerKind::SolidOrGradient {
                    top_left: [0.0, 0.0, 1.0, 1.0],
                    bottom_right: [1.0, 1.0, 0.0, 1.0],
                    angle_rad: 0.0,
                },
                visible: true,
                mode: CaptureScaleMode::Fit,
                use_native_size: false,
                scale_x: 1.0,
                scale_y: 1.0,
                offset_x: 0.0,
                offset_y: 0.0,
                rotation: 0.0,
                corner_radius: 0.0,
                opacity: 1.0,
                crop: [0.0; 4],
            },
            // Capa 1: Desktop verde al 50% centrado (160x90 en x=80..240, y=45..135).
            LayerSpec::desktop(
                2,
                DisplayRotation::Identity,
                CaptureTransform::uniform(CaptureScaleMode::Fit, 0.5, 0.0, 0.0),
            ),
            // Capa 2: Overlay rojo 50% alpha con esquinas redondeadas r=24 centrado (180x180 * 0.5 = 90x90 -> x=115..205, y=45..135).
            LayerSpec {
                id: 3,
                kind: LayerKind::ImageRgba(overlay),
                visible: true,
                mode: CaptureScaleMode::Fit,
                use_native_size: false,
                scale_x: 0.5,
                scale_y: 0.5,
                offset_x: 0.0,
                offset_y: 0.0,
                rotation: 0.0,
                corner_radius: 24.0,
                opacity: 1.0,
                crop: [0.0; 4],
            },
        ];

        let mut compositor = CanvasCompositor::new(gpu.device()).expect("CanvasCompositor::new");
        compositor
            .composite_layers(
                gpu.device(),
                gpu.context(),
                Some((&desktop_tex, 160, 90)),
                &dst_rtv,
                out_w,
                out_h,
                &layers,
            )
            .expect("composite_layers 16:9");

        let mut renderer = PreviewRenderer::new_offscreen(&gpu, out_w, out_h)
            .expect("PreviewRenderer::new_offscreen");
        renderer
            .stage_bgra_texture(&dst_tex, out_w, out_h)
            .expect("stage");
        let bytes = renderer.map_staged_bgra(out_w, out_h).expect("map");

        // 1) Esquina izquierda del degradado (x=2, y=10): casi azul puro (BGRA: B~253, G~2, R~2, A=255).
        assert_bgra_near(pixel_bgra(&bytes, out_w, 2, 10), [253, 2, 2, 255], 5, "gradient left");
        // 2) Esquina derecha del degradado (x=317, y=10): casi amarillo puro (BGRA: B~2, G~253, R~253, A=255).
        assert_bgra_near(pixel_bgra(&bytes, out_w, 317, 10), [2, 253, 253, 255], 5, "gradient right");
        // 3) Región del desktop fuera del overlay (x=90, y=90): verde puro (BGRA: [0, 255, 0, 255]).
        assert_bgra_near(pixel_bgra(&bytes, out_w, 90, 90), [0, 255, 0, 255], 3, "desktop pure green");
        // 4) Centro del overlay sobre desktop verde (x=160, y=90):
        //    Rojo (255,0,0) al ~50.2% alpha sobre verde (0,255,0) -> BGRA ~ [0, 127, 128, 255].
        assert_bgra_near(pixel_bgra(&bytes, out_w, 160, 90), [0, 127, 128, 255], 4, "blended center");
        // 5) Esquina recortada por corner_radius=24 del overlay (x=117, y=47):
        //    Debe verse el desktop verde sin teñir por el overlay rojo.
        assert_bgra_near(
            pixel_bgra(&bytes, out_w, 117, 47),
            [0, 255, 0, 255],
            3,
            "rounded corner reveals desktop",
        );
    }

    #[test]
    fn multi_layer_9_16_vertical_composition_renders_independently() {
        let gpu = GpuDevice::new().expect("GPU D3D11 should initialize");
        let out_w = 180u32;
        let out_h = 320u32;
        let (dst_tex, dst_rtv) = create_bgra_target(gpu.device(), out_w, out_h);

        // Desktop cian (BGRA: B=255, G=255, R=0, A=255) en 16:9 (160x90).
        let desktop_tex = create_solid_bgra_texture(gpu.device(), 160, 90, [255, 255, 0, 255]);

        let layers = vec![
            // Fondo sólido morado oscuro (RGBA: 0.2, 0.0, 0.4, 1.0 -> BGRA: [102, 0, 51, 255]).
            LayerSpec {
                id: 10,
                kind: LayerKind::SolidOrGradient {
                    top_left: [0.2, 0.0, 0.4, 1.0],
                    bottom_right: [0.2, 0.0, 0.4, 1.0],
                    angle_rad: 0.0,
                },
                visible: true,
                mode: CaptureScaleMode::Fit,
                use_native_size: false,
                scale_x: 1.0,
                scale_y: 1.0,
                offset_x: 0.0,
                offset_y: 0.0,
                rotation: 0.0,
                corner_radius: 0.0,
                opacity: 1.0,
                crop: [0.0; 4],
            },
            // Desktop 16:9 en Fit centrado verticalmente: 180x101 -> y=109..210.
            LayerSpec::desktop(11, DisplayRotation::Identity, CaptureTransform::default()),
        ];

        let mut compositor = CanvasCompositor::new(gpu.device()).expect("CanvasCompositor::new");
        compositor
            .composite_layers(
                gpu.device(),
                gpu.context(),
                Some((&desktop_tex, 160, 90)),
                &dst_rtv,
                out_w,
                out_h,
                &layers,
            )
            .expect("composite_layers 9:16");

        let mut renderer = PreviewRenderer::new_offscreen(&gpu, out_w, out_h)
            .expect("PreviewRenderer::new_offscreen");
        renderer
            .stage_bgra_texture(&dst_tex, out_w, out_h)
            .expect("stage");
        let bytes = renderer.map_staged_bgra(out_w, out_h).expect("map");

        // Banda superior (y=30) y banda inferior (y=290) muestran el fondo morado.
        assert_bgra_near(pixel_bgra(&bytes, out_w, 90, 30), [102, 0, 51, 255], 3, "vertical top bg");
        assert_bgra_near(pixel_bgra(&bytes, out_w, 90, 290), [102, 0, 51, 255], 3, "vertical bottom bg");
        // Centro (y=160) muestra el desktop cian.
        assert_bgra_near(pixel_bgra(&bytes, out_w, 90, 160), [255, 255, 0, 255], 3, "vertical center desktop");
    }

    #[test]
    fn image_cache_reuses_updates_on_version_prunes_and_respects_visibility() {
        let gpu = GpuDevice::new().expect("GPU D3D11 should initialize");
        let out_w = 64u32;
        let out_h = 64u32;
        let (dst_tex, dst_rtv) = create_bgra_target(gpu.device(), out_w, out_h);
        let mut compositor = CanvasCompositor::new(gpu.device()).expect("CanvasCompositor::new");
        let mut renderer = PreviewRenderer::new_offscreen(&gpu, out_w, out_h)
            .expect("PreviewRenderer::new_offscreen");

        let make_img = |id: u64, version: u64, rgba: [u8; 4]| -> Arc<ImageLayerData> {
            let mut pixels = vec![0u8; 16 * 16 * 4];
            for px in pixels.as_chunks_mut::<4>().0 {
                *px = rgba;
            }
            Arc::new(ImageLayerData {
                id,
                version,
                width: 16,
                height: 16,
                pixels,
                premultiplied: false,
                is_bgra: false,
            })
        };

        let make_layer = |id: u64, img: Arc<ImageLayerData>, visible: bool| LayerSpec {
            id,
            kind: LayerKind::ImageRgba(img),
            visible,
            mode: CaptureScaleMode::Fit,
            use_native_size: false,
            scale_x: 1.0,
            scale_y: 1.0,
            offset_x: 0.0,
            offset_y: 0.0,
            rotation: 0.0,
            corner_radius: 0.0,
            opacity: 1.0,
            crop: [0.0; 4],
        };

        // 1) Subir dos imágenes (ID 100 rojo v1, ID 200 azul v1).
        let img1_v1 = make_img(100, 1, [255, 0, 0, 255]);
        let img2_v1 = make_img(200, 1, [0, 0, 255, 255]);
        compositor
            .composite_layers(
                gpu.device(),
                gpu.context(),
                None,
                &dst_rtv,
                out_w,
                out_h,
                &[make_layer(1, img1_v1.clone(), true), make_layer(2, img2_v1.clone(), true)],
            )
            .expect("pass 1");
        assert_eq!(compositor.cached_image_count(), 2);

        // 2) Reutilizar caché con misma versión (sin re-subir) y comprobar que se dibuja azul encima.
        compositor
            .composite_layers(
                gpu.device(),
                gpu.context(),
                None,
                &dst_rtv,
                out_w,
                out_h,
                &[make_layer(1, img1_v1.clone(), true), make_layer(2, img2_v1.clone(), true)],
            )
            .expect("pass 2 reuse");
        assert_eq!(compositor.cached_image_count(), 2);
        renderer.stage_bgra_texture(&dst_tex, out_w, out_h).expect("stage 2");
        let bytes = renderer.map_staged_bgra(out_w, out_h).expect("map 2");
        assert_bgra_near(pixel_bgra(&bytes, out_w, 32, 32), [255, 0, 0, 255], 2, "top layer blue");

        // 3) Actualizar versión de ID 100 a verde (v2) y ocultar ID 200 (visible = false).
        let img1_v2 = make_img(100, 2, [0, 255, 0, 255]);
        compositor
            .composite_layers(
                gpu.device(),
                gpu.context(),
                None,
                &dst_rtv,
                out_w,
                out_h,
                &[make_layer(1, img1_v2.clone(), true), make_layer(2, img2_v1, false)],
            )
            .expect("pass 3 version update + invisible");
        assert_eq!(compositor.cached_image_count(), 2);
        renderer.stage_bgra_texture(&dst_tex, out_w, out_h).expect("stage 3");
        let bytes = renderer.map_staged_bgra(out_w, out_h).expect("map 3");
        assert_bgra_near(pixel_bgra(&bytes, out_w, 32, 32), [0, 255, 0, 255], 2, "v2 green visible");

        // 4) Eliminar ID 200 de la lista -> debe podarse de la caché (count == 1).
        compositor
            .composite_layers(
                gpu.device(),
                gpu.context(),
                None,
                &dst_rtv,
                out_w,
                out_h,
                &[make_layer(1, img1_v2, false)],
            )
            .expect("pass 4 prune + all hidden");
        assert_eq!(compositor.cached_image_count(), 1);
        renderer.stage_bgra_texture(&dst_tex, out_w, out_h).expect("stage 4");
        let bytes = renderer.map_staged_bgra(out_w, out_h).expect("map 4");
        // Todas las capas ocultas -> fondo #0D0F14 (BGRA: [20, 15, 13, 255]).
        assert_bgra_near(pixel_bgra(&bytes, out_w, 32, 32), [20, 15, 13, 255], 2, "all hidden bg");
    }
}
