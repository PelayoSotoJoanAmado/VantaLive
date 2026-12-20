// SPDX-License-Identifier: GPL-3.0-only
//! Captura de pantalla zero-copy en Windows con DXGI Desktop Duplication
//! y conversión BGRA → NV12 + escalado en GPU mediante `ID3D11VideoProcessor`.

use super::gpu::GpuDevice;
use std::ffi::c_void;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_COMPARISON_NEVER,
    D3D11_CULL_NONE, D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_LINEAR,
    D3D11_RASTERIZER_DESC, D3D11_SAMPLER_DESC, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
    D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIDEO_COLOR,
    D3D11_VIDEO_COLOR_0, D3D11_VIDEO_COLOR_RGBA, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_0_255, D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_16_235,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_ROTATION, D3D11_VIDEO_PROCESSOR_ROTATION_90,
    D3D11_VIDEO_PROCESSOR_ROTATION_180, D3D11_VIDEO_PROCESSOR_ROTATION_270,
    D3D11_VIDEO_PROCESSOR_ROTATION_IDENTITY, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_OPTIMAL_QUALITY, D3D11_VIEWPORT, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader,
    ID3D11RasterizerState, ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView,
    ID3D11Texture2D, ID3D11VertexShader, ID3D11VideoContext, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_MODE_ROTATION,
    DXGI_MODE_ROTATION_ROTATE90, DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270,
    DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter, IDXGIDevice, IDXGIOutput1,
    IDXGIOutputDuplication, IDXGIResource,
};
use windows::core::{Interface, PCSTR};

/// Shader HLSL minimalista para convertir texturas DXGI no-`B8G8R8A8_UNORM` (ej. HDR
/// `R16G16B16A16_FLOAT`, 10-bit `R10G10B10A2_UNORM` o `_SRGB`) a `B8G8R8A8_UNORM` en VRAM.
const FORMAT_BLIT_HLSL: &str = r#"
Texture2D<float4> src_tex : register(t0);
SamplerState lin_sampler : register(s0);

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
    float4 c = src_tex.Sample(lin_sampler, i.uv);
    return float4(saturate(c.rgb), 1.0);
}
"#;

struct FormatBlitter {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    rasterizer: ID3D11RasterizerState,
    sampler: ID3D11SamplerState,
}

impl FormatBlitter {
    fn new(device: &ID3D11Device) -> Result<Self, String> {
        let compile = |entry: PCSTR, target: PCSTR| -> Result<ID3DBlob, String> {
            let mut code: Option<ID3DBlob> = None;
            let mut errors: Option<ID3DBlob> = None;
            let src = FORMAT_BLIT_HLSL.as_bytes();
            // SAFETY: `src` es UTF-8 válido en memoria y `entry`/`target` son literales terminados en nulo.
            let res = unsafe {
                D3DCompile(
                    src.as_ptr().cast::<c_void>(),
                    src.len(),
                    PCSTR(c"format_blit.hlsl".as_ptr().cast::<u8>()),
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
                return Err(format!("D3DCompile(format_blit) failed: {err}"));
            }
            code.ok_or_else(|| "D3DCompile(format_blit) returned null blob".to_string())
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
                .map_err(|e| format!("CreateVertexShader(format_blit) failed: {e}"))?;
        }
        let vs = vs.ok_or_else(|| "CreateVertexShader(format_blit) returned null".to_string())?;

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
                .map_err(|e| format!("CreatePixelShader(format_blit) failed: {e}"))?;
        }
        let ps = ps.ok_or_else(|| "CreatePixelShader(format_blit) returned null".to_string())?;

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
                .map_err(|e| format!("CreateRasterizerState(format_blit) failed: {e}"))?;
        }
        let rasterizer =
            rasterizer.ok_or_else(|| "CreateRasterizerState(format_blit) returned null".to_string())?;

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
                .map_err(|e| format!("CreateSamplerState(format_blit) failed: {e}"))?;
        }
        let sampler =
            sampler.ok_or_else(|| "CreateSamplerState(format_blit) returned null".to_string())?;

        Ok(Self {
            vs,
            ps,
            rasterizer,
            sampler,
        })
    }

    fn blit(
        &self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        src: &ID3D11Texture2D,
        dst: &ID3D11Texture2D,
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        let mut srv: Option<ID3D11ShaderResourceView> = None;
        // SAFETY: `device` y `src` son COM válidos; `None` crea la SRV con el formato nativo de `src`.
        unsafe {
            device
                .CreateShaderResourceView(src, None, Some(&mut srv))
                .map_err(|e| format!("CreateShaderResourceView(format_blit) failed: {e}"))?;
        }
        let srv = srv.ok_or_else(|| "CreateShaderResourceView(format_blit) returned null".to_string())?;

        let mut rtv: Option<ID3D11RenderTargetView> = None;
        // SAFETY: `device` y `dst` (`D3D11_BIND_RENDER_TARGET`) son COM válidos.
        unsafe {
            device
                .CreateRenderTargetView(dst, None, Some(&mut rtv))
                .map_err(|e| format!("CreateRenderTargetView(format_blit) failed: {e}"))?;
        }
        let rtv = rtv.ok_or_else(|| "CreateRenderTargetView(format_blit) returned null".to_string())?;

        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: width as f32,
            Height: height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        let rtvs = [Some(rtv)];
        let srvs = [Some(srv)];
        let samplers = [Some(self.sampler.clone())];
        // SAFETY: Todos los objetos D3D11 pertenecen a `device` y permanecen vivos durante `Draw(3, 0)`.
        unsafe {
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.IASetInputLayout(None);
            context.RSSetState(&self.rasterizer);
            context.RSSetViewports(Some(&[viewport]));
            context.OMSetRenderTargets(Some(&rtvs), None);
            context.VSSetShader(&self.vs, None);
            context.PSSetShader(&self.ps, None);
            context.PSSetSamplers(0, Some(&samplers));
            context.PSSetShaderResources(0, Some(&srvs));
            context.Draw(3, 0);
            context.PSSetShaderResources(0, Some(&[None]));
            context.OMSetRenderTargets(None, None);
        }
        Ok(())
    }
}

/// Color de fondo oscuro (`#0D0F14`) para el letterbox limpio del `ID3D11VideoProcessor`.
const LETTERBOX_BG_RGBA: [f32; 4] = [13.0 / 255.0, 15.0 / 255.0, 20.0 / 255.0, 1.0];

/// Rotación reportada por `DXGI_OUTDUPL_DESC.Rotation` para un monitor físico.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DisplayRotation {
    #[default]
    Identity,
    Rotate90,
    Rotate180,
    Rotate270,
}

impl DisplayRotation {
    fn from_dxgi(rotation: DXGI_MODE_ROTATION) -> Self {
        match rotation {
            DXGI_MODE_ROTATION_ROTATE90 => Self::Rotate90,
            DXGI_MODE_ROTATION_ROTATE180 => Self::Rotate180,
            DXGI_MODE_ROTATION_ROTATE270 => Self::Rotate270,
            _ => Self::Identity,
        }
    }

    /// Devuelve `(enable, rotation)` para `ID3D11VideoContext::VideoProcessorSetStreamRotation`.
    fn to_vp_rotation(self) -> (bool, D3D11_VIDEO_PROCESSOR_ROTATION) {
        match self {
            Self::Identity => (false, D3D11_VIDEO_PROCESSOR_ROTATION_IDENTITY),
            Self::Rotate90 => (true, D3D11_VIDEO_PROCESSOR_ROTATION_90),
            Self::Rotate180 => (true, D3D11_VIDEO_PROCESSOR_ROTATION_180),
            Self::Rotate270 => (true, D3D11_VIDEO_PROCESSOR_ROTATION_270),
        }
    }

    /// Dimensiones efectivas del escritorio una vez aplicada la rotación (intercambia ancho/alto en 90°/270°).
    pub const fn upright_size(self, raw_width: u32, raw_height: u32) -> (u32, u32) {
        match self {
            Self::Rotate90 | Self::Rotate270 => (raw_height, raw_width),
            Self::Identity | Self::Rotate180 => (raw_width, raw_height),
        }
    }
}

