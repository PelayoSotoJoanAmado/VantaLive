// SPDX-License-Identifier: GPL-3.0-only
//! Renderizador GPU zero-copy de frames NV12 (`ID3D11Texture2D` → `IDXGISwapChain1` /
//! target offscreen BGRA) y puente thread-safe `PreviewFrameSlot` entre el hilo de
//! captura/encoding y el hilo de ventana Win32.

use super::compositor::D3d11ContextLock;
use super::gpu::{AdapterInfo, GpuDevice};
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::{DXGI_STATUS_OCCLUDED, HWND};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D11_SRV_DIMENSION_TEXTURE2D, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_BUFFER_DESC, D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_READ, D3D11_CULL_NONE,
    D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_RASTERIZER_DESC, D3D11_RESOURCE_MISC_SHARED, D3D11_SAMPLER_DESC,
    D3D11_SHADER_RESOURCE_VIEW_DESC,
    D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_SUBRESOURCE_DATA, D3D11_TEX2D_SRV,
    D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    D3D11_VIEWPORT, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11PixelShader, ID3D11RasterizerState, ID3D11RenderTargetView, ID3D11SamplerState,
    ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_R8_UNORM,
    DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_WAS_STILL_DRAWING, DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIAdapter, IDXGIDevice, IDXGIFactory2, IDXGIResource,
    IDXGISwapChain1,
};
use windows::core::{Interface, PCSTR};

/// Color de fondo / letterbox (`#0D0F14`) en RGBA normalizado para `ClearRenderTargetView`.
const CLEAR_COLOR_RGBA: [f32; 4] = [13.0 / 255.0, 15.0 / 255.0, 20.0 / 255.0, 1.0];

const PREVIEW_HLSL: &str = r#"
Texture2D<float> y_tex : register(t0);
Texture2D<float2> uv_tex : register(t1);
Texture2D<float4> bgra_tex : register(t2);
SamplerState lin_sampler : register(s0);

cbuffer PreviewParams : register(b0) {
    uint full_range;
    float inv_dst_w;
    float inv_dst_h;
    float _pad;
};

struct VsOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VsOut vs_main(uint vid : SV_VertexID) {
    VsOut o;
    float2 p = float2((vid << 1) & 2, vid & 2);
    o.pos = float4(p * 2.0 - 1.0, 0.0, 1.0);
    o.uv = float2(p.x, 1.0 - p.y);
    return o;
}

float4 ps_main(VsOut i) : SV_Target {
    float y_raw = y_tex.Sample(lin_sampler, i.uv);
    float2 uv_raw = uv_tex.Sample(lin_sampler, i.uv);
    float y;
    float u;
    float v;
    if (full_range != 0u) {
        y = y_raw;
        u = uv_raw.x - (128.0 / 255.0);
        v = uv_raw.y - (128.0 / 255.0);
    } else {
        y = (y_raw - (16.0 / 255.0)) * (255.0 / 219.0);
        u = (uv_raw.x - (128.0 / 255.0)) * (255.0 / 224.0);
        v = (uv_raw.y - (128.0 / 255.0)) * (255.0 / 224.0);
    }
    float r = y + 1.5748 * v;
    float g = y - 0.187324 * u - 0.468124 * v;
    float b = y + 1.8556 * u;
    return float4(saturate(float3(r, g, b)), 1.0);
}

// Filtro bicúbico Catmull-Rom nítido (5 muestras bilineales hardware) para texto/código sin blur.
float4 ps_bgra(VsOut i) : SV_Target {
    uint sw_u, sh_u;
    bgra_tex.GetDimensions(sw_u, sh_u);
    float2 tex_size = max(float2(sw_u, sh_u), float2(1.0, 1.0));
    float2 inv_size = 1.0 / tex_size;

    float2 sample_pos = i.uv * tex_size;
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
    result += bgra_tex.SampleLevel(lin_sampler, float2(tc12.x, tc0.y), 0) * (w12.x * w0.y);
    result += bgra_tex.SampleLevel(lin_sampler, float2(tc0.x, tc12.y), 0) * (w0.x * w12.y);
    result += bgra_tex.SampleLevel(lin_sampler, float2(tc12.x, tc12.y), 0) * (w12.x * w12.y);
    result += bgra_tex.SampleLevel(lin_sampler, float2(tc3.x, tc12.y), 0) * (w3.x * w12.y);
    result += bgra_tex.SampleLevel(lin_sampler, float2(tc12.x, tc3.y), 0) * (w12.x * w3.y);

    float weight_sum = (w12.x * w0.y) + (w0.x * w12.y) + (w12.x * w12.y)
                     + (w3.x * w12.y) + (w12.x * w3.y);
    return float4(saturate((result / max(weight_sum, 1e-5)).rgb), 1.0);
}
"#;

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct PreviewCbData {
    full_range: u32,
    inv_dst_w: f32,
    inv_dst_h: f32,
    _pad: f32,
}

/// Descriptor seguro de una textura BGRA (`B8G8R8A8_UNORM`) compartida por DXGI en VRAM
/// para renderizar zero-copy en otro dispositivo D3D11 (p. ej. GPUI `PaintSurface`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SharedDxgiPreview {
    /// Valor numérico del `HANDLE` DXGI (`IDXGIResource::GetSharedHandle`).
    pub handle: usize,
    pub width: u32,
    pub height: u32,
    pub frame_seq: u64,
}

/// Crea una textura BGRA `B8G8R8A8_UNORM` en VRAM intentando habilitar `D3D11_RESOURCE_MISC_SHARED`
/// para compartirla zero-copy entre dispositivos D3D11. Si el adaptador no soporta recursos
/// compartidos, degrada limpiamente a una textura local (`MiscFlags = 0`, `handle = None`).
fn create_bgra_preview_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<(ID3D11Texture2D, Option<usize>), String> {
    let shared_desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: D3D11_RESOURCE_MISC_SHARED.0 as u32,
    };
    let mut shared_tex: Option<ID3D11Texture2D> = None;
    // SAFETY: `device` es COM válido; `shared_desc` describe una textura BGRA compartible en VRAM.
    let shared_res = unsafe { device.CreateTexture2D(&shared_desc, None, Some(&mut shared_tex)) };
    if let Ok(()) = shared_res
        && let Some(tex) = shared_tex
    {
        if let Ok(dxgi_res) = tex.cast::<IDXGIResource>() {
            // SAFETY: `dxgi_res` proviene de una textura creada con `D3D11_RESOURCE_MISC_SHARED`.
            match unsafe { dxgi_res.GetSharedHandle() } {
                Ok(handle) if !handle.is_invalid() && !handle.0.is_null() => {
                    return Ok((tex, Some(handle.0 as usize)));
                }
                Ok(_) => {
                    log::warn!(
                        "PreviewFrameSlot: GetSharedHandle returned null for {}x{}; falling back to CPU preview",
                        width,
                        height
                    );
                }
                Err(err) => {
                    log::warn!(
                        "PreviewFrameSlot: GetSharedHandle failed ({err}); falling back to CPU preview"
                    );
                }
            }
        }
    } else if let Err(err) = shared_res {
        log::warn!(
            "PreviewFrameSlot: CreateTexture2D(MISC_SHARED) failed ({err}); falling back to CPU preview"
        );
    }

    let fallback_desc = D3D11_TEXTURE2D_DESC {
        MiscFlags: 0,
        ..shared_desc
    };
    let mut fallback_tex: Option<ID3D11Texture2D> = None;
    // SAFETY: `device` es COM válido; `fallback_desc` describe una textura BGRA local en VRAM.
    unsafe {
        device
            .CreateTexture2D(&fallback_desc, None, Some(&mut fallback_tex))
            .map_err(|e| format!("CreateTexture2D(PreviewFrameSlot BGRA) failed: {e}"))?;
    }
    let tex = fallback_tex
        .ok_or_else(|| "CreateTexture2D(PreviewFrameSlot BGRA) returned null".to_string())?;
    Ok((tex, None))
}

struct PreviewSlotState {
    texture: Option<ID3D11Texture2D>,
    tex_size: Option<(u32, u32)>,
    bgra_texture: Option<ID3D11Texture2D>,
    bgra_size: Option<(u32, u32)>,
    bgra_shared_handle: Option<usize>,
    has_frame: bool,
}

struct PreviewSlotInner {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    adapter_info: AdapterInfo,
    state: Mutex<PreviewSlotState>,
    frame_seq: AtomicU64,
}

// SAFETY: `ID3D11Device`, `ID3D11DeviceContext` e `ID3D11Texture2D` son objetos COM con
// conteo de referencias atómico (`AddRef`/`Release`). `GpuDevice::new()` y
// `PreviewFrameSlot::new()` activan `ID3D11Multithread::SetMultithreadProtected(true)` para
// serializar llamadas al contexto inmediato entre hilos, y todo acceso a la textura NV12
// compartida está protegido por `std::sync::Mutex`.
unsafe impl Send for PreviewSlotInner {}