/// Modo de encuadre del monitor capturado sobre el lienzo de salida.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CaptureScaleMode {
    /// Escala preservando relación de aspecto sin recorte ni estiramiento (letterbox `#0D0F14`).
    #[default]
    Fit,
    /// Escala preservando relación de aspecto cubriendo todo el lienzo (recorte centrado si difiere el ratio).
    Fill,
}

/// Transformación de tamaño y posición aplicable en tiempo real sobre `DesktopCapture`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CaptureTransform {
    pub mode: CaptureScaleMode,
    /// Factor multiplicativo sobre el encuadre base (`0.25..=2.0`, por defecto `1.0`).
    pub scale: f32,
    /// Desplazamiento horizontal normalizado (`-1.0..=1.0`; `±1.0` desplaza medio lienzo).
    pub offset_x: f32,
    /// Desplazamiento vertical normalizado (`-1.0..=1.0`; `±1.0` desplaza medio lienzo).
    pub offset_y: f32,
}

impl CaptureTransform {
    pub const MIN_SCALE: f32 = 0.25;
    pub const MAX_SCALE: f32 = 2.0;
    pub const MIN_OFFSET: f32 = -1.0;
    pub const MAX_OFFSET: f32 = 1.0;

    /// Devuelve una copia con `scale`, `offset_x` y `offset_y` acotados y finitos.
    pub fn sanitized(self) -> Self {
        Self {
            mode: self.mode,
            scale: if self.scale.is_finite() {
                self.scale.clamp(Self::MIN_SCALE, Self::MAX_SCALE)
            } else {
                1.0
            },
            offset_x: if self.offset_x.is_finite() {
                self.offset_x.clamp(Self::MIN_OFFSET, Self::MAX_OFFSET)
            } else {
                0.0
            },
            offset_y: if self.offset_y.is_finite() {
                self.offset_y.clamp(Self::MIN_OFFSET, Self::MAX_OFFSET)
            } else {
                0.0
            },
        }
    }

    pub fn is_default(self) -> bool {
        self.mode == CaptureScaleMode::Fit
            && (self.scale - 1.0).abs() < 1e-4
            && self.offset_x.abs() < 1e-4
            && self.offset_y.abs() < 1e-4
    }
}

impl Default for CaptureTransform {
    fn default() -> Self {
        Self {
            mode: CaptureScaleMode::Fit,
            scale: 1.0,
            offset_x: 0.0,
            offset_y: 0.0,
        }
    }
}

/// Rectángulo destino en píxeles del lienzo de salida (tipo portable sin exponer `windows::*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl CaptureRect {
    pub const fn width(self) -> i32 {
        self.right - self.left
    }

    pub const fn height(self) -> i32 {
        self.bottom - self.top
    }
}

/// Calcula `dst_rect` para un monitor con dimensiones ya orientadas (`src_width x src_height`)
/// sobre un lienzo `out_width x out_height` aplicando `transform` sin deformar la relación de aspecto.
pub fn compute_dst_rect(
    src_width: u32,
    src_height: u32,
    out_width: u32,
    out_height: u32,
    transform: CaptureTransform,
) -> CaptureRect {
    let t = transform.sanitized();
    let sw = src_width.max(1) as f32;
    let sh = src_height.max(1) as f32;
    let ow = out_width.max(1) as f32;
    let oh = out_height.max(1) as f32;

    let base_scale = match t.mode {
        CaptureScaleMode::Fit => (ow / sw).min(oh / sh),
        CaptureScaleMode::Fill => (ow / sw).max(oh / sh),
    };
    let total_scale = base_scale * t.scale;
    let dst_w = (sw * total_scale).round().max(1.0);
    let dst_h = (sh * total_scale).round().max(1.0);

    let center_x = ow * 0.5 + t.offset_x * (ow * 0.5);
    let center_y = oh * 0.5 + t.offset_y * (oh * 0.5);
    let left = (center_x - dst_w * 0.5).round() as i32;
    let top = (center_y - dst_h * 0.5).round() as i32;
    CaptureRect {
        left,
        top,
        right: left + dst_w as i32,
        bottom: top + dst_h as i32,
    }
}

/// Calcula `dst_rect` teniendo en cuenta la rotación física del monitor (`DXGI_OUTDUPL_DESC.Rotation`).
pub fn compute_dst_rect_for_rotation(
    raw_width: u32,
    raw_height: u32,
    rotation: DisplayRotation,
    out_width: u32,
    out_height: u32,
    transform: CaptureTransform,
) -> CaptureRect {
    let (upright_w, upright_h) = rotation.upright_size(raw_width, raw_height);
    compute_dst_rect(upright_w, upright_h, out_width, out_height, transform)
}

/// Recorta `dst_rect` al lienzo `[0..out_width, 0..out_height]` y calcula el `src_rect`
/// proporcional en coordenadas de la textura cruda (previas a `VideoProcessorSetStreamRotation`),
/// evitando pasar rectángulos fuera de límites a drivers D3D11.
fn clip_capture_rects(
    raw_width: u32,
    raw_height: u32,
    rotation: DisplayRotation,
    out_width: u32,
    out_height: u32,
    transform: CaptureTransform,
) -> Option<(RECT, RECT)> {
    let unclipped = compute_dst_rect_for_rotation(
        raw_width,
        raw_height,
        rotation,
        out_width,
        out_height,
        transform,
    );
    let dst_w = unclipped.width();
    let dst_h = unclipped.height();
    if dst_w <= 0 || dst_h <= 0 {
        return None;
    }

    let out_w_i = out_width as i32;
    let out_h_i = out_height as i32;
    let clip_left = unclipped.left.clamp(0, out_w_i);
    let clip_top = unclipped.top.clamp(0, out_h_i);
    let clip_right = unclipped.right.clamp(0, out_w_i);
    let clip_bottom = unclipped.bottom.clamp(0, out_h_i);
    if clip_left >= clip_right || clip_top >= clip_bottom {
        return None;
    }

    // Sub-rectángulo visible en coordenadas normalizadas [0..1] de la imagen ya orientada.
    let u0 = ((clip_left - unclipped.left) as f32 / dst_w as f32).clamp(0.0, 1.0);
    let u1 = ((clip_right - unclipped.left) as f32 / dst_w as f32).clamp(0.0, 1.0);
    let v0 = ((clip_top - unclipped.top) as f32 / dst_h as f32).clamp(0.0, 1.0);
    let v1 = ((clip_bottom - unclipped.top) as f32 / dst_h as f32).clamp(0.0, 1.0);

    // Mapeo inverso hacia coordenadas normalizadas de la textura cruda antes de rotar.
    let (rx0, rx1, ry0, ry1) = match rotation {
        DisplayRotation::Identity => (u0, u1, v0, v1),
        DisplayRotation::Rotate90 => (v0, v1, 1.0 - u1, 1.0 - u0),
        DisplayRotation::Rotate180 => (1.0 - u1, 1.0 - u0, 1.0 - v1, 1.0 - v0),
        DisplayRotation::Rotate270 => (1.0 - v1, 1.0 - v0, u0, u1),
    };

    let rw_i = raw_width as i32;
    let rh_i = raw_height as i32;
    let mut s_left = (rx0 * raw_width as f32).round() as i32;
    let mut s_right = (rx1 * raw_width as f32).round() as i32;
    let mut s_top = (ry0 * raw_height as f32).round() as i32;
    let mut s_bottom = (ry1 * raw_height as f32).round() as i32;

    s_left = s_left.clamp(0, rw_i.saturating_sub(1));
    s_top = s_top.clamp(0, rh_i.saturating_sub(1));
    s_right = s_right.clamp(s_left + 1, rw_i);
    s_bottom = s_bottom.clamp(s_top + 1, rh_i);

    let src_rect = RECT {
        left: s_left,
        top: s_top,
        right: s_right,
        bottom: s_bottom,
    };
    let dst_rect = RECT {
        left: clip_left,
        top: clip_top,
        right: clip_right,
        bottom: clip_bottom,
    };
    Some((src_rect, dst_rect))
}

/// Capturador de monitor zero-copy en GPU (DXGI → D3D11 VideoProcessor → NV12 + BGRA).
pub struct DesktopCapture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    bgra_processor: ID3D11VideoProcessor,
    nv12_output: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
    bgra_output: ID3D11Texture2D,
    bgra_output_view: ID3D11VideoProcessorOutputView,
    last_desktop_tex: Option<ID3D11Texture2D>,
    format_blitter: Option<FormatBlitter>,
    output_index: u32,
    dup_mode_width: u32,
    dup_mode_height: u32,
    logical_desktop_size: Option<(u32, u32)>,
    raw_rotation: DisplayRotation,
    src_width: u32,
    src_height: u32,
    rotation: DisplayRotation,
    out_width: u32,
    out_height: u32,
    transform: CaptureTransform,
    stream_enabled: bool,
    transform_dirty: bool,
    logged_desktop_desc: bool,
    has_frame: bool,
}

impl DesktopCapture {
    /// Abre DXGI Desktop Duplication sobre el monitor principal (`output_index = 0`)
    /// y prepara el conversor hardware BGRA → NV12 hacia `out_width x out_height`.
    pub fn new(gpu: &GpuDevice, out_width: u32, out_height: u32) -> Result<Self, String> {
        Self::new_for_output(gpu, 0, out_width, out_height)
    }

    /// Abre DXGI Desktop Duplication sobre `adapter.EnumOutputs(output_index)`
    /// y configura la conversión GPU BGRA → NV12 a `out_width x out_height`.
    pub fn new_for_output(
        gpu: &GpuDevice,
        output_index: u32,
        out_width: u32,
        out_height: u32,
    ) -> Result<Self, String> {
        if out_width < 2
            || out_height < 2
            || !out_width.is_multiple_of(2)
            || !out_height.is_multiple_of(2)
        {
            return Err(format!(
                "DesktopCapture output dimensions must be even and >= 2x2 (got {out_width}x{out_height})"
            ));
        }

        let dxgi_device: IDXGIDevice = gpu
            .device()
            .cast()
            .map_err(|e| format!("ID3D11Device -> IDXGIDevice failed: {e}"))?;
        // SAFETY: `dxgi_device` es un puntero COM válido.
        let adapter: IDXGIAdapter = unsafe {
            dxgi_device
                .GetAdapter()
                .map_err(|e| format!("IDXGIDevice::GetAdapter failed: {e}"))?
        };
        // SAFETY: `EnumOutputs(output_index)` devuelve la salida DXGI correspondiente al monitor solicitado.
        let output = unsafe {
            adapter
                .EnumOutputs(output_index)
                .map_err(|e| format!("IDXGIAdapter::EnumOutputs({output_index}) failed: {e}"))?
        };
        // SAFETY: `GetDesc` devuelve las coordenadas lógicas del escritorio (ya rotadas por Windows).
        let logical_desktop_size = unsafe { output.GetDesc() }.ok().map(|d| {
            let r = d.DesktopCoordinates;
            ((r.right - r.left).max(0) as u32, (r.bottom - r.top).max(0) as u32)
        });
        let output1: IDXGIOutput1 = output
            .cast()
            .map_err(|e| format!("IDXGIOutput({output_index}) -> IDXGIOutput1 cast failed: {e}"))?;
        // SAFETY: `DuplicateOutput` crea la sesión de duplicación DXGI asociada a `gpu.device()`.
        let duplication = unsafe {
            output1
                .DuplicateOutput(gpu.device())
                .map_err(|e| format!("IDXGIOutput1::DuplicateOutput({output_index}) failed: {e}"))?
        };
        // SAFETY: `GetDesc` devuelve una estructura POD con la resolución y rotación exactas de la superficie duplicada.
        let dup_desc = unsafe { duplication.GetDesc() };
        let src_width = dup_desc.ModeDesc.Width.max(2);
        let src_height = dup_desc.ModeDesc.Height.max(2);
        let raw_rotation = DisplayRotation::from_dxgi(dup_desc.Rotation);
        let rotation = effective_stream_rotation(raw_rotation, src_width, src_height, logical_desktop_size);

        let video_device: ID3D11VideoDevice = gpu
            .device()
            .cast()
            .map_err(|e| format!("ID3D11Device -> ID3D11VideoDevice failed: {e}"))?;
        let video_context: ID3D11VideoContext = gpu
            .context()
            .cast()
            .map_err(|e| format!("ID3D11DeviceContext -> ID3D11VideoContext failed: {e}"))?;

        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            InputWidth: src_width,
            InputHeight: src_height,
            OutputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            OutputWidth: out_width,
            OutputHeight: out_height,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_QUALITY,
        };
        // SAFETY: `video_device` es COM válido; `content_desc` describe el flujo progresivo.
        let enumerator = unsafe {
            video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .map_err(|e| format!("CreateVideoProcessorEnumerator failed: {e}"))?
        };
        // SAFETY: Crea el procesador de vídeo hardware índice 0 para salida NV12 sobre `enumerator`.
        let processor = unsafe {
            video_device
                .CreateVideoProcessor(&enumerator, 0)
                .map_err(|e| format!("CreateVideoProcessor(NV12) failed: {e}"))?
        };
        // SAFETY: Crea un segundo procesador de vídeo hardware índice 0 para salida BGRA full-res.
        let bgra_processor = unsafe {
            video_device
                .CreateVideoProcessor(&enumerator, 0)
                .map_err(|e| format!("CreateVideoProcessor(BGRA) failed: {e}"))?
        };

        let transform = CaptureTransform::default();
        configure_video_processor_color_space(&video_context, &processor);
        configure_video_processor_bgra_color_space(&video_context, &bgra_processor);
        configure_video_processor_background(&video_context, &processor);
        configure_video_processor_background(&video_context, &bgra_processor);
        let stream_enabled = apply_processor_geometry(
            &video_context,
            &processor,
            src_width,
            src_height,
            rotation,
            out_width,
            out_height,
            transform,
        );
        let _ = apply_processor_geometry(
            &video_context,
            &bgra_processor,
            src_width,
            src_height,
            rotation,
            out_width,
            out_height,
            transform,
        );