// SAFETY: Véase la justificación de `Send` arriba; el estado mutable compartido está
// protegido por `Mutex` o `AtomicU64`, y `render_into` libera el `Mutex` antes de `present`.
unsafe impl Sync for PreviewSlotInner {}

/// Puente seguro y compartible entre hilos para entregar frames NV12 en VRAM desde el
/// hilo de captura/encoding al hilo Win32 del preview sin exponer tipos `windows::*`.
#[derive(Clone)]
pub struct PreviewFrameSlot {
    inner: Arc<PreviewSlotInner>,
}

impl PreviewFrameSlot {
    pub fn new(gpu: &GpuDevice) -> Self {
        if let Ok(mt) = gpu.device().cast::<ID3D11Multithread>() {
            // SAFETY: `mt` es un `ID3D11Multithread` válido obtenido del dispositivo D3D11.
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        Self {
            inner: Arc::new(PreviewSlotInner {
                device: gpu.device().clone(),
                context: gpu.context().clone(),
                adapter_info: gpu.info().clone(),
                state: Mutex::new(PreviewSlotState {
                    texture: None,
                    tex_size: None,
                    bgra_texture: None,
                    bgra_size: None,
                    bgra_shared_handle: None,
                    has_frame: false,
                }),
                frame_seq: AtomicU64::new(0),
            }),
        }
    }

    pub fn adapter_info(&self) -> &AdapterInfo {
        &self.inner.adapter_info
    }

    pub fn frame_seq(&self) -> u64 {
        self.inner.frame_seq.load(Ordering::Acquire)
    }

    pub fn has_frame(&self) -> bool {
        let guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.has_frame
    }

    pub fn frame_size(&self) -> Option<(u32, u32)> {
        let guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.has_frame {
            guard.tex_size.or(guard.bgra_size)
        } else {
            None
        }
    }

    /// Devuelve el descriptor del `HANDLE` DXGI compartido si existe un frame BGRA válido
    /// en VRAM y el adaptador soporta `D3D11_RESOURCE_MISC_SHARED`.
    pub fn shared_bgra_preview(&self) -> Option<SharedDxgiPreview> {
        let guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.has_frame {
            return None;
        }
        let handle = guard.bgra_shared_handle?;
        let (width, height) = guard.bgra_size?;
        Some(SharedDxgiPreview {
            handle,
            width,
            height,
            frame_seq: self.frame_seq(),
        })
    }

    pub fn clear(&self) {
        let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.has_frame = false;
        guard.tex_size = None;
        guard.texture = None;
        guard.bgra_size = None;
        guard.bgra_texture = None;
        guard.bgra_shared_handle = None;
    }

    /// Copia `src` (`DXGI_FORMAT_NV12`, `D3D11_USAGE_DEFAULT`) a la textura NV12 interna
    /// (`D3D11_BIND_SHADER_RESOURCE`) en VRAM mediante `CopyResource` e incrementa `frame_seq`.
    pub fn update_from_texture(&self, src: &ID3D11Texture2D) -> Result<(), String> {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `src` es una textura D3D11 válida y `src_desc` es memoria escribible de salida.
        unsafe {
            src.GetDesc(&mut src_desc);
        }
        if src_desc.Format != DXGI_FORMAT_NV12 {
            return Err(format!(
                "PreviewFrameSlot::update_from_texture expected DXGI_FORMAT_NV12, got {:?}",
                src_desc.Format
            ));
        }
        if src_desc.Width < 2 || src_desc.Height < 2 {
            return Err(format!(
                "PreviewFrameSlot::update_from_texture invalid dimensions {}x{}",
                src_desc.Width, src_desc.Height
            ));
        }

        let dims = (src_desc.Width, src_desc.Height);
        let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let needs_alloc = guard.texture.is_none() || guard.tex_size != Some(dims);
        if needs_alloc {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: src_desc.Width,
                Height: src_desc.Height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut dst: Option<ID3D11Texture2D> = None;
            // SAFETY: `self.inner.device` es COM válido; `desc` describe una textura NV12 en VRAM.
            unsafe {
                self.inner
                    .device
                    .CreateTexture2D(&desc, None, Some(&mut dst))
                    .map_err(|e| format!("CreateTexture2D(PreviewFrameSlot NV12) failed: {e}"))?;
            }
            guard.texture =
                Some(dst.ok_or_else(|| "CreateTexture2D(PreviewFrameSlot NV12) returned null".to_string())?);
            guard.tex_size = Some(dims);
        }

        if let Some(dst) = guard.texture.as_ref() {
            // SAFETY: Ambas texturas pertenecen al mismo `ID3D11Device`, tienen formato NV12 y
            // dimensiones idénticas, y el contexto está protegido por `ID3D11Multithread` + `Mutex`.
            unsafe {
                self.inner.context.CopyResource(dst, src);
            }
        }
        guard.bgra_texture = None;
        guard.bgra_size = None;
        guard.bgra_shared_handle = None;
        guard.has_frame = true;
        self.inner.frame_seq.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Actualiza atómicamente en VRAM tanto la textura NV12 (para swapchain Win32) como la
    /// textura BGRA a resolución completa del lienzo (sin submuestreo 4:2:0, para preview
    /// nítido en GPUI), incrementando `frame_seq` una sola vez.
    pub fn update_from_nv12_and_bgra(
        &self,
        nv12_src: &ID3D11Texture2D,
        bgra_src: &ID3D11Texture2D,
    ) -> Result<(), String> {
        let mut nv12_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `nv12_src` es una textura D3D11 válida y `nv12_desc` es memoria escribible.
        unsafe {
            nv12_src.GetDesc(&mut nv12_desc);
        }
        if nv12_desc.Format != DXGI_FORMAT_NV12 {
            return Err(format!(
                "PreviewFrameSlot::update_from_nv12_and_bgra expected NV12, got {:?}",
                nv12_desc.Format
            ));
        }
        if nv12_desc.Width < 2 || nv12_desc.Height < 2 {
            return Err(format!(
                "PreviewFrameSlot::update_from_nv12_and_bgra invalid NV12 dimensions {}x{}",
                nv12_desc.Width, nv12_desc.Height
            ));
        }

        let mut bgra_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `bgra_src` es una textura D3D11 válida y `bgra_desc` es memoria escribible.
        unsafe {
            bgra_src.GetDesc(&mut bgra_desc);
        }
        if bgra_desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return Err(format!(
                "PreviewFrameSlot::update_from_nv12_and_bgra expected BGRA, got {:?}",
                bgra_desc.Format
            ));
        }
        if bgra_desc.Width < 2 || bgra_desc.Height < 2 {
            return Err(format!(
                "PreviewFrameSlot::update_from_nv12_and_bgra invalid BGRA dimensions {}x{}",
                bgra_desc.Width, bgra_desc.Height
            ));
        }

        let nv12_dims = (nv12_desc.Width, nv12_desc.Height);
        let bgra_dims = (bgra_desc.Width, bgra_desc.Height);
        let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());

        if guard.texture.is_none() || guard.tex_size != Some(nv12_dims) {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: nv12_desc.Width,
                Height: nv12_desc.Height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut dst: Option<ID3D11Texture2D> = None;
            // SAFETY: `self.inner.device` es COM válido; `desc` describe una textura NV12 en VRAM.
            unsafe {
                self.inner
                    .device
                    .CreateTexture2D(&desc, None, Some(&mut dst))
                    .map_err(|e| format!("CreateTexture2D(PreviewFrameSlot NV12) failed: {e}"))?;
            }
            guard.texture = Some(
                dst.ok_or_else(|| "CreateTexture2D(PreviewFrameSlot NV12) returned null".to_string())?,
            );
            guard.tex_size = Some(nv12_dims);
        }

        if guard.bgra_texture.is_none() || guard.bgra_size != Some(bgra_dims) {
            let (tex, shared_handle) =
                create_bgra_preview_texture(&self.inner.device, bgra_desc.Width, bgra_desc.Height)?;
            guard.bgra_texture = Some(tex);
            guard.bgra_size = Some(bgra_dims);
            guard.bgra_shared_handle = shared_handle;
        }

        if let Some(dst) = guard.texture.as_ref() {
            // SAFETY: Ambas texturas pertenecen al mismo `ID3D11Device`, tienen formato NV12 y
            // dimensiones idénticas, y el contexto está protegido por `ID3D11Multithread` + `Mutex`.
            unsafe {
                self.inner.context.CopyResource(dst, nv12_src);
            }
        }
        if let Some(dst) = guard.bgra_texture.as_ref() {
            // SAFETY: Ambas texturas pertenecen al mismo `ID3D11Device`, tienen formato BGRA y
            // dimensiones idénticas, y el contexto está protegido por `ID3D11Multithread` + `Mutex`.
            unsafe {
                self.inner.context.CopyResource(dst, bgra_src);
            }
            if guard.bgra_shared_handle.is_some() {
                // SAFETY: `Flush` envía la copia en VRAM al scheduler GPU para que otro
                // dispositivo D3D11 (GPUI `OpenSharedResource`) vea el frame actualizado sin stalls.
                unsafe {
                    self.inner.context.Flush();
                }
            }
        }
        guard.has_frame = true;
        self.inner.frame_seq.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Copia `bgra_src` (`DXGI_FORMAT_B8G8R8A8_UNORM`) a `guard.bgra_texture` en VRAM,
    /// marca `has_frame = true` e incrementa `frame_seq` (útil para lienzos BGRA como el vertical 9:16).
    pub fn update_from_bgra(&self, bgra_src: &ID3D11Texture2D) -> Result<(), String> {
        let mut bgra_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `bgra_src` es una textura D3D11 válida y `bgra_desc` es memoria escribible.
        unsafe {
            bgra_src.GetDesc(&mut bgra_desc);
        }
        if bgra_desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return Err(format!(
                "PreviewFrameSlot::update_from_bgra expected DXGI_FORMAT_B8G8R8A8_UNORM, got {:?}",
                bgra_desc.Format
            ));
        }
        if bgra_desc.Width < 2 || bgra_desc.Height < 2 {
            return Err(format!(
                "PreviewFrameSlot::update_from_bgra invalid dimensions {}x{}",
                bgra_desc.Width, bgra_desc.Height
            ));
        }

        let bgra_dims = (bgra_desc.Width, bgra_desc.Height);
        let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());

        if guard.bgra_texture.is_none() || guard.bgra_size != Some(bgra_dims) {
            let (tex, shared_handle) =
                create_bgra_preview_texture(&self.inner.device, bgra_desc.Width, bgra_desc.Height)?;
            guard.bgra_texture = Some(tex);
            guard.bgra_size = Some(bgra_dims);
            guard.bgra_shared_handle = shared_handle;
        }

        if let Some(dst) = guard.bgra_texture.as_ref() {
            // SAFETY: Ambas texturas pertenecen al mismo `ID3D11Device`, tienen formato BGRA y
            // dimensiones idénticas, y el contexto está protegido por `ID3D11Multithread` + `Mutex`.
            unsafe {
                self.inner.context.CopyResource(dst, bgra_src);
            }
            if guard.bgra_shared_handle.is_some() {
                // SAFETY: `Flush` envía la copia en VRAM al scheduler GPU para visibilidad cross-device.
                unsafe {
                    self.inner.context.Flush();
                }
            }
        }
        guard.texture = None;
        guard.tex_size = None;
        guard.has_frame = true;
        self.inner.frame_seq.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Crea un renderizador offscreen BGRA (`DXGI_FORMAT_B8G8R8A8_UNORM`) asociado al
    /// mismo `ID3D11Device` de este `PreviewFrameSlot` para lectura ligera en hilo dedicado.
    pub fn create_offscreen_renderer(
        &self,
        width: u32,
        height: u32,
    ) -> Result<PreviewRenderer, String> {
        PreviewRenderer::from_device_offscreen(
            self.inner.device.clone(),
            self.inner.context.clone(),
            width,
            height,
        )
    }

    /// Lee el último frame en formato BGRA para la UI GPUI.
    ///
    /// Si existe una textura BGRA directa en VRAM (antes de la submuestra 4:2:0, a resolución
    /// completa del lienzo hasta `1920x1080`), la copia directamente a staging dentro del
    /// `Mutex` y ejecuta `Map`/lectura fuera del `Mutex` para preservar máxima nitidez de texto
    /// y código sin bloquear nunca el hilo de captura/grabación.
    /// Si sólo hay textura NV12 disponible, usa la ruta de shader BT.709 en `renderer`.
    pub fn read_bgra(
        &self,
        renderer: &mut PreviewRenderer,
    ) -> Result<Option<(u32, u32, Vec<u8>)>, String> {
        self.read_bgra_for_size(renderer, 0, 0)
    }

    /// Lee el último frame BGRA adaptado al tamaño físico del viewport (`target_w x target_h`).
    ///
    /// - Si `target_w == 0 || target_h == 0` o el tamaño pedido es `>=` al lienzo BGRA nativo,
    ///   hace lectura directa 1:1 bit-exacta sin submuestra 4:2:0.
    /// - Si el viewport físico es menor que el lienzo BGRA (ventana normal), aplica un filtro
    ///   supersampleado 4-tap en GPU para entregar 1:1 píxeles físicos nítidos sin aliasing.
    pub fn read_bgra_for_size(
        &self,
        renderer: &mut PreviewRenderer,
        target_w: u32,
        target_h: u32,
    ) -> Result<Option<(u32, u32, Vec<u8>)>, String> {
        let direct_dims = {
            let guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.has_frame {
                return Ok(None);
            }
            if let (Some(bgra_tex), Some((bw, bh))) = (guard.bgra_texture.as_ref(), guard.bgra_size) {
                let downscale = target_w >= 2
                    && target_h >= 2
                    && (target_w < bw || target_h < bh);
                if downscale {
                    let rw = target_w.min(bw).max(2);
                    let rh = target_h.min(bh).max(2);
                    renderer.resize(rw, rh)?;
                    renderer.draw_bgra(bgra_tex)?;
                    None
                } else {
                    renderer.stage_bgra_texture(bgra_tex, bw, bh)?;
                    Some((bw, bh))
                }
            } else if let Some(nv12_tex) = guard.texture.as_ref() {
                renderer.draw_nv12(nv12_tex)?;
                None
            } else {
                return Ok(None);
            }
        };

        if let Some((w, h)) = direct_dims {
            let bytes = renderer.map_staged_bgra(w, h)?;
            Ok(Some((w, h, bytes)))
        } else {
            let (w, h) = renderer.size();
            let bytes = renderer.readback_bgra_current()?;
            Ok(Some((w, h, bytes)))
        }
    }

    #[allow(dead_code)] // Consumed by `windows::window` in Milestone 2.
    pub(crate) fn create_preview_renderer(
        &self,
        hwnd: HWND,
        width: u32,
        height: u32,
    ) -> Result<PreviewRenderer, String> {
        PreviewRenderer::from_device_hwnd(
            self.inner.device.clone(),
            self.inner.context.clone(),
            hwnd,
            width,
            height,
        )
    }

    /// Bloquea el `Mutex` interno ÚNICAMENTE durante `renderer.draw_nv12(tex)`, libera el
    /// `Mutex` y después llama a `renderer.present()` fuera del `Mutex` para que el VSync
    /// de `Present(1, 0)` nunca bloquee `update_from_texture`.
    #[allow(dead_code)] // Consumed by `windows::window` in Milestone 2.
    pub(crate) fn render_into(&self, renderer: &mut PreviewRenderer) -> Result<bool, String> {
        let drew = {
            let guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.has_frame {
                false
            } else if let Some(tex) = guard.texture.as_ref() {
                renderer.draw_nv12(tex)?;
                true
            } else {
                false
            }
        };
        if drew {
            renderer.present()?;
        }
        Ok(drew)
    }
}

/// Renderizador GPU D3D11 que convierte NV12 (`R8_UNORM` + `R8G8_UNORM`) a BGRA en
/// un `IDXGISwapChain1` (`FLIP_DISCARD`) o en una textura offscreen para pruebas.
pub struct PreviewRenderer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    swapchain: Option<IDXGISwapChain1>,
    offscreen_tex: Option<ID3D11Texture2D>,
    staging_tex: Option<ID3D11Texture2D>,
    staging_size: Option<(u32, u32)>,
    rtv: Option<ID3D11RenderTargetView>,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    ps_bgra: ID3D11PixelShader,
    rasterizer: ID3D11RasterizerState,
    sampler: ID3D11SamplerState,
    cb: ID3D11Buffer,
    cached_srvs: Option<(ID3D11Texture2D, ID3D11ShaderResourceView, ID3D11ShaderResourceView)>,
    cached_bgra_srv: Option<(ID3D11Texture2D, ID3D11ShaderResourceView)>,
    width: u32,
    height: u32,
    full_range: bool,
}

impl PreviewRenderer {
    /// Crea un renderizador respaldado por `IDXGISwapChain1` (`DXGI_SWAP_EFFECT_FLIP_DISCARD`,
    /// `DXGI_FORMAT_B8G8R8A8_UNORM`, 2 buffers) enlazado a `hwnd`.
    pub fn for_hwnd(gpu: &GpuDevice, hwnd: HWND, width: u32, height: u32) -> Result<Self, String> {
        Self::from_device_hwnd(
            gpu.device().clone(),
            gpu.context().clone(),
            hwnd,
            width,
            height,
        )
    }