        // Textura NV12 reutilizable en VRAM (destino del VideoProcessor y entrada de Media Foundation).
        let tex_desc = D3D11_TEXTURE2D_DESC {
            Width: out_width,
            Height: out_height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut nv12_output: Option<ID3D11Texture2D> = None;
        // SAFETY: `gpu.device()` es COM válido; `CreateTexture2D` asigna textura NV12 en VRAM.
        unsafe {
            gpu.device()
                .CreateTexture2D(&tex_desc, None, Some(&mut nv12_output))
                .map_err(|e| format!("CreateTexture2D(NV12 output) failed: {e}"))?;
        }
        let nv12_output = nv12_output.ok_or_else(|| "CreateTexture2D(NV12) returned null".to_string())?;

        let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut output_view: Option<ID3D11VideoProcessorOutputView> = None;
        // SAFETY: `nv12_output` tiene `D3D11_BIND_RENDER_TARGET` y coincide con `enumerator`.
        unsafe {
            video_device
                .CreateVideoProcessorOutputView(
                    &nv12_output,
                    &enumerator,
                    &out_view_desc,
                    Some(&mut output_view),
                )
                .map_err(|e| format!("CreateVideoProcessorOutputView(NV12) failed: {e}"))?;
        }
        let output_view =
            output_view.ok_or_else(|| "CreateVideoProcessorOutputView(NV12) returned null".to_string())?;

        // Textura BGRA reutilizable en VRAM a resolución completa del lienzo (sin submuestra 4:2:0)
        // para preview nítido de texto/código en GPUI.
        let bgra_desc = D3D11_TEXTURE2D_DESC {
            Width: out_width,
            Height: out_height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut bgra_output: Option<ID3D11Texture2D> = None;
        // SAFETY: `gpu.device()` es COM válido; `CreateTexture2D` asigna textura BGRA en VRAM.
        unsafe {
            gpu.device()
                .CreateTexture2D(&bgra_desc, None, Some(&mut bgra_output))
                .map_err(|e| format!("CreateTexture2D(BGRA output) failed: {e}"))?;
        }
        let bgra_output = bgra_output.ok_or_else(|| "CreateTexture2D(BGRA) returned null".to_string())?;

        let mut bgra_output_view: Option<ID3D11VideoProcessorOutputView> = None;
        // SAFETY: `bgra_output` tiene `D3D11_BIND_RENDER_TARGET` y coincide con `enumerator`.
        unsafe {
            video_device
                .CreateVideoProcessorOutputView(
                    &bgra_output,
                    &enumerator,
                    &out_view_desc,
                    Some(&mut bgra_output_view),
                )
                .map_err(|e| format!("CreateVideoProcessorOutputView(BGRA) failed: {e}"))?;
        }
        let bgra_output_view = bgra_output_view
            .ok_or_else(|| "CreateVideoProcessorOutputView(BGRA) returned null".to_string())?;

        Ok(Self {
            device: gpu.device().clone(),
            context: gpu.context().clone(),
            duplication,
            video_device,
            video_context,
            enumerator,
            processor,
            bgra_processor,
            nv12_output,
            output_view,
            bgra_output,
            bgra_output_view,
            last_desktop_tex: None,
            format_blitter: None,
            output_index,
            dup_mode_width: src_width,
            dup_mode_height: src_height,
            logical_desktop_size,
            raw_rotation,
            src_width,
            src_height,
            rotation,
            out_width,
            out_height,
            transform,
            stream_enabled,
            transform_dirty: false,
            logged_desktop_desc: false,
            has_frame: false,
        })
    }

    pub fn output_index(&self) -> u32 {
        self.output_index
    }

    /// Devuelve una referencia a la textura NV12 actual en GPU (`DXGI_FORMAT_NV12`).
    pub fn nv12_texture(&self) -> &ID3D11Texture2D {
        &self.nv12_output
    }

    /// Devuelve una referencia a la textura BGRA actual en GPU (`DXGI_FORMAT_B8G8R8A8_UNORM`).
    pub fn bgra_texture(&self) -> &ID3D11Texture2D {
        &self.bgra_output
    }

    /// Rotación física detectada en `DXGI_OUTDUPL_DESC.Rotation`.
    pub fn rotation(&self) -> DisplayRotation {
        self.rotation
    }

    /// Transformación de encuadre activa (`Fit`/`Fill`, escala y desplazamiento).
    pub fn transform(&self) -> CaptureTransform {
        self.transform
    }

    /// Actualiza en tiempo real la transformación de encuadre (`Fit`/`Fill`, `scale`, `offset_x/y`).
    /// El siguiente ciclo de captura re-renderiza inmediatamente incluso si el escritorio está estático.
    pub fn set_transform(&mut self, transform: CaptureTransform) {
        let sanitized = transform.sanitized();
        if self.transform == sanitized {
            return;
        }
        self.transform = sanitized;
        self.stream_enabled = apply_processor_geometry(
            &self.video_context,
            &self.processor,
            self.src_width,
            self.src_height,
            self.rotation,
            self.out_width,
            self.out_height,
            self.transform,
        );
        let _ = apply_processor_geometry(
            &self.video_context,
            &self.bgra_processor,
            self.src_width,
            self.src_height,
            self.rotation,
            self.out_width,
            self.out_height,
            self.transform,
        );
        self.transform_dirty = true;
    }

    /// Copia los últimos frames NV12 y BGRA (sin submuestra 4:2:0) en VRAM hacia `slot` (no-op si `!has_frame`).
    pub fn copy_preview_to(&self, slot: &super::preview::PreviewFrameSlot) -> Result<(), String> {
        if !self.has_frame {
            return Ok(());
        }
        slot.update_from_nv12_and_bgra(&self.nv12_output, &self.bgra_output)
    }

    /// Resolución efectiva del escritorio capturado ya orientada tras aplicar `rotation`.
    pub fn desktop_size(&self) -> (u32, u32) {
        self.rotation.upright_size(self.src_width, self.src_height)
    }

    pub fn output_size(&self) -> (u32, u32) {
        (self.out_width, self.out_height)
    }

    fn blit_desktop_texture(&self, desktop_tex: &ID3D11Texture2D) -> Result<(), String> {
        let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut input_view = None;
        // SAFETY: `desktop_tex` es una textura D3D11 válida durante la llamada.
        unsafe {
            self.video_device
                .CreateVideoProcessorInputView(
                    desktop_tex,
                    &self.enumerator,
                    &in_view_desc,
                    Some(&mut input_view),
                )
                .map_err(|e| format!("CreateVideoProcessorInputView failed: {e}"))?;
        }
        let input_view =
            input_view.ok_or_else(|| "CreateVideoProcessorInputView returned null".to_string())?;

        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: self.stream_enabled.into(),
            OutputIndex: 0,
            InputFrameOrField: 0,
            PastFrames: 0,
            FutureFrames: 0,
            ppPastSurfaces: std::ptr::null_mut(),
            pInputSurface: std::mem::ManuallyDrop::new(Some(input_view)),
            ppFutureSurfaces: std::ptr::null_mut(),
            ppPastSurfacesRight: std::ptr::null_mut(),
            pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
            ppFutureSurfacesRight: std::ptr::null_mut(),
        };
        let mut streams = [stream];

        // SAFETY: `VideoProcessorBlt` ejecuta rotación, letterbox `#0D0F14` y conversión BGRA → NV12 en GPU.
        let nv12_res = unsafe {
            self.video_context
                .VideoProcessorBlt(&self.processor, &self.output_view, 0, &streams)
                .map_err(|e| format!("VideoProcessorBlt(NV12) failed: {e}"))
        };
        // SAFETY: `VideoProcessorBlt` ejecuta rotación, letterbox `#0D0F14` y escalado BGRA → BGRA full-res en GPU.
        let bgra_res = unsafe {
            self.video_context
                .VideoProcessorBlt(&self.bgra_processor, &self.bgra_output_view, 0, &streams)
                .map_err(|e| format!("VideoProcessorBlt(BGRA) failed: {e}"))
        };
        // SAFETY: Liberamos el `ManuallyDrop` de `pInputSurface` para evitar fuga COM.
        let _ = unsafe { std::mem::ManuallyDrop::take(&mut streams[0].pInputSurface) };
        nv12_res?;
        bgra_res?;
        Ok(())
    }

    fn rebuild_video_processors(&mut self, src_width: u32, src_height: u32) -> Result<(), String> {
        let src_width = src_width.max(2);
        let src_height = src_height.max(2);
        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            InputWidth: src_width,
            InputHeight: src_height,
            OutputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            OutputWidth: self.out_width,
            OutputHeight: self.out_height,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_QUALITY,
        };
        // SAFETY: `self.video_device` es COM válido; `content_desc` refleja las dimensiones reales de `desktop_tex`.
        let enumerator = unsafe {
            self.video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .map_err(|e| format!("CreateVideoProcessorEnumerator({src_width}x{src_height}) failed: {e}"))?
        };
        // SAFETY: Crea el procesador hardware NV12 sobre el nuevo `enumerator`.
        let processor = unsafe {
            self.video_device
                .CreateVideoProcessor(&enumerator, 0)
                .map_err(|e| format!("CreateVideoProcessor(NV12) failed: {e}"))?
        };
        // SAFETY: Crea el procesador hardware BGRA sobre el nuevo `enumerator`.
        let bgra_processor = unsafe {
            self.video_device
                .CreateVideoProcessor(&enumerator, 0)
                .map_err(|e| format!("CreateVideoProcessor(BGRA) failed: {e}"))?
        };

        let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut output_view: Option<ID3D11VideoProcessorOutputView> = None;
        // SAFETY: `self.nv12_output` tiene `D3D11_BIND_RENDER_TARGET` y coincide con `enumerator`.
        unsafe {
            self.video_device
                .CreateVideoProcessorOutputView(
                    &self.nv12_output,
                    &enumerator,
                    &out_view_desc,
                    Some(&mut output_view),
                )
                .map_err(|e| format!("CreateVideoProcessorOutputView(NV12 rebuild) failed: {e}"))?;
        }
        let output_view = output_view
            .ok_or_else(|| "CreateVideoProcessorOutputView(NV12 rebuild) returned null".to_string())?;

        let mut bgra_output_view: Option<ID3D11VideoProcessorOutputView> = None;
        // SAFETY: `self.bgra_output` tiene `D3D11_BIND_RENDER_TARGET` y coincide con `enumerator`.
        unsafe {
            self.video_device
                .CreateVideoProcessorOutputView(
                    &self.bgra_output,
                    &enumerator,
                    &out_view_desc,
                    Some(&mut bgra_output_view),
                )
                .map_err(|e| format!("CreateVideoProcessorOutputView(BGRA rebuild) failed: {e}"))?;
        }
        let bgra_output_view = bgra_output_view
            .ok_or_else(|| "CreateVideoProcessorOutputView(BGRA rebuild) returned null".to_string())?;