    /// Constructor interno compartido por `for_hwnd` y `PreviewFrameSlot::create_preview_renderer`.
    pub(crate) fn from_device_hwnd(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        hwnd: HWND,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        if hwnd.is_invalid() {
            return Err("PreviewRenderer::from_device_hwnd received invalid HWND".to_string());
        }
        let width = width.max(1);
        let height = height.max(1);

        let dxgi_device: IDXGIDevice = device
            .cast()
            .map_err(|e| format!("ID3D11Device -> IDXGIDevice failed: {e}"))?;
        // SAFETY: `dxgi_device` es un puntero COM válido.
        let adapter: IDXGIAdapter = unsafe {
            dxgi_device
                .GetAdapter()
                .map_err(|e| format!("IDXGIDevice::GetAdapter failed: {e}"))?
        };
        // SAFETY: `adapter` es un `IDXGIAdapter` válido cuyo padre es `IDXGIFactory2`.
        let factory: IDXGIFactory2 = unsafe {
            adapter
                .GetParent()
                .map_err(|e| format!("IDXGIAdapter::GetParent(IDXGIFactory2) failed: {e}"))?
        };

        let sc_desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width,
            Height: height,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: 0,
        };

        // SAFETY: `device` y `hwnd` son válidos durante la creación del swapchain.
        let swapchain = unsafe {
            factory
                .CreateSwapChainForHwnd(&device, hwnd, &sc_desc, None, None)
                .map_err(|e| format!("IDXGIFactory2::CreateSwapChainForHwnd failed: {e}"))?
        };

        // No fatal: los HWNDs hijos pueden rechazar o ignorar `MakeWindowAssociation`.
        // SAFETY: `factory` y `hwnd` son válidos; el resultado se ignora deliberadamente.
        unsafe {
            let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
        }

        let rtv = create_swapchain_rtv(&device, &swapchain)?;
        let (vs, ps, ps_bgra, rasterizer, sampler, cb) = create_pipeline_objects(&device)?;

        Ok(Self {
            device,
            context,
            swapchain: Some(swapchain),
            offscreen_tex: None,
            staging_tex: None,
            staging_size: None,
            rtv: Some(rtv),
            vs,
            ps,
            ps_bgra,
            rasterizer,
            sampler,
            cb,
            cached_srvs: None,
            cached_bgra_srv: None,
            width,
            height,
            full_range: false,
        })
    }

    /// Crea un renderizador offscreen BGRA (`DXGI_FORMAT_B8G8R8A8_UNORM`,
    /// `D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE`) para pruebas deterministas
    /// y preview ligero en GPUI.
    pub fn new_offscreen(gpu: &GpuDevice, width: u32, height: u32) -> Result<Self, String> {
        Self::from_device_offscreen(
            gpu.device().clone(),
            gpu.context().clone(),
            width,
            height,
        )
    }

    pub(crate) fn from_device_offscreen(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        let width = width.max(1);
        let height = height.max(1);

        let (offscreen_tex, rtv) = create_offscreen_target(&device, width, height)?;
        let (vs, ps, ps_bgra, rasterizer, sampler, cb) = create_pipeline_objects(&device)?;

        Ok(Self {
            device,
            context,
            swapchain: None,
            offscreen_tex: Some(offscreen_tex),
            staging_tex: None,
            staging_size: None,
            rtv: Some(rtv),
            vs,
            ps,
            ps_bgra,
            rasterizer,
            sampler,
            cb,
            cached_srvs: None,
            cached_bgra_srv: None,
            width,
            height,
            full_range: false,
        })
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn set_full_range(&mut self, full_range: bool) -> Result<(), String> {
        self.full_range = full_range;
        self.update_cb();
        Ok(())
    }

    fn update_cb(&self) {
        let data = PreviewCbData {
            full_range: u32::from(self.full_range),
            inv_dst_w: 1.0 / (self.width.max(1) as f32),
            inv_dst_h: 1.0 / (self.height.max(1) as f32),
            _pad: 0.0,
        };
        // SAFETY: `self.cb` es un constant buffer de 16 bytes válido y `data` tiene
        // exactamente `size_of::<PreviewCbData>() == 16` bytes legibles durante la llamada.
        unsafe {
            self.context.UpdateSubresource(
                &self.cb,
                0,
                None,
                (&data as *const PreviewCbData).cast::<c_void>(),
                0,
                0,
            );
        }
    }

    /// Redimensiona el backbuffer del swapchain (soltando `rtv` y desvinculando OM targets)
    /// o recrea la textura offscreen BGRA. Las dimensiones se acotan a `>= 1`.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), String> {
        let width = width.max(1);
        let height = height.max(1);
        if self.width == width && self.height == height {
            return Ok(());
        }

        // SAFETY: Desvinculamos render targets antes de soltar `rtv` y redimensionar buffers.
        unsafe {
            self.context.OMSetRenderTargets(None, None);
        }
        self.rtv = None;

        if let Some(swapchain) = self.swapchain.as_ref() {
            // SAFETY: Todas las referencias al backbuffer (`rtv`) se han liberado arriba.
            unsafe {
                swapchain
                    .ResizeBuffers(0, width, height, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))
                    .map_err(|e| format!("IDXGISwapChain1::ResizeBuffers({width}x{height}) failed: {e}"))?;
            }
            let rtv = create_swapchain_rtv(&self.device, swapchain)?;
            self.rtv = Some(rtv);
        } else {
            self.offscreen_tex = None;
            let (tex, rtv) = create_offscreen_target(&self.device, width, height)?;
            self.offscreen_tex = Some(tex);
            self.rtv = Some(rtv);
        }

        self.staging_tex = None;
        self.staging_size = None;
        self.width = width;
        self.height = height;
        self.update_cb();
        Ok(())
    }

    /// Dibuja en GPU una textura `DXGI_FORMAT_B8G8R8A8_UNORM` con filtrado supersampleado 4-tap
    /// preservando relación de aspecto en el target actual (nítido al reducir 1080p a ventana).
    pub fn draw_bgra(&mut self, bgra_tex: &ID3D11Texture2D) -> Result<(), String> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `bgra_tex` es un objeto `ID3D11Texture2D` válido y `desc` es escribible.
        unsafe {
            bgra_tex.GetDesc(&mut desc);
        }
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM || desc.Width == 0 || desc.Height == 0 {
            return Err(format!(
                "PreviewRenderer::draw_bgra invalid texture {:?} ({}x{})",
                desc.Format, desc.Width, desc.Height
            ));
        }

        let cache_hit = self
            .cached_bgra_srv
            .as_ref()
            .is_some_and(|(cached_tex, _)| cached_tex == bgra_tex);
        if !cache_hit {
            let mut srv: Option<ID3D11ShaderResourceView> = None;
            // SAFETY: `bgra_tex` es `B8G8R8A8_UNORM` con `D3D11_BIND_SHADER_RESOURCE`.
            unsafe {
                self.device
                    .CreateShaderResourceView(bgra_tex, None, Some(&mut srv))
                    .map_err(|e| format!("CreateShaderResourceView(BGRA) failed: {e}"))?;
            }
            let srv = srv.ok_or_else(|| "CreateShaderResourceView(BGRA) returned null".to_string())?;
            self.cached_bgra_srv = Some((bgra_tex.clone(), srv));
        }
        let (_, bgra_srv) = self
            .cached_bgra_srv
            .as_ref()
            .expect("cached_bgra_srv initialized immediately above");

        let rtv = self
            .rtv
            .as_ref()
            .ok_or_else(|| "PreviewRenderer has no active render target view".to_string())?;

        let src_w = desc.Width as f32;
        let src_h = desc.Height as f32;
        let dst_w = self.width as f32;
        let dst_h = self.height as f32;
        let scale = (dst_w / src_w).min(dst_h / src_h);
        let vp_w = (src_w * scale).max(1.0);
        let vp_h = (src_h * scale).max(1.0);
        let vp_x = ((dst_w - vp_w) * 0.5).max(0.0);
        let vp_y = ((dst_h - vp_h) * 0.5).max(0.0);
        let viewport = D3D11_VIEWPORT {
            TopLeftX: vp_x,
            TopLeftY: vp_y,
            Width: vp_w,
            Height: vp_h,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };

        self.update_cb();
        let rtvs = [Some(rtv.clone())];
        let srvs = [None, None, Some(bgra_srv.clone())];
        let cbs = [Some(self.cb.clone())];
        let samplers = [Some(self.sampler.clone())];

        let _ctx_lock = D3d11ContextLock::acquire(&self.context);
        // SAFETY: Todos los objetos D3D11 pertenecen a `self.device` y son válidos durante la secuencia.
        unsafe {
            self.context.ClearRenderTargetView(rtv, &CLEAR_COLOR_RGBA);
            self.context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.context.IASetInputLayout(None);
            self.context.RSSetState(&self.rasterizer);
            self.context.RSSetViewports(Some(&[viewport]));
            self.context.OMSetBlendState(None, None, 0xFFFF_FFFF);
            self.context.OMSetRenderTargets(Some(&rtvs), None);
            self.context.VSSetShader(&self.vs, None);
            self.context.PSSetShader(&self.ps_bgra, None);
            self.context.PSSetConstantBuffers(0, Some(&cbs));
            self.context.PSSetSamplers(0, Some(&samplers));
            self.context.PSSetShaderResources(0, Some(&srvs));
            self.context.Draw(3, 0);
            self.context.PSSetShaderResources(0, Some(&[None, None, None]));
            self.context.OMSetRenderTargets(None, None);
        }
        Ok(())
    }

    /// Dibuja en GPU `nv12_tex` (`DXGI_FORMAT_NV12`, `D3D11_BIND_SHADER_RESOURCE`) sin
    /// llamar a `Present`: reutiliza SRVs `R8_UNORM` (Y) y `R8G8_UNORM` (UV) cacheadas junto
    /// a la referencia COM de `nv12_tex`, limpia el fondo, fija un viewport `contain` que
    /// preserva el aspect ratio, dibuja el triángulo fullscreen y desvincula las SRVs.
    pub fn draw_nv12(&mut self, nv12_tex: &ID3D11Texture2D) -> Result<(), String> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `nv12_tex` es un objeto `ID3D11Texture2D` válido y `desc` es escribible.
        unsafe {
            nv12_tex.GetDesc(&mut desc);
        }
        if desc.Format != DXGI_FORMAT_NV12 {
            return Err(format!(
                "PreviewRenderer::draw_nv12 expected DXGI_FORMAT_NV12, got {:?}",
                desc.Format
            ));
        }
        if desc.Width == 0 || desc.Height == 0 {
            return Err("PreviewRenderer::draw_nv12 received zero-sized texture".to_string());
        }

        let cache_hit = self
            .cached_srvs
            .as_ref()
            .is_some_and(|(cached_tex, _, _)| cached_tex == nv12_tex);
        if !cache_hit {
            let (y_srv, uv_srv) = create_nv12_srvs(&self.device, nv12_tex)?;
            self.cached_srvs = Some((nv12_tex.clone(), y_srv, uv_srv));
        }
        let (_, y_srv, uv_srv) = self
            .cached_srvs
            .as_ref()
            .expect("cached_srvs initialized immediately above");

        let rtv = self
            .rtv
            .as_ref()
            .ok_or_else(|| "PreviewRenderer has no active render target view".to_string())?;

        let src_w = desc.Width as f32;
        let src_h = desc.Height as f32;
        let dst_w = self.width as f32;
        let dst_h = self.height as f32;
        let scale = (dst_w / src_w).min(dst_h / src_h);
        let vp_w = (src_w * scale).max(1.0);
        let vp_h = (src_h * scale).max(1.0);
        let vp_x = ((dst_w - vp_w) * 0.5).max(0.0);
        let vp_y = ((dst_h - vp_h) * 0.5).max(0.0);
        let viewport = D3D11_VIEWPORT {
            TopLeftX: vp_x,
            TopLeftY: vp_y,
            Width: vp_w,
            Height: vp_h,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };

        let rtvs = [Some(rtv.clone())];
        let srvs = [Some(y_srv.clone()), Some(uv_srv.clone())];
        let cbs = [Some(self.cb.clone())];
        let samplers = [Some(self.sampler.clone())];

        let _ctx_lock = D3d11ContextLock::acquire(&self.context);
        // SAFETY: Todos los objetos D3D11 (RTV, SRVs, shaders, sampler, constant buffer y
        // estado rasterizador) pertenecen a `self.device` y son válidos durante toda la secuencia.
        unsafe {
            self.context.ClearRenderTargetView(rtv, &CLEAR_COLOR_RGBA);
            self.context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.context.IASetInputLayout(None);
            self.context.RSSetState(&self.rasterizer);
            self.context.RSSetViewports(Some(&[viewport]));
            self.context.OMSetBlendState(None, None, 0xFFFF_FFFF);
            self.context.OMSetRenderTargets(Some(&rtvs), None);
            self.context.VSSetShader(&self.vs, None);
            self.context.PSSetShader(&self.ps, None);
            self.context.PSSetConstantBuffers(0, Some(&cbs));
            self.context.PSSetSamplers(0, Some(&samplers));
            self.context.PSSetShaderResources(0, Some(&srvs));
            self.context.Draw(3, 0);
            self.context.PSSetShaderResources(0, Some(&[None, None]));
            self.context.OMSetRenderTargets(None, None);
        }

        Ok(())
    }

    /// Llama a `swapchain.Present(1, 0)` si el renderizador usa swapchain, tratando
    /// `DXGI_STATUS_OCCLUDED` y `DXGI_ERROR_WAS_STILL_DRAWING` como `Ok(())`.
    pub fn present(&mut self) -> Result<(), String> {
        let Some(swapchain) = self.swapchain.as_ref() else {
            return Ok(());
        };
        // SAFETY: `swapchain` es un `IDXGISwapChain1` válido en modo `FLIP_DISCARD`.
        let hr = unsafe { swapchain.Present(1, DXGI_PRESENT(0)) };
        if hr.is_ok() || hr == DXGI_STATUS_OCCLUDED || hr == DXGI_ERROR_WAS_STILL_DRAWING {
            Ok(())
        } else {
            Err(format!("IDXGISwapChain1::Present failed: {hr:?}"))
        }
    }

    /// Método de conveniencia para uso monohilo: `draw_nv12` seguido de `present`.
    pub fn render_nv12(&mut self, nv12_tex: &ID3D11Texture2D) -> Result<(), String> {
        self.draw_nv12(nv12_tex)?;
        self.present()
    }

    /// Dibuja `nv12_tex` en el target BGRA sin llamar a `Present`, copia a una textura
    /// `D3D11_USAGE_STAGING` (`D3D11_CPU_ACCESS_READ`) y devuelve `width * height * 4` bytes
    /// BGRA empaquetados respetando `RowPitch`.
    pub fn render_nv12_to_bgra_readback(
        &mut self,
        nv12_tex: &ID3D11Texture2D,
    ) -> Result<Vec<u8>, String> {
        self.draw_nv12(nv12_tex)?;
        self.readback_bgra_current()
    }

    /// Garantiza una textura staging BGRA de tamaño `width x height` y copia `src_tex` hacia ella.
    pub(crate) fn stage_bgra_texture(
        &mut self,
        src_tex: &ID3D11Texture2D,
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        if self.staging_tex.is_none() || self.staging_size != Some((width, height)) {
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging: Option<ID3D11Texture2D> = None;
            // SAFETY: `self.device` es COM válido; `staging_desc` describe una textura staging BGRA.
            unsafe {
                self.device
                    .CreateTexture2D(&staging_desc, None, Some(&mut staging))
                    .map_err(|e| format!("CreateTexture2D(staging readback) failed: {e}"))?;
            }
            self.staging_tex = Some(
                staging.ok_or_else(|| "CreateTexture2D(staging readback) returned null".to_string())?,
            );
            self.staging_size = Some((width, height));
        }
        let staging = self
            .staging_tex
            .as_ref()
            .expect("staging_tex initialized immediately above");
        // SAFETY: `staging` y `src_tex` tienen el mismo formato (`B8G8R8A8_UNORM`) y tamaño `width x height`.
        unsafe {
            self.context.CopyResource(staging, src_tex);
        }
        Ok(())
    }

    /// Mapea la textura staging previamente copiada con `stage_bgra_texture` y devuelve
    /// `width * height * 4` bytes BGRA empaquetados respetando `RowPitch`.
    pub(crate) fn map_staged_bgra(&mut self, width: u32, height: u32) -> Result<Vec<u8>, String> {
        let staging = self
            .staging_tex
            .as_ref()
            .ok_or_else(|| "PreviewRenderer staging texture not initialized".to_string())?;

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: `staging` fue creado con `D3D11_USAGE_STAGING` y `D3D11_CPU_ACCESS_READ`.
        unsafe {
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| format!("ID3D11DeviceContext::Map(staging) failed: {e}"))?;
        }

        let row_bytes = (width as usize) * 4;
        let height_usize = height as usize;
        let pitch = mapped.RowPitch as usize;
        let copy_res = if mapped.pData.is_null() || pitch < row_bytes {
            Err(format!(
                "Invalid mapped staging buffer: pData={:?}, RowPitch={}, expected>={}",
                mapped.pData, pitch, row_bytes
            ))
        } else {
            let mut out = vec![0u8; row_bytes * height_usize];
            let total_src = pitch.saturating_mul(height_usize);
            // SAFETY: `mapped.pData` permanece válido y legible para `total_src` bytes hasta `Unmap`.
            let src_slice = unsafe {
                std::slice::from_raw_parts(mapped.pData.cast::<u8>(), total_src)
            };
            for y in 0..height_usize {
                let src_row = &src_slice[y * pitch..y * pitch + row_bytes];
                let dst_row = &mut out[y * row_bytes..(y + 1) * row_bytes];
                dst_row.copy_from_slice(src_row);
            }
            Ok(out)
        };

        // SAFETY: Empareja siempre el `Map` exitoso con `Unmap`.
        unsafe {
            self.context.Unmap(staging, 0);
        }
        copy_res
    }

    /// Lee el contenido actual del target BGRA mediante una textura staging reutilizable.
    pub(crate) fn readback_bgra_current(&mut self) -> Result<Vec<u8>, String> {
        let src_tex: ID3D11Texture2D = if let Some(tex) = self.offscreen_tex.as_ref() {
            tex.clone()
        } else if let Some(sc) = self.swapchain.as_ref() {
            // SAFETY: Obtiene el backbuffer 0 del swapchain activo.
            unsafe {
                sc.GetBuffer(0)
                    .map_err(|e| format!("IDXGISwapChain1::GetBuffer(0) failed: {e}"))?
            }
        } else {
            return Err("PreviewRenderer has neither offscreen texture nor swapchain".to_string());
        };

        self.stage_bgra_texture(&src_tex, self.width, self.height)?;
        self.map_staged_bgra(self.width, self.height)
    }
}