        configure_video_processor_color_space(&self.video_context, &processor);
        configure_video_processor_bgra_color_space(&self.video_context, &bgra_processor);
        configure_video_processor_background(&self.video_context, &processor);
        configure_video_processor_background(&self.video_context, &bgra_processor);
        let stream_enabled = apply_processor_geometry(
            &self.video_context,
            &processor,
            src_width,
            src_height,
            self.rotation,
            self.out_width,
            self.out_height,
            self.transform,
        );
        let _ = apply_processor_geometry(
            &self.video_context,
            &bgra_processor,
            src_width,
            src_height,
            self.rotation,
            self.out_width,
            self.out_height,
            self.transform,
        );

        self.enumerator = enumerator;
        self.processor = processor;
        self.bgra_processor = bgra_processor;
        self.output_view = output_view;
        self.bgra_output_view = bgra_output_view;
        self.src_width = src_width;
        self.src_height = src_height;
        self.stream_enabled = stream_enabled;
        Ok(())
    }

    /// Inspecciona `desktop_tex.GetDesc()`, ajusta el `VideoProcessorEnumerator` si las
    /// dimensiones reales difieren de `dup_desc.ModeDesc`, y copia o convierte el frame a una
    /// textura limpia `DXGI_FORMAT_B8G8R8A8_UNORM` en VRAM (`MiscFlags = 0`) garantizada como
    /// entrada válida para `CreateVideoProcessorInputView` (evita `0x80070057` en monitores
    /// secundarios, rotados o HDR).
    fn prepare_clean_input_texture(
        &mut self,
        desktop_tex: &ID3D11Texture2D,
    ) -> Result<ID3D11Texture2D, String> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `desktop_tex` es una textura D3D11 válida y `desc` es memoria escribible.
        unsafe {
            desktop_tex.GetDesc(&mut desc);
        }

        if !self.logged_desktop_desc {
            self.logged_desktop_desc = true;
            log::info!(
                "DXGI desktop_tex output={}: {}x{}, format={:?}, bind=0x{:x}, misc=0x{:x}, dup_mode={}x{}, rotation={:?}",
                self.output_index,
                desc.Width,
                desc.Height,
                desc.Format,
                desc.BindFlags,
                desc.MiscFlags,
                self.dup_mode_width,
                self.dup_mode_height,
                self.rotation,
            );
        }

        let tex_w = desc.Width.max(2);
        let tex_h = desc.Height.max(2);
        let next_rotation = effective_stream_rotation(
            self.raw_rotation,
            tex_w,
            tex_h,
            self.logical_desktop_size,
        );
        if tex_w != self.src_width || tex_h != self.src_height || next_rotation != self.rotation {
            log::info!(
                "DXGI output={} texture {}x{} (rot {:?}) differs from enumerator {}x{} (rot {:?}); rebuilding video processor",
                self.output_index,
                tex_w,
                tex_h,
                next_rotation,
                self.src_width,
                self.src_height,
                self.rotation,
            );
            self.rotation = next_rotation;
            self.rebuild_video_processors(tex_w, tex_h)?;
        }

        let needs_alloc = match self.last_desktop_tex.as_ref() {
            None => true,
            Some(cached) => {
                let mut cdesc = D3D11_TEXTURE2D_DESC::default();
                // SAFETY: `cached` es una textura D3D11 válida y `cdesc` es memoria escribible.
                unsafe {
                    cached.GetDesc(&mut cdesc);
                }
                cdesc.Width != tex_w
                    || cdesc.Height != tex_h
                    || cdesc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            }
        };
        if needs_alloc {
            let cache_desc = D3D11_TEXTURE2D_DESC {
                Width: tex_w,
                Height: tex_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut cached: Option<ID3D11Texture2D> = None;
            // SAFETY: `self.device` es COM válido; crea textura intermedia `B8G8R8A8_UNORM` limpia en VRAM.
            unsafe {
                self.device
                    .CreateTexture2D(&cache_desc, None, Some(&mut cached))
                    .map_err(|e| format!("CreateTexture2D(clean BGRA input) failed: {e}"))?;
            }
            self.last_desktop_tex = Some(
                cached.ok_or_else(|| "CreateTexture2D(clean BGRA input) returned null".to_string())?,
            );
        }

        let clean_tex = self
            .last_desktop_tex
            .as_ref()
            .expect("last_desktop_tex initialized immediately above")
            .clone();

        if desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM {
            // SAFETY: Ambas texturas pertenecen a `self.device`, son `B8G8R8A8_UNORM` y tienen
            // las mismas dimensiones `tex_w x tex_h`.
            unsafe {
                self.context.CopyResource(&clean_tex, desktop_tex);
            }
        } else {
            if self.format_blitter.is_none() {
                self.format_blitter = Some(FormatBlitter::new(&self.device)?);
            }
            let blitter = self
                .format_blitter
                .as_ref()
                .expect("format_blitter initialized immediately above");
            blitter.blit(&self.device, &self.context, desktop_tex, &clean_tex, tex_w, tex_h)?;
        }

        Ok(clean_tex)
    }

    /// Captura el siguiente frame del escritorio y lo convierte a NV12 + BGRA en GPU (zero-copy).
    ///
    /// Si el escritorio no cambió dentro de `timeout_ms` (`DXGI_ERROR_WAIT_TIMEOUT`) y ya
    /// existe un frame previo, reutiliza el frame en VRAM (o re-aplica `CaptureTransform` si cambió).
    pub fn capture_nv12(&mut self, timeout_ms: u32) -> Result<&ID3D11Texture2D, String> {
        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;

        // SAFETY: `AcquireNextFrame` devuelve la textura del escritorio en `resource` si hubo cambios.
        let acquire_res = unsafe {
            self.duplication
                .AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource)
        };

        match acquire_res {
            Ok(()) => {
                let convert_res = (|| -> Result<(), String> {
                    let res = resource
                        .ok_or_else(|| "AcquireNextFrame succeeded with null resource".to_string())?;
                    let desktop_tex: ID3D11Texture2D = res
                        .cast()
                        .map_err(|e| format!("IDXGIResource -> ID3D11Texture2D failed: {e}"))?;

                    let clean_tex = self.prepare_clean_input_texture(&desktop_tex)?;
                    self.blit_desktop_texture(&clean_tex)?;
                    self.has_frame = true;
                    self.transform_dirty = false;
                    Ok(())
                })();

                // SAFETY: Toda llamada exitosa a `AcquireNextFrame` debe emparejarse con `ReleaseFrame`.
                unsafe {
                    let _ = self.duplication.ReleaseFrame();
                }
                convert_res?;
                Ok(&self.nv12_output)
            }
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                if self.transform_dirty
                    && let Some(cached) = self.last_desktop_tex.clone()
                {
                    self.blit_desktop_texture(&cached)?;
                    self.transform_dirty = false;
                }
                Ok(&self.nv12_output)
            }
            Err(e) => Err(format!("AcquireNextFrame failed: {e}")),
        }
    }

    pub fn has_captured_frame(&self) -> bool {
        self.has_frame
    }
}

/// Determina si la textura DXGI ya viene pre-rotada por el driver o si necesita
/// `VideoProcessorSetStreamRotation` comparando sus dimensiones con `DesktopCoordinates`.
fn effective_stream_rotation(
    raw_rotation: DisplayRotation,
    tex_w: u32,
    tex_h: u32,
    logical_desktop_size: Option<(u32, u32)>,
) -> DisplayRotation {
    if matches!(raw_rotation, DisplayRotation::Rotate90 | DisplayRotation::Rotate270)
        && let Some((lw, lh)) = logical_desktop_size
        && lw > 0
        && lh > 0
        && tex_w == lw
        && tex_h == lh
        && tex_w != tex_h
    {
        return DisplayRotation::Identity;
    }
    raw_rotation
}