fn create_swapchain_rtv(
    device: &ID3D11Device,
    swapchain: &IDXGISwapChain1,
) -> Result<ID3D11RenderTargetView, String> {
    // SAFETY: Obtiene el backbuffer índice 0 del swapchain recién creado o redimensionado.
    let backbuffer: ID3D11Texture2D = unsafe {
        swapchain
            .GetBuffer(0)
            .map_err(|e| format!("IDXGISwapChain1::GetBuffer(0) failed: {e}"))?
    };
    let mut rtv: Option<ID3D11RenderTargetView> = None;
    // SAFETY: `device` y `backbuffer` son COM válidos; el descriptor `None` usa el formato del buffer.
    unsafe {
        device
            .CreateRenderTargetView(&backbuffer, None, Some(&mut rtv))
            .map_err(|e| format!("CreateRenderTargetView(swapchain) failed: {e}"))?;
    }
    rtv.ok_or_else(|| "CreateRenderTargetView(swapchain) returned null".to_string())
}

fn create_offscreen_target(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<(ID3D11Texture2D, ID3D11RenderTargetView), String> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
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
    // SAFETY: `device` es COM válido; `desc` describe una textura BGRA renderizable en VRAM.
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut tex))
            .map_err(|e| format!("CreateTexture2D(offscreen BGRA) failed: {e}"))?;
    }
    let tex = tex.ok_or_else(|| "CreateTexture2D(offscreen BGRA) returned null".to_string())?;
    let mut rtv: Option<ID3D11RenderTargetView> = None;
    // SAFETY: `tex` tiene `D3D11_BIND_RENDER_TARGET`.
    unsafe {
        device
            .CreateRenderTargetView(&tex, None, Some(&mut rtv))
            .map_err(|e| format!("CreateRenderTargetView(offscreen) failed: {e}"))?;
    }
    let rtv = rtv.ok_or_else(|| "CreateRenderTargetView(offscreen) returned null".to_string())?;
    Ok((tex, rtv))
}

fn create_nv12_srvs(
    device: &ID3D11Device,
    nv12_tex: &ID3D11Texture2D,
) -> Result<(ID3D11ShaderResourceView, ID3D11ShaderResourceView), String> {
    let y_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R8_UNORM,
        ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
            },
        },
    };
    let mut y_srv: Option<ID3D11ShaderResourceView> = None;
    // SAFETY: `nv12_tex` es `DXGI_FORMAT_NV12` con `D3D11_BIND_SHADER_RESOURCE`; su plano Y es `R8_UNORM`.
    unsafe {
        device
            .CreateShaderResourceView(nv12_tex, Some(&y_desc), Some(&mut y_srv))
            .map_err(|e| format!("CreateShaderResourceView(NV12 Y) failed: {e}"))?;
    }
    let y_srv = y_srv.ok_or_else(|| "CreateShaderResourceView(NV12 Y) returned null".to_string())?;

    let uv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R8G8_UNORM,
        ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
            },
        },
    };
    let mut uv_srv: Option<ID3D11ShaderResourceView> = None;
    // SAFETY: `nv12_tex` es `DXGI_FORMAT_NV12` con `D3D11_BIND_SHADER_RESOURCE`; su plano UV es `R8G8_UNORM`.
    unsafe {
        device
            .CreateShaderResourceView(nv12_tex, Some(&uv_desc), Some(&mut uv_srv))
            .map_err(|e| format!("CreateShaderResourceView(NV12 UV) failed: {e}"))?;
    }
    let uv_srv = uv_srv.ok_or_else(|| "CreateShaderResourceView(NV12 UV) returned null".to_string())?;

    Ok((y_srv, uv_srv))
}

fn compile_hlsl(entry: PCSTR, target: PCSTR) -> Result<ID3DBlob, String> {
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    let src = PREVIEW_HLSL.as_bytes();
    // SAFETY: `src` es un buffer UTF-8 válido en memoria durante la compilación síncrona;
    // `entry` y `target` son literales terminados en nulo.
    let res = unsafe {
        D3DCompile(
            src.as_ptr().cast::<c_void>(),
            src.len(),
            PCSTR(c"preview.hlsl".as_ptr().cast::<u8>()),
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
        let msg = errors
            .as_ref()
            .map(blob_to_string)
            .unwrap_or_else(|| format!("{err:?}"));
        return Err(format!("D3DCompile failed: {msg}"));
    }
    code.ok_or_else(|| "D3DCompile succeeded with null bytecode blob".to_string())
}

fn blob_to_string(blob: &ID3DBlob) -> String {
    // SAFETY: `blob` es un `ID3DBlob` válido devuelto por `D3DCompile`.
    let (ptr, len) = unsafe { (blob.GetBufferPointer(), blob.GetBufferSize()) };
    if ptr.is_null() || len == 0 {
        return String::new();
    }
    // SAFETY: `ptr` apunta a `len` bytes válidos propiedad de `blob`.
    let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
    String::from_utf8_lossy(bytes).trim().to_string()
}

fn create_pipeline_objects(
    device: &ID3D11Device,
) -> Result<
    (
        ID3D11VertexShader,
        ID3D11PixelShader,
        ID3D11PixelShader,
        ID3D11RasterizerState,
        ID3D11SamplerState,
        ID3D11Buffer,
    ),
    String,
> {
    let vs_blob = compile_hlsl(
        PCSTR(c"vs_main".as_ptr().cast::<u8>()),
        PCSTR(c"vs_5_0".as_ptr().cast::<u8>()),
    )?;
    let ps_blob = compile_hlsl(
        PCSTR(c"ps_main".as_ptr().cast::<u8>()),
        PCSTR(c"ps_5_0".as_ptr().cast::<u8>()),
    )?;
    let ps_bgra_blob = compile_hlsl(
        PCSTR(c"ps_bgra".as_ptr().cast::<u8>()),
        PCSTR(c"ps_5_0".as_ptr().cast::<u8>()),
    )?;

    // SAFETY: `vs_blob` es bytecode DXBC válido compilado por `D3DCompile`.
    let vs_bytes = unsafe {
        std::slice::from_raw_parts(
            vs_blob.GetBufferPointer().cast::<u8>(),
            vs_blob.GetBufferSize(),
        )
    };
    let mut vs: Option<ID3D11VertexShader> = None;
    // SAFETY: `device` es COM válido y `vs_bytes` es el bytecode compilado de `vs_main`.
    unsafe {
        device
            .CreateVertexShader(vs_bytes, None, Some(&mut vs))
            .map_err(|e| format!("CreateVertexShader failed: {e}"))?;
    }
    let vs = vs.ok_or_else(|| "CreateVertexShader returned null".to_string())?;

    // SAFETY: `ps_blob` es bytecode DXBC válido compilado por `D3DCompile`.
    let ps_bytes = unsafe {
        std::slice::from_raw_parts(
            ps_blob.GetBufferPointer().cast::<u8>(),
            ps_blob.GetBufferSize(),
        )
    };
    let mut ps: Option<ID3D11PixelShader> = None;
    // SAFETY: `device` es COM válido y `ps_bytes` es el bytecode compilado de `ps_main`.
    unsafe {
        device
            .CreatePixelShader(ps_bytes, None, Some(&mut ps))
            .map_err(|e| format!("CreatePixelShader failed: {e}"))?;
    }
    let ps = ps.ok_or_else(|| "CreatePixelShader returned null".to_string())?;

    // SAFETY: `ps_bgra_blob` es bytecode DXBC válido compilado por `D3DCompile`.
    let ps_bgra_bytes = unsafe {
        std::slice::from_raw_parts(
            ps_bgra_blob.GetBufferPointer().cast::<u8>(),
            ps_bgra_blob.GetBufferSize(),
        )
    };
    let mut ps_bgra: Option<ID3D11PixelShader> = None;
    // SAFETY: `device` es COM válido y `ps_bgra_bytes` es el bytecode compilado de `ps_bgra`.
    unsafe {
        device
            .CreatePixelShader(ps_bgra_bytes, None, Some(&mut ps_bgra))
            .map_err(|e| format!("CreatePixelShader(ps_bgra) failed: {e}"))?;
    }
    let ps_bgra = ps_bgra.ok_or_else(|| "CreatePixelShader(ps_bgra) returned null".to_string())?;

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
    // SAFETY: `device` es COM válido y `rast_desc` especifica `D3D11_CULL_NONE`.
    unsafe {
        device
            .CreateRasterizerState(&rast_desc, Some(&mut rasterizer))
            .map_err(|e| format!("CreateRasterizerState failed: {e}"))?;
    }
    let rasterizer = rasterizer.ok_or_else(|| "CreateRasterizerState returned null".to_string())?;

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
    // SAFETY: `device` es COM válido y `samp_desc` describe un sampler lineal clamp.
    unsafe {
        device
            .CreateSamplerState(&samp_desc, Some(&mut sampler))
            .map_err(|e| format!("CreateSamplerState failed: {e}"))?;
    }
    let sampler = sampler.ok_or_else(|| "CreateSamplerState returned null".to_string())?;

    let init_cb = PreviewCbData {
        full_range: 0,
        inv_dst_w: 1.0 / 1920.0,
        inv_dst_h: 1.0 / 1080.0,
        _pad: 0.0,
    };
    let cb_desc = D3D11_BUFFER_DESC {
        ByteWidth: std::mem::size_of::<PreviewCbData>() as u32,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let cb_init = D3D11_SUBRESOURCE_DATA {
        pSysMem: (&init_cb as *const PreviewCbData).cast::<c_void>(),
        SysMemPitch: 0,
        SysMemSlicePitch: 0,
    };
    let mut cb: Option<ID3D11Buffer> = None;
    // SAFETY: `cb_desc.ByteWidth` es 16 (múltiplo de 16) y `init_cb` es válido durante la llamada.
    unsafe {
        device
            .CreateBuffer(&cb_desc, Some(&cb_init), Some(&mut cb))
            .map_err(|e| format!("CreateBuffer(preview cb) failed: {e}"))?;
    }
    let cb = cb.ok_or_else(|| "CreateBuffer(preview cb) returned null".to_string())?;

    Ok((vs, ps, ps_bgra, rasterizer, sampler, cb))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_synthetic_nv12(
        gpu: &GpuDevice,
        width: u32,
        height: u32,
        bands: &[(u8, u8, u8)],
    ) -> ID3D11Texture2D {
        assert!(width.is_multiple_of(2) && height.is_multiple_of(2));
        assert!(!bands.is_empty());
        let w = width as usize;
        let h = height as usize;
        let uv_h = h / 2;
        let mut buf = vec![0u8; w * (h + uv_h)];

        let band_h = h / bands.len();
        for y in 0..h {
            let idx = (y / band_h).min(bands.len() - 1);
            let y_val = bands[idx].0;
            buf[y * w..(y + 1) * w].fill(y_val);
        }
        let uv_offset = w * h;
        for row in 0..uv_h {
            let luma_y = row * 2;
            let idx = (luma_y / band_h).min(bands.len() - 1);
            let (_, u_val, v_val) = bands[idx];
            for col in (0..w).step_by(2) {
                buf[uv_offset + row * w + col] = u_val;
                buf[uv_offset + row * w + col + 1] = v_val;
            }
        }

        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: buf.as_ptr().cast::<c_void>(),
            SysMemPitch: width,
            SysMemSlicePitch: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        // SAFETY: `gpu.device()` es válido y `buf` contiene los planos Y y UV completos de `width x height` NV12.
        unsafe {
            gpu.device()
                .CreateTexture2D(&desc, Some(&init), Some(&mut tex))
                .expect("CreateTexture2D(synthetic NV12) should succeed");
        }
        tex.expect("synthetic NV12 texture should be non-null")
    }

    fn assert_pixel_close(actual: &[u8], expected: [u8; 4], tol: u8, label: &str) {
        assert_eq!(actual[3], 255, "{label}: alpha must be 255, got {actual:?}");
        for ch in 0..3 {
            let diff = actual[ch].abs_diff(expected[ch]);
            assert!(
                diff <= tol,
                "{label}: channel {ch} mismatch: actual={actual:?} vs expected={expected:?} (diff={diff} > {tol})"
            );
        }
    }

    #[test]
    fn offscreen_nv12_bt709_color_bands_and_letterbox_resize() {
        let gpu = GpuDevice::new().expect("D3D11 hardware GPU should initialize");

        type ColorBandCase = ((u8, u8, u8), [u8; 4], &'static str);
        // 5 bandas horizontales de 16 filas cada una -> 64x80 (dimensiones pares).
        let bands: [ColorBandCase; 5] = [
            ((235, 128, 128), [255, 255, 255, 255], "White"),
            ((16, 128, 128), [0, 0, 0, 255], "Black"),
            ((63, 102, 240), [0, 0, 255, 255], "BT.709 Red"),
            ((173, 42, 26), [0, 255, 0, 255], "BT.709 Green"),
            ((32, 240, 118), [255, 0, 0, 255], "BT.709 Blue"),
        ];
        let yuv_bands: Vec<(u8, u8, u8)> = bands.iter().map(|b| b.0).collect();
        let w = 64u32;
        let h = 80u32;
        let nv12_tex = create_synthetic_nv12(&gpu, w, h, &yuv_bands);

        let mut renderer =
            PreviewRenderer::new_offscreen(&gpu, w, h).expect("offscreen PreviewRenderer should init");
        let bgra = renderer
            .render_nv12_to_bgra_readback(&nv12_tex)
            .expect("readback should succeed");
        assert_eq!(bgra.len(), (w * h * 4) as usize);

        let band_h = (h as usize) / bands.len();
        let cx = (w as usize) / 2;
        for (i, (_, expected, label)) in bands.iter().enumerate() {
            let cy = i * band_h + band_h / 2;
            let off = (cy * (w as usize) + cx) * 4;
            assert_pixel_close(&bgra[off..off + 4], *expected, 3, label);
        }

        // Probar letterboxing aspect-ratio preserving al redimensionar a un target más ancho.
        let sq_tex = create_synthetic_nv12(&gpu, 64, 64, &[(235, 128, 128)]);
        renderer.resize(128, 64).expect("offscreen resize should succeed");
        assert_eq!(renderer.size(), (128, 64));
        let letterboxed = renderer
            .render_nv12_to_bgra_readback(&sq_tex)
            .expect("letterboxed readback should succeed");
        assert_eq!(letterboxed.len(), 128 * 64 * 4);

        let clear_bgra = [
            (CLEAR_COLOR_RGBA[2] * 255.0).round() as u8,
            (CLEAR_COLOR_RGBA[1] * 255.0).round() as u8,
            (CLEAR_COLOR_RGBA[0] * 255.0).round() as u8,
            255,
        ];
        // Píxeles en los bordes izquierdo/derecho (fuera del cuadro centrado de 64x64: x in 32..96).
        for &(x, y, side) in &[(4usize, 32usize, "left border"), (123, 32, "right border")] {
            let off = (y * 128 + x) * 4;
            assert_pixel_close(&letterboxed[off..off + 4], clear_bgra, 1, side);
        }
        // Píxel central debe ser blanco.
        let center_off = (32 * 128 + 64) * 4;
        assert_pixel_close(&letterboxed[center_off..center_off + 4], [255, 255, 255, 255], 3, "center");
    }

    #[test]
    fn preview_frame_slot_updates_and_clears_across_threads() {
        let gpu = GpuDevice::new().expect("D3D11 hardware GPU should initialize");
        let slot = PreviewFrameSlot::new(&gpu);
        assert!(!slot.has_frame());
        assert_eq!(slot.frame_seq(), 0);
        assert_eq!(slot.frame_size(), None);

        let nv12 = create_synthetic_nv12(&gpu, 32, 32, &[(235, 128, 128)]);
        let mut renderer = PreviewRenderer::new_offscreen(&gpu, 32, 32)
            .expect("offscreen PreviewRenderer should initialize");
        assert!(
            !slot.render_into(&mut renderer).expect("empty render_into should succeed"),
            "empty slot should return Ok(false)"
        );

        slot.update_from_texture(&nv12).expect("update_from_texture should succeed");
        assert!(slot.has_frame());
        assert_eq!(slot.frame_seq(), 1);
        assert_eq!(slot.frame_size(), Some((32, 32)));
        assert!(
            slot.render_into(&mut renderer).expect("populated render_into should succeed"),
            "populated slot should return Ok(true)"
        );

        let slot_clone = slot.clone();
        let handle = std::thread::spawn(move || {
            assert!(slot_clone.has_frame());
            assert_eq!(slot_clone.frame_seq(), 1);
            assert_eq!(slot_clone.frame_size(), Some((32, 32)));
            let mut offscreen = slot_clone
                .create_offscreen_renderer(32, 32)
                .expect("create_offscreen_renderer should succeed on worker thread");
            let frame = slot_clone
                .read_bgra(&mut offscreen)
                .expect("read_bgra should succeed")
                .expect("populated slot should produce BGRA frame");
            assert_eq!((frame.0, frame.1), (32, 32));
            assert_eq!(frame.2.len(), 32 * 32 * 4);
            // White synthetic NV12 frame -> BGRA ~ [255, 255, 255, 255].
            let center = (16 * 32 + 16) * 4;
            assert_pixel_close(&frame.2[center..center + 4], [255, 255, 255, 255], 3, "slot read_bgra");
        });
        handle.join().expect("thread should inspect slot cleanly");

        slot.clear();
        assert!(!slot.has_frame());
        assert_eq!(slot.frame_size(), None);
        assert!(
            !slot.render_into(&mut renderer).expect("cleared render_into should succeed"),
            "cleared slot should return Ok(false)"
        );
    }

    #[test]
    fn preview_frame_slot_reads_direct_full_res_bgra_without_chroma_subsampling() {
        let gpu = GpuDevice::new().expect("D3D11 hardware GPU should initialize");
        let slot = PreviewFrameSlot::new(&gpu);
        let w = 64u32;
        let h = 32u32;

        // Patrón alterno rojo/cian de 1 píxel (que se degradaría con submuestreo 4:2:0).
        let mut bgra_src = vec![0u8; (w * h * 4) as usize];
        for y in 0..(h as usize) {
            for x in 0..(w as usize) {
                let off = (y * (w as usize) + x) * 4;
                let px = if (x + y) % 2 == 0 {
                    [0u8, 0, 255, 255] // Rojo puro en BGRA
                } else {
                    [255u8, 255, 0, 255] // Cian puro en BGRA
                };
                bgra_src[off..off + 4].copy_from_slice(&px);
            }
        }

        let bgra_desc = D3D11_TEXTURE2D_DESC {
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
            pSysMem: bgra_src.as_ptr().cast::<c_void>(),
            SysMemPitch: w * 4,
            SysMemSlicePitch: 0,
        };
        let mut bgra_tex: Option<ID3D11Texture2D> = None;
        // SAFETY: `gpu.device()` es COM válido y `bgra_src` contiene `w * h * 4` bytes.
        unsafe {
            gpu.device()
                .CreateTexture2D(&bgra_desc, Some(&init), Some(&mut bgra_tex))
                .expect("CreateTexture2D(BGRA) should succeed");
        }
        let bgra_tex = bgra_tex.expect("BGRA texture should be non-null");
        let nv12_tex = create_synthetic_nv12(&gpu, w, h, &[(128, 128, 128)]);

        slot.update_from_nv12_and_bgra(&nv12_tex, &bgra_tex)
            .expect("update_from_nv12_and_bgra should succeed");
        assert_eq!(slot.frame_seq(), 1);

        // Aunque el offscreen renderer se cree con otra dimensión, `read_bgra` debe devolver
        // la textura BGRA directa a resolución exacta `w x h` píxel por píxel.
        let mut offscreen = slot
            .create_offscreen_renderer(16, 16)
            .expect("create_offscreen_renderer should succeed");
        let (rw, rh, bytes) = slot
            .read_bgra(&mut offscreen)
            .expect("read_bgra should succeed")
            .expect("slot should return BGRA frame");
        assert_eq!((rw, rh), (w, h));
        assert_eq!(bytes, bgra_src, "direct BGRA readback must be bit-exact without 4:2:0 blur");
    }

    #[test]
    fn preview_frame_slot_exports_and_opens_shared_dxgi_handle_cross_device() {
        let gpu_producer = GpuDevice::new().expect("producer D3D11 GPU should initialize");
        let gpu_consumer = GpuDevice::new().expect("consumer D3D11 GPU should initialize");
        let slot = PreviewFrameSlot::new(&gpu_producer);
        let w = 64u32;
        let h = 32u32;

        // Patrón BGRA distinguible (rojo puro, verde puro, azul puro) para verificar canales.
        let mut bgra_src = vec![0u8; (w * h * 4) as usize];
        for y in 0..(h as usize) {
            for x in 0..(w as usize) {
                let off = (y * (w as usize) + x) * 4;
                let px = match (x / 16) % 3 {
                    0 => [0u8, 0, 255, 255],   // Rojo puro en BGRA
                    1 => [0u8, 255, 0, 255],   // Verde puro en BGRA
                    _ => [255u8, 0, 0, 255],   // Azul puro en BGRA
                };
                bgra_src[off..off + 4].copy_from_slice(&px);
            }
        }

        let src_desc = D3D11_TEXTURE2D_DESC {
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
            pSysMem: bgra_src.as_ptr().cast::<c_void>(),
            SysMemPitch: w * 4,
            SysMemSlicePitch: 0,
        };
        let mut bgra_tex: Option<ID3D11Texture2D> = None;
        // SAFETY: `gpu_producer.device()` es COM válido y `bgra_src` tiene `w * h * 4` bytes.
        unsafe {
            gpu_producer
                .device()
                .CreateTexture2D(&src_desc, Some(&init), Some(&mut bgra_tex))
                .expect("CreateTexture2D(BGRA) should succeed");
        }
        let bgra_tex = bgra_tex.expect("BGRA texture should be non-null");

        slot.update_from_bgra(&bgra_tex)
            .expect("update_from_bgra should succeed");

        let shared = slot
            .shared_bgra_preview()
            .expect("hardware GPU must expose a DXGI shared preview handle");
        assert_ne!(shared.handle, 0, "DXGI shared handle must be non-zero");
        assert_eq!((shared.width, shared.height), (w, h));
        assert_eq!(shared.frame_seq, 1);

        // Abrir el HANDLE DXGI en un segundo ID3D11Device independiente (simulando GPUI).
        let mut opened: Option<ID3D11Texture2D> = None;
        // SAFETY: `shared.handle` es un handle válido emitido por `IDXGIResource::GetSharedHandle`
        // en el mismo adaptador físico y la textura origen sigue viva en `slot`.
        unsafe {
            gpu_consumer
                .device()
                .OpenSharedResource::<ID3D11Texture2D>(
                    windows::Win32::Foundation::HANDLE(shared.handle as *mut c_void),
                    &mut opened,
                )
                .expect("OpenSharedResource cross-device should succeed");
        }
        let opened_tex = opened.expect("opened shared texture should be non-null");

        // Verificar creación de SRV (lo que hace GPUI `draw_surfaces`).
        let mut srv: Option<ID3D11ShaderResourceView> = None;
        // SAFETY: `opened_tex` tiene `D3D11_BIND_SHADER_RESOURCE` y formato `B8G8R8A8_UNORM`.
        unsafe {
            gpu_consumer
                .device()
                .CreateShaderResourceView(&opened_tex, None, Some(&mut srv))
                .expect("CreateShaderResourceView on shared texture should succeed");
        }
        assert!(srv.is_some());

        // Leer los píxeles desde el dispositivo consumidor para confirmar visibilidad cross-device.
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        // SAFETY: `gpu_consumer.device()` es COM válido; crea textura staging para verificación.
        unsafe {
            gpu_consumer
                .device()
                .CreateTexture2D(&staging_desc, None, Some(&mut staging))
                .expect("CreateTexture2D(staging) should succeed");
        }
        let staging = staging.expect("staging texture should be non-null");
        // SAFETY: `opened_tex` y `staging` pertenecen a `gpu_consumer` con igual formato/tamaño.
        unsafe {
            gpu_consumer.context().CopyResource(&staging, &opened_tex);
        }
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: `staging` tiene `D3D11_USAGE_STAGING` y `D3D11_CPU_ACCESS_READ`.
        unsafe {
            gpu_consumer
                .context()
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .expect("Map(staging) should succeed");
        }
        let row_bytes = (w * 4) as usize;
        let mut readback = vec![0u8; row_bytes * (h as usize)];
        // SAFETY: `mapped.pData` es válido por `h` filas de `mapped.RowPitch` bytes.
        unsafe {
            let src_ptr = mapped.pData as *const u8;
            for y in 0..(h as usize) {
                std::ptr::copy_nonoverlapping(
                    src_ptr.add(y * mapped.RowPitch as usize),
                    readback.as_mut_ptr().add(y * row_bytes),
                    row_bytes,
                );
            }
            gpu_consumer.context().Unmap(&staging, 0);
        }
        assert_eq!(
            readback, bgra_src,
            "cross-device DXGI shared texture pixels must match producer bit-for-bit"
        );
    }
}