/// Construye el campo de bits `D3D11_VIDEO_PROCESSOR_COLOR_SPACE` según `d3d11.h`:
/// - bit 0: `Usage` (0 = Playback, 1 = Video processing)
/// - bit 1: `RGB_Range` (0 = Full 0–255, 1 = Limited 16–235)
/// - bit 2: `YCbCr_Matrix` (0 = BT.601, 1 = BT.709)
/// - bit 3: `YCbCr_xvYCC` (0 = Conventional, 1 = xvYCC)
/// - bits 4..5: `Nominal_Range` (0 = Undefined, 1 = 16–235, 2 = 0–255)
const fn make_vp_color_space(
    usage: u32,
    rgb_range: u32,
    ycbcr_matrix: u32,
    ycbcr_xvycc: u32,
    nominal_range: u32,
) -> D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
        _bitfield: (usage & 1)
            | ((rgb_range & 1) << 1)
            | ((ycbcr_matrix & 1) << 2)
            | ((ycbcr_xvycc & 1) << 3)
            | ((nominal_range & 3) << 4),
    }
}

/// Configura explícitamente el espacio de color del `ID3D11VideoProcessor`:
/// - Entrada (stream 0): RGB full-range 0–255 (`Usage=0`, `RGB_Range=0`, `YCbCr_Matrix=1` BT.709).
/// - Salida: NV12 BT.709 limited/video-range (`Usage=0`, `RGB_Range=0`, `YCbCr_Matrix=1`,
///   `Nominal_Range=1` = 16..235).
fn configure_video_processor_color_space(
    video_context: &ID3D11VideoContext,
    processor: &ID3D11VideoProcessor,
) {
    let input_cs = make_vp_color_space(0, 0, 1, 0, 0);
    let output_cs = make_vp_color_space(
        0,
        0,
        1,
        0,
        D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_16_235.0 as u32,
    );
    // SAFETY: `video_context` y `processor` son objetos COM válidos; los punteros
    // `input_cs` y `output_cs` apuntan a estructuras POD válidas en el stack.
    unsafe {
        video_context.VideoProcessorSetStreamColorSpace(processor, 0, &input_cs);
        video_context.VideoProcessorSetOutputColorSpace(processor, &output_cs);
    }
}

/// Configura el procesador de salida BGRA en rango completo RGB 0–255 sin compresión de rango.
fn configure_video_processor_bgra_color_space(
    video_context: &ID3D11VideoContext,
    processor: &ID3D11VideoProcessor,
) {
    let rgb_full = make_vp_color_space(
        0,
        0,
        1,
        0,
        D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_0_255.0 as u32,
    );
    // SAFETY: `video_context` y `processor` son objetos COM válidos; `rgb_full` es POD válido.
    unsafe {
        video_context.VideoProcessorSetStreamColorSpace(processor, 0, &rgb_full);
        video_context.VideoProcessorSetOutputColorSpace(processor, &rgb_full);
    }
}

/// Fija el fondo oscuro `#0D0F14` para el letterbox del `ID3D11VideoProcessor`.
fn configure_video_processor_background(
    video_context: &ID3D11VideoContext,
    processor: &ID3D11VideoProcessor,
) {
    let bg_color = D3D11_VIDEO_COLOR {
        Anonymous: D3D11_VIDEO_COLOR_0 {
            RGBA: D3D11_VIDEO_COLOR_RGBA {
                R: LETTERBOX_BG_RGBA[0],
                G: LETTERBOX_BG_RGBA[1],
                B: LETTERBOX_BG_RGBA[2],
                A: LETTERBOX_BG_RGBA[3],
            },
        },
    };
    // SAFETY: `video_context` y `processor` son COM válidos; `bg_color` es una unión POD RGBA válida.
    unsafe {
        video_context.VideoProcessorSetOutputBackgroundColor(processor, false, &bg_color);
    }
}

/// Aplica rotación (`VideoProcessorSetStreamRotation`) y rectángulos fuente/destino recortados
/// sobre `processor`. Devuelve `true` si el stream intersecta el lienzo de salida.
#[allow(clippy::too_many_arguments)]
fn apply_processor_geometry(
    video_context: &ID3D11VideoContext,
    processor: &ID3D11VideoProcessor,
    raw_width: u32,
    raw_height: u32,
    rotation: DisplayRotation,
    out_width: u32,
    out_height: u32,
    transform: CaptureTransform,
) -> bool {
    let (enable_rot, vp_rot) = rotation.to_vp_rotation();
    let out_rect = RECT {
        left: 0,
        top: 0,
        right: out_width as i32,
        bottom: out_height as i32,
    };
    // SAFETY: `video_context` y `processor` son objetos COM válidos; `out_rect` es POD válido.
    unsafe {
        video_context.VideoProcessorSetStreamRotation(processor, 0, enable_rot, vp_rot);
        video_context.VideoProcessorSetOutputTargetRect(processor, true, Some(&out_rect));
    }

    if let Some((src_rect, dst_rect)) =
        clip_capture_rects(raw_width, raw_height, rotation, out_width, out_height, transform)
    {
        // SAFETY: `src_rect` y `dst_rect` están acotados a los límites de entrada/salida.
        unsafe {
            video_context.VideoProcessorSetStreamSourceRect(processor, 0, true, Some(&src_rect));
            video_context.VideoProcessorSetStreamDestRect(processor, 0, true, Some(&dst_rect));
        }
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows::preview::PreviewRenderer;
    use windows::Win32::Graphics::Direct3D11::D3D11_SUBRESOURCE_DATA;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

    #[test]
    fn video_processor_bgra_to_nv12_preserves_bt709_brightness_and_channels() {
        let gpu = GpuDevice::new().expect("GPU D3D11 should initialize");
        let w = 64u32;
        let h = 96u32; // 6 bandas horizontales de 16 filas cada una.

        // Bandas BGRA full-range: blanco, gris medio, rojo puro, verde puro, azul puro, negro.
        let bands: [([u8; 4], &str); 6] = [
            ([255, 255, 255, 255], "White"),
            ([128, 128, 128, 255], "Mid-gray"),
            ([0, 0, 255, 255], "Red (BGRA)"),
            ([0, 255, 0, 255], "Green (BGRA)"),
            ([255, 0, 0, 255], "Blue (BGRA)"),
            ([0, 0, 0, 255], "Black"),
        ];
        let band_h = (h as usize) / bands.len();
        let mut bgra_src = vec![0u8; (w * h * 4) as usize];
        for y in 0..(h as usize) {
            let color = bands[(y / band_h).min(bands.len() - 1)].0;
            for x in 0..(w as usize) {
                let off = (y * (w as usize) + x) * 4;
                bgra_src[off..off + 4].copy_from_slice(&color);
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
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let src_init = D3D11_SUBRESOURCE_DATA {
            pSysMem: bgra_src.as_ptr().cast(),
            SysMemPitch: w * 4,
            SysMemSlicePitch: 0,
        };
        let mut src_tex: Option<ID3D11Texture2D> = None;
        // SAFETY: `gpu.device()` es COM válido y `bgra_src` contiene `w * h * 4` bytes.
        unsafe {
            gpu.device()
                .CreateTexture2D(&src_desc, Some(&src_init), Some(&mut src_tex))
                .expect("CreateTexture2D(BGRA src) should succeed");
        }
        let src_tex = src_tex.expect("BGRA src texture should be non-null");

        let nv12_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut nv12_tex: Option<ID3D11Texture2D> = None;
        // SAFETY: `gpu.device()` es COM válido; `nv12_desc` describe textura NV12 en VRAM.
        unsafe {
            gpu.device()
                .CreateTexture2D(&nv12_desc, None, Some(&mut nv12_tex))
                .expect("CreateTexture2D(NV12 dst) should succeed");
        }
        let nv12_tex = nv12_tex.expect("NV12 dst texture should be non-null");

        let video_device: ID3D11VideoDevice = gpu.device().cast().expect("ID3D11VideoDevice");
        let video_context: ID3D11VideoContext = gpu.context().cast().expect("ID3D11VideoContext");
        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            InputWidth: w,
            InputHeight: h,
            OutputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            OutputWidth: w,
            OutputHeight: h,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_QUALITY,
        };
        // SAFETY: `video_device` es COM válido; crea enumerador y procesador hardware.
        let enumerator = unsafe {
            video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .expect("CreateVideoProcessorEnumerator")
        };
        // SAFETY: Crea el procesador de vídeo hardware índice 0.
        let processor = unsafe {
            video_device
                .CreateVideoProcessor(&enumerator, 0)
                .expect("CreateVideoProcessor")
        };
        configure_video_processor_color_space(&video_context, &processor);

        let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 },
            },
        };
        let mut in_view = None;
        // SAFETY: `src_tex` y `enumerator` son COM válidos.
        unsafe {
            video_device
                .CreateVideoProcessorInputView(&src_tex, &enumerator, &in_view_desc, Some(&mut in_view))
                .expect("CreateVideoProcessorInputView");
        }
        let in_view = in_view.expect("input view");

        let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut out_view = None;
        // SAFETY: `nv12_tex` tiene `D3D11_BIND_RENDER_TARGET`.
        unsafe {
            video_device
                .CreateVideoProcessorOutputView(&nv12_tex, &enumerator, &out_view_desc, Some(&mut out_view))
                .expect("CreateVideoProcessorOutputView");
        }
        let out_view = out_view.expect("output view");

        let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            OutputIndex: 0,
            InputFrameOrField: 0,
            PastFrames: 0,
            FutureFrames: 0,
            ppPastSurfaces: std::ptr::null_mut(),
            pInputSurface: std::mem::ManuallyDrop::new(Some(in_view)),
            ppFutureSurfaces: std::ptr::null_mut(),
            ppPastSurfacesRight: std::ptr::null_mut(),
            pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
            ppFutureSurfacesRight: std::ptr::null_mut(),
        }];
        // SAFETY: Ejecuta conversión BGRA -> NV12 en GPU y libera `ManuallyDrop` inmediatamente.
        let blt_res = unsafe { video_context.VideoProcessorBlt(&processor, &out_view, 0, &streams) };
        // SAFETY: Libera el `ManuallyDrop` de `pInputSurface` para evitar fuga COM.
        let _ = unsafe { std::mem::ManuallyDrop::take(&mut streams[0].pInputSurface) };
        blt_res.expect("VideoProcessorBlt should succeed");

        let mut renderer = PreviewRenderer::new_offscreen(&gpu, w, h)
            .expect("PreviewRenderer::new_offscreen should succeed");
        let roundtrip = renderer
            .render_nv12_to_bgra_readback(&nv12_tex)
            .expect("readback should succeed");

        let cx = (w as usize) / 2;
        for (i, (expected, label)) in bands.iter().enumerate() {
            let cy = i * band_h + band_h / 2;
            let off = (cy * (w as usize) + cx) * 4;
            let actual = &roundtrip[off..off + 4];
            assert_eq!(actual[3], 255, "{label}: alpha must be 255");
            for ch in 0..3 {
                let diff = actual[ch].abs_diff(expected[ch]);
                assert!(
                    diff <= 10,
                    "{label}: channel {ch} drifted: actual={actual:?} vs expected={expected:?} (diff={diff})"
                );
            }
        }
    }

    #[test]
    fn captures_desktop_to_gpu_nv12_texture() {
        let gpu = GpuDevice::new().expect("GPU D3D11 should initialize");
        let mut cap = DesktopCapture::new(&gpu, 1280, 720).expect("DXGI DesktopCapture should initialize");
        let (dw, dh) = cap.desktop_size();
        println!("[CAPTURE] desktop={}x{} -> nv12={}x{}", dw, dh, 1280, 720);
        assert!(dw >= 640 && dh >= 480);

        // Intentar varios frames cortos para permitir que DXGI entregue al menos un frame inicial.
        for _ in 0..5 {
            let _tex = cap.capture_nv12(50).expect("capture_nv12 should succeed");
            if cap.has_captured_frame() {
                break;
            }
        }
        assert_eq!(cap.output_index(), 0);
        println!("[CAPTURE] captured_frame={}", cap.has_captured_frame());
    }

    #[test]
    fn new_for_output_validates_dimensions_and_reports_output_index() {
        let gpu = GpuDevice::new().expect("GPU D3D11 should initialize");
        for &(w, h) in &[(0, 720), (1280, 0), (1281, 720), (1280, 721), (1, 2)] {
            let err = DesktopCapture::new_for_output(&gpu, 0, w, h)
                .err()
                .expect("invalid dimensions should fail");
            assert!(err.contains("even"), "unexpected error: {err}");
        }
        let err = DesktopCapture::new_for_output(&gpu, 999, 1280, 720)
            .err()
            .expect("non-existent output index should fail");
        assert!(
            err.contains("999"),
            "error should include output_index 999, got: {err}"
        );
    }

    #[test]
    fn compute_dst_rect_handles_16_9_ultrawide_4_3_and_vertical_9_16() {
        let fit = CaptureTransform::default();
        let fill = CaptureTransform {
            mode: CaptureScaleMode::Fill,
            ..CaptureTransform::default()
        };

        // 16:9 (1920x1080 y 2560x1440 -> 1920x1080): llena el lienzo sin letterbox ni recorte.
        assert_eq!(
            compute_dst_rect(1920, 1080, 1920, 1080, fit),
            CaptureRect { left: 0, top: 0, right: 1920, bottom: 1080 }
        );
        assert_eq!(
            compute_dst_rect(2560, 1440, 1920, 1080, fit),
            CaptureRect { left: 0, top: 0, right: 1920, bottom: 1080 }
        );

        // Ultrawide 21:9 (2560x1080 -> 1920x1080):
        // Fit -> barras arriba/abajo (1920x810 centrado en y=135..945).
        assert_eq!(
            compute_dst_rect(2560, 1080, 1920, 1080, fit),
            CaptureRect { left: 0, top: 135, right: 1920, bottom: 945 }
        );
        // Fill -> cubre toda la altura 1080, desbordando simétricamente a los lados (-320..2240).
        assert_eq!(
            compute_dst_rect(2560, 1080, 1920, 1080, fill),
            CaptureRect { left: -320, top: 0, right: 2240, bottom: 1080 }
        );
        // Ultrawide 3440x1440 -> 1920x1080 en Fit mantiene relación de aspecto exacta.
        let uw3440 = compute_dst_rect(3440, 1440, 1920, 1080, fit);
        assert_eq!((uw3440.left, uw3440.right), (0, 1920));
        assert_eq!(uw3440.height(), 804);
        assert_eq!(uw3440.top, 138);

        // 4:3 (1600x1200 -> 1920x1080):
        // Fit -> pillarbox simétrico (1440x1080 centrado en x=240..1680).
        assert_eq!(
            compute_dst_rect(1600, 1200, 1920, 1080, fit),
            CaptureRect { left: 240, top: 0, right: 1680, bottom: 1080 }
        );
        // Fill -> cubre todo el ancho 1920, altura 1440 (-180..1260).
        assert_eq!(
            compute_dst_rect(1600, 1200, 1920, 1080, fill),
            CaptureRect { left: 0, top: -180, right: 1920, bottom: 1260 }
        );

        // Vertical 9:16 (1080x1920 directo o 1920x1080 rotado 90°/270° -> 1920x1080):
        // Fit -> pillarbox limpio (608x1080 centrado en x=656..1264, sin estiramiento ni recorte).
        let vert_direct = compute_dst_rect(1080, 1920, 1920, 1080, fit);
        assert_eq!(
            vert_direct,
            CaptureRect { left: 656, top: 0, right: 1264, bottom: 1080 }
        );
        assert_eq!(
            compute_dst_rect_for_rotation(1920, 1080, DisplayRotation::Rotate90, 1920, 1080, fit),
            vert_direct
        );
        assert_eq!(
            compute_dst_rect_for_rotation(1920, 1080, DisplayRotation::Rotate270, 1920, 1080, fit),
            vert_direct
        );
        // Fill en vertical 9:16 -> cubre el ancho 1920 con altura 3413.
        let vert_fill = compute_dst_rect_for_rotation(
            1920,
            1080,
            DisplayRotation::Rotate90,
            1920,
            1080,
            fill,
        );
        assert_eq!((vert_fill.left, vert_fill.right), (0, 1920));
        assert!(vert_fill.height() >= 3412 && vert_fill.height() <= 3414);
    }

    #[test]
    fn capture_transform_scale_offset_sanitization_and_clipping_work() {
        let clamped = CaptureTransform {
            mode: CaptureScaleMode::Fit,
            scale: 5.0,
            offset_x: -4.0,
            offset_y: f32::NAN,
        }
        .sanitized();
        assert_eq!(clamped.scale, CaptureTransform::MAX_SCALE);
        assert_eq!(clamped.offset_x, CaptureTransform::MIN_OFFSET);
        assert_eq!(clamped.offset_y, 0.0);

        let min_clamped = CaptureTransform {
            mode: CaptureScaleMode::Fit,
            scale: 0.05,
            offset_x: 0.5,
            offset_y: -0.25,
        }
        .sanitized();
        assert_eq!(min_clamped.scale, CaptureTransform::MIN_SCALE);

        // Escala 50% en 1920x1080 con offset (0.5, 0.0) -> 960x540 centrado en x=1440, y=540.
        let half_shifted = compute_dst_rect(
            1920,
            1080,
            1920,
            1080,
            CaptureTransform {
                mode: CaptureScaleMode::Fit,
                scale: 0.5,
                offset_x: 0.5,
                offset_y: 0.0,
            },
        );
        assert_eq!(
            half_shifted,
            CaptureRect { left: 960, top: 270, right: 1920, bottom: 810 }
        );

        // Recorte para Ultrawide 2560x1080 en Fill sobre 1920x1080 debe recortar 320px por lado en src.
        let (src, dst) = clip_capture_rects(
            2560,
            1080,
            DisplayRotation::Identity,
            1920,
            1080,
            CaptureTransform {
                mode: CaptureScaleMode::Fill,
                ..CaptureTransform::default()
            },
        )
        .expect("Fill ultrawide should intersect canvas");
        assert_eq!((dst.left, dst.top, dst.right, dst.bottom), (0, 0, 1920, 1080));
        assert_eq!((src.left, src.top, src.right, src.bottom), (320, 0, 2240, 1080));

        // Recorte para monitor 1920x1080 rotado 90° en Fill sobre 1920x1080 debe mantener src dentro de 1920x1080.
        let (rot_src, rot_dst) = clip_capture_rects(
            1920,
            1080,
            DisplayRotation::Rotate90,
            1920,
            1080,
            CaptureTransform {
                mode: CaptureScaleMode::Fill,
                ..CaptureTransform::default()
            },
        )
        .expect("Fill rotated monitor should intersect canvas");
        assert_eq!((rot_dst.left, rot_dst.top, rot_dst.right, rot_dst.bottom), (0, 0, 1920, 1080));
        assert!(rot_src.left >= 0 && rot_src.right <= 1920 && rot_src.left < rot_src.right);
        assert!(rot_src.top == 0 && rot_src.bottom == 1080);
    }

    #[test]
    fn video_processor_applies_letterbox_background_color_0d0f14() {
        let gpu = GpuDevice::new().expect("GPU D3D11 should initialize");
        let src_w = 64u32;
        let src_h = 64u32;
        let out_w = 128u32;
        let out_h = 64u32;

        // Textura fuente cuadrada blanca 64x64 -> en lienzo 128x64 Fit produce pillarbox en x=0..32 y x=96..128.
        let white_src = vec![255u8; (src_w * src_h * 4) as usize];
        let src_desc = D3D11_TEXTURE2D_DESC {
            Width: src_w,
            Height: src_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let src_init = D3D11_SUBRESOURCE_DATA {
            pSysMem: white_src.as_ptr().cast(),
            SysMemPitch: src_w * 4,
            SysMemSlicePitch: 0,
        };
        let mut src_tex: Option<ID3D11Texture2D> = None;
        // SAFETY: `gpu.device()` es COM válido y `white_src` tiene `src_w * src_h * 4` bytes.
        unsafe {
            gpu.device()
                .CreateTexture2D(&src_desc, Some(&src_init), Some(&mut src_tex))
                .expect("CreateTexture2D(src)");
        }
        let src_tex = src_tex.expect("src_tex");

        let dst_desc = D3D11_TEXTURE2D_DESC {
            Width: out_w,
            Height: out_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut dst_tex: Option<ID3D11Texture2D> = None;
        // SAFETY: `gpu.device()` es COM válido; crea textura destino BGRA 128x64.
        unsafe {
            gpu.device()
                .CreateTexture2D(&dst_desc, None, Some(&mut dst_tex))
                .expect("CreateTexture2D(dst)");
        }
        let dst_tex = dst_tex.expect("dst_tex");

        let video_device: ID3D11VideoDevice = gpu.device().cast().expect("ID3D11VideoDevice");
        let video_context: ID3D11VideoContext = gpu.context().cast().expect("ID3D11VideoContext");
        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            InputWidth: src_w,
            InputHeight: src_h,
            OutputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            OutputWidth: out_w,
            OutputHeight: out_h,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_QUALITY,
        };
        // SAFETY: `video_device` es COM válido; crea enumerador y procesador hardware.
        let enumerator = unsafe {
            video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .expect("CreateVideoProcessorEnumerator")
        };
        // SAFETY: Crea el procesador hardware índice 0.
        let processor = unsafe {
            video_device
                .CreateVideoProcessor(&enumerator, 0)
                .expect("CreateVideoProcessor")
        };
        configure_video_processor_bgra_color_space(&video_context, &processor);
        configure_video_processor_background(&video_context, &processor);
        let enabled = apply_processor_geometry(
            &video_context,
            &processor,
            src_w,
            src_h,
            DisplayRotation::Identity,
            out_w,
            out_h,
            CaptureTransform::default(),
        );
        assert!(enabled);

        let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 },
            },
        };
        let mut in_view = None;
        // SAFETY: `src_tex` y `enumerator` son COM válidos.
        unsafe {
            video_device
                .CreateVideoProcessorInputView(&src_tex, &enumerator, &in_view_desc, Some(&mut in_view))
                .expect("CreateVideoProcessorInputView");
        }
        let in_view = in_view.expect("in_view");

        let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut out_view = None;
        // SAFETY: `dst_tex` tiene `D3D11_BIND_RENDER_TARGET`.
        unsafe {
            video_device
                .CreateVideoProcessorOutputView(&dst_tex, &enumerator, &out_view_desc, Some(&mut out_view))
                .expect("CreateVideoProcessorOutputView");
        }
        let out_view = out_view.expect("out_view");

        let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            OutputIndex: 0,
            InputFrameOrField: 0,
            PastFrames: 0,
            FutureFrames: 0,
            ppPastSurfaces: std::ptr::null_mut(),
            pInputSurface: std::mem::ManuallyDrop::new(Some(in_view)),
            ppFutureSurfaces: std::ptr::null_mut(),
            ppPastSurfacesRight: std::ptr::null_mut(),
            pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
            ppFutureSurfacesRight: std::ptr::null_mut(),
        }];
        // SAFETY: Ejecuta VideoProcessorBlt con letterbox `#0D0F14` y libera `ManuallyDrop`.
        let blt_res = unsafe { video_context.VideoProcessorBlt(&processor, &out_view, 0, &streams) };
        // SAFETY: Libera el `ManuallyDrop` de `pInputSurface` para evitar fuga COM.
        let _ = unsafe { std::mem::ManuallyDrop::take(&mut streams[0].pInputSurface) };
        blt_res.expect("VideoProcessorBlt(BGRA letterbox)");

        let mut renderer = PreviewRenderer::new_offscreen(&gpu, out_w, out_h)
            .expect("PreviewRenderer::new_offscreen");
        renderer
            .stage_bgra_texture(&dst_tex, out_w, out_h)
            .expect("stage_bgra_texture");
        let bytes = renderer
            .map_staged_bgra(out_w, out_h)
            .expect("map_staged_bgra");

        // Borde izquierdo (x=8, y=32) debe ser `#0D0F14` en orden BGRA: [0x14, 0x0F, 0x0D, 0xFF].
        let left_off = (32 * out_w as usize + 8) * 4;
        let left_px = &bytes[left_off..left_off + 4];
        for (ch, expected) in [0x14u8, 0x0F, 0x0D].iter().enumerate() {
            let diff = left_px[ch].abs_diff(*expected);
            assert!(
                diff <= 2,
                "letterbox channel {ch} mismatch: actual={left_px:?}, expected BGRA=[20, 15, 13, 255]"
            );
        }
        // Centro (x=64, y=32) debe ser blanco.
        let center_off = (32 * out_w as usize + 64) * 4;
        let center_px = &bytes[center_off..center_off + 4];
        assert!(center_px[0] >= 250 && center_px[1] >= 250 && center_px[2] >= 250);
    }
}
