// SPDX-License-Identifier: GPL-3.0-only
//! Captura de pantalla zero-copy en Windows con DXGI Desktop Duplication
//! y conversión BGRA → NV12 + escalado en GPU mediante `ID3D11VideoProcessor`.

use super::camera::{CameraCapture, CameraGpuTexture};
use super::compositor::{CanvasCompositor, LayerKind, LayerSpec, LiveTextureMap};
use super::gpu::GpuDevice;
use super::webview::{WebViewCapture, WebViewGpuTexture};
use super::window_capture::WindowCapture;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_16_235, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_OPTIMAL_QUALITY, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device, ID3D11DeviceContext, ID3D11RenderTargetView,
    ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor,
    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView,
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
use windows::core::Interface;

const VERTICAL_WIDTH: u32 = 1080;
const VERTICAL_HEIGHT: u32 = 1920;
const LIVE_SOURCE_RETRY_INTERVAL: Duration = Duration::from_secs(2);

struct CameraSlot {
    capture: Option<CameraCapture>,
    gpu_tex: Option<CameraGpuTexture>,
    next_retry: Instant,
}

struct WindowSlot {
    capture: Option<WindowCapture>,
    next_retry: Instant,
}

struct WebSlot {
    url: String,
    width: u32,
    height: u32,
    reload_nonce: u64,
    capture: Option<WebViewCapture>,
    gpu_tex: Option<WebViewGpuTexture>,
    next_retry: Instant,
}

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
    /// Factor multiplicativo horizontal sobre el encuadre base (`0.25..=2.0`, por defecto `1.0`).
    pub scale_x: f32,
    /// Factor multiplicativo vertical sobre el encuadre base (`0.25..=2.0`, por defecto `1.0`).
    pub scale_y: f32,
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

    /// Construye una transformación con escala uniforme (`scale_x == scale_y`).
    pub const fn uniform(
        mode: CaptureScaleMode,
        scale: f32,
        offset_x: f32,
        offset_y: f32,
    ) -> Self {
        Self {
            mode,
            scale_x: scale,
            scale_y: scale,
            offset_x,
            offset_y,
        }
    }

    /// Devuelve una copia con `scale_x`, `scale_y`, `offset_x` y `offset_y` acotados y finitos.
    pub fn sanitized(self) -> Self {
        Self {
            mode: self.mode,
            scale_x: if self.scale_x.is_finite() {
                self.scale_x.clamp(Self::MIN_SCALE, Self::MAX_SCALE)
            } else {
                1.0
            },
            scale_y: if self.scale_y.is_finite() {
                self.scale_y.clamp(Self::MIN_SCALE, Self::MAX_SCALE)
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
            && (self.scale_x - 1.0).abs() < 1e-4
            && (self.scale_y - 1.0).abs() < 1e-4
            && self.offset_x.abs() < 1e-4
            && self.offset_y.abs() < 1e-4
    }
}

impl Default for CaptureTransform {
    fn default() -> Self {
        Self {
            mode: CaptureScaleMode::Fit,
            scale_x: 1.0,
            scale_y: 1.0,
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
    let dst_w = (sw * base_scale * t.scale_x).round().max(1.0);
    let dst_h = (sh * base_scale * t.scale_y).round().max(1.0);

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
#[cfg(test)]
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

/// Capturador de monitor zero-copy en GPU:
/// DXGI → `CanvasCompositor` (shader D3D11 Catmull-Rom + rotación + `#0D0F14` letterbox → BGRA)
/// → `ID3D11VideoProcessor` 1:1 (BGRA → NV12 BT.709 para Media Foundation H.264).
pub struct DesktopCapture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    video_context: ID3D11VideoContext,
    _enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    compositor: CanvasCompositor,
    nv12_output: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
    bgra_output: ID3D11Texture2D,
    bgra_rtv: ID3D11RenderTargetView,
    bgra_vp_input_view: ID3D11VideoProcessorInputView,
    last_desktop_tex: Option<ID3D11Texture2D>,
    last_desktop_rtv: Option<ID3D11RenderTargetView>,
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
    transform_dirty: bool,
    custom_layers: Option<Vec<LayerSpec>>,
    layers_dirty: bool,
    vertical_enabled: bool,
    vertical_layers: Vec<LayerSpec>,
    vertical_bgra_output: Option<ID3D11Texture2D>,
    vertical_bgra_rtv: Option<ID3D11RenderTargetView>,
    vertical_nv12_output: Option<ID3D11Texture2D>,
    vertical_vp_enum: Option<ID3D11VideoProcessorEnumerator>,
    vertical_processor: Option<ID3D11VideoProcessor>,
    vertical_vp_in_view: Option<ID3D11VideoProcessorInputView>,
    vertical_vp_out_view: Option<ID3D11VideoProcessorOutputView>,
    camera_slots: HashMap<String, CameraSlot>,
    window_slots: HashMap<u64, WindowSlot>,
    web_slots: HashMap<u64, WebSlot>,
    live_textures: LiveTextureMap,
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

        // El `ID3D11VideoProcessor` opera SIEMPRE 1:1 (`out_width x out_height` BGRA → NV12 BT.709)
        // sobre `bgra_output` ya compuesto por `CanvasCompositor`, evitando errores `0x80070057`
        // y bugs de `VideoProcessorSetStreamDestRect` en drivers AMD/Intel.
        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            InputWidth: out_width,
            InputHeight: out_height,
            OutputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            OutputWidth: out_width,
            OutputHeight: out_height,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_QUALITY,
        };
        // SAFETY: `video_device` es COM válido; `content_desc` describe el flujo progresivo 1:1.
        let enumerator = unsafe {
            video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .map_err(|e| format!("CreateVideoProcessorEnumerator failed: {e}"))?
        };
        // SAFETY: Crea el procesador de vídeo hardware índice 0 para conversión BGRA → NV12.
        let processor = unsafe {
            video_device
                .CreateVideoProcessor(&enumerator, 0)
                .map_err(|e| format!("CreateVideoProcessor(NV12) failed: {e}"))?
        };

        let full_rect = RECT {
            left: 0,
            top: 0,
            right: out_width as i32,
            bottom: out_height as i32,
        };
        // SAFETY: `video_context` y `processor` son COM válidos; rectángulos 1:1 cubren el lienzo completo.
        unsafe {
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&full_rect));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&full_rect));
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&full_rect));
        }
        configure_video_processor_color_space(&video_context, &processor);

        let compositor = CanvasCompositor::new(gpu.device())?;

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

        // Textura BGRA reutilizable en VRAM a resolución completa del lienzo (sin submuestra 4:2:0):
        // destino de `CanvasCompositor`, fuente del preview GPUI y entrada 1:1 del VideoProcessor NV12.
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

        let mut bgra_rtv: Option<ID3D11RenderTargetView> = None;
        // SAFETY: `bgra_output` tiene `D3D11_BIND_RENDER_TARGET`.
        unsafe {
            gpu.device()
                .CreateRenderTargetView(&bgra_output, None, Some(&mut bgra_rtv))
                .map_err(|e| format!("CreateRenderTargetView(BGRA output) failed: {e}"))?;
        }
        let bgra_rtv = bgra_rtv.ok_or_else(|| "CreateRenderTargetView(BGRA) returned null".to_string())?;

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
        let mut bgra_vp_input_view: Option<ID3D11VideoProcessorInputView> = None;
        // SAFETY: `bgra_output` es `B8G8R8A8_UNORM`, `MiscFlags = 0`, y coincide 1:1 con `enumerator`.
        unsafe {
            video_device
                .CreateVideoProcessorInputView(
                    &bgra_output,
                    &enumerator,
                    &in_view_desc,
                    Some(&mut bgra_vp_input_view),
                )
                .map_err(|e| format!("CreateVideoProcessorInputView(BGRA output) failed: {e}"))?;
        }
        let bgra_vp_input_view = bgra_vp_input_view
            .ok_or_else(|| "CreateVideoProcessorInputView(BGRA output) returned null".to_string())?;

        Ok(Self {
            device: gpu.device().clone(),
            context: gpu.context().clone(),
            duplication,
            video_context,
            _enumerator: enumerator,
            processor,
            compositor,
            nv12_output,
            output_view,
            bgra_output,
            bgra_rtv,
            bgra_vp_input_view,
            last_desktop_tex: None,
            last_desktop_rtv: None,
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
            transform: CaptureTransform::default(),
            transform_dirty: false,
            custom_layers: None,
            layers_dirty: false,
            vertical_enabled: false,
            vertical_layers: Vec::new(),
            vertical_bgra_output: None,
            vertical_bgra_rtv: None,
            vertical_nv12_output: None,
            vertical_vp_enum: None,
            vertical_processor: None,
            vertical_vp_in_view: None,
            vertical_vp_out_view: None,
            camera_slots: HashMap::new(),
            window_slots: HashMap::new(),
            web_slots: HashMap::new(),
            live_textures: HashMap::new(),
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

    /// Actualiza en tiempo real la transformación de encuadre (`Fit`/`Fill`, `scale_x/y`, `offset_x/y`).
    /// El siguiente ciclo de captura re-renderiza inmediatamente incluso si el escritorio está estático.
    pub fn set_transform(&mut self, transform: CaptureTransform) {
        let sanitized = transform.sanitized();
        if self.transform == sanitized {
            return;
        }
        self.transform = sanitized;
        self.transform_dirty = true;
    }

    /// Configura la lista multicapa del lienzo horizontal y marca `layers_dirty = true`.
    pub fn set_layers(&mut self, layers: Vec<LayerSpec>) {
        self.custom_layers = Some(layers);
        self.layers_dirty = true;
        self.sync_live_sources();
    }

    /// Configura el lienzo vertical secundario (1080×1920), reservando perezosamente su
    /// textura BGRA + RTV cuando `enabled == true`.
    pub fn set_vertical_layers(&mut self, enabled: bool, layers: Vec<LayerSpec>) {
        self.vertical_enabled = enabled;
        self.vertical_layers = layers;
        self.layers_dirty = true;
        if enabled
            && self.vertical_bgra_output.is_none()
            && let Err(err) = self.ensure_vertical_target()
        {
            log::error!("DesktopCapture::set_vertical_layers target alloc failed: {err}");
        }
        self.sync_live_sources();
    }

    /// Sincroniza las sesiones activas de `CameraCapture`, `WindowCapture` y `WebViewCapture`
    /// con las capas actualmente presentes en los lienzos horizontal y vertical.
    fn sync_live_sources(&mut self) {
        let mut wanted_cameras: HashSet<String> = HashSet::new();
        let mut wanted_windows: HashSet<u64> = HashSet::new();
        let mut wanted_webs: HashMap<u64, (String, u32, u32, u64)> = HashMap::new();

        let horiz = self.custom_layers.as_deref().unwrap_or(&[]);
        let vert = if self.vertical_enabled {
            self.vertical_layers.as_slice()
        } else {
            &[]
        };

        for layer in horiz.iter().chain(vert.iter()) {
            if !layer.visible {
                continue;
            }
            match &layer.kind {
                LayerKind::Camera { device_id } => {
                    wanted_cameras.insert(device_id.clone());
                }
                LayerKind::Window { hwnd_id } if *hwnd_id != 0 => {
                    wanted_windows.insert(*hwnd_id);
                }
                LayerKind::Web {
                    url,
                    width,
                    height,
                    reload_nonce,
                } if !url.trim().is_empty() => {
                    wanted_webs
                        .entry(layer.id)
                        .or_insert_with(|| (url.clone(), *width, *height, *reload_nonce));
                }
                _ => {}
            }
        }

        self.camera_slots.retain(|id, _| wanted_cameras.contains(id));
        self.window_slots
            .retain(|hwnd, _| wanted_windows.contains(hwnd));
        self.web_slots.retain(|id, _| wanted_webs.contains_key(id));

        let now = Instant::now();
        for device_id in wanted_cameras {
            self.camera_slots
                .entry(device_id)
                .or_insert_with(|| CameraSlot {
                    capture: None,
                    gpu_tex: None,
                    next_retry: now,
                });
        }
        for hwnd_id in wanted_windows {
            self.window_slots
                .entry(hwnd_id)
                .or_insert_with(|| WindowSlot {
                    capture: None,
                    next_retry: now,
                });
        }
        for (layer_id, (url, width, height, reload_nonce)) in wanted_webs {
            if let Some(slot) = self.web_slots.get_mut(&layer_id) {
                let url_changed = slot.url != url;
                let size_changed = slot.width != width || slot.height != height;
                let reload_requested = slot.reload_nonce != reload_nonce;
                if url_changed {
                    slot.url = url.clone();
                    if let Some(cap) = slot.capture.as_ref() {
                        if let Err(err) = cap.set_url(&url) {
                            log::warn!("WebView2 set_url failed: {err}");
                        }
                    } else {
                        slot.next_retry = now;
                    }
                }
                if size_changed {
                    slot.width = width;
                    slot.height = height;
                    if let Some(cap) = slot.capture.as_ref() {
                        cap.resize(width, height);
                    }
                }
                if reload_requested {
                    slot.reload_nonce = reload_nonce;
                    if let Some(cap) = slot.capture.as_ref() {
                        cap.reload();
                    } else {
                        slot.next_retry = now;
                    }
                }
            } else {
                self.web_slots.insert(
                    layer_id,
                    WebSlot {
                        url,
                        width,
                        height,
                        reload_nonce,
                        capture: None,
                        gpu_tex: None,
                        next_retry: now,
                    },
                );
            }
        }
    }

    /// Sondea todas las cámaras, ventanas y fuentes WebView2 activas, sube frames nuevos a GPU y
    /// reconstruye `self.live_textures` indexado por `LayerSpec::id`. Devuelve `true` si algún
    /// origen entregó un frame nuevo.
    fn poll_live_sources(&mut self) -> bool {
        if self.camera_slots.is_empty()
            && self.window_slots.is_empty()
            && self.web_slots.is_empty()
        {
            if !self.live_textures.is_empty() {
                self.live_textures.clear();
            }
            return false;
        }

        let now = Instant::now();
        let mut any_updated = false;

        for (device_id, slot) in &mut self.camera_slots {
            if let Some(cap) = slot.capture.as_ref()
                && !cap.is_alive()
            {
                if let Some(err) = cap.last_error() {
                    log::warn!("Camera '{}' disconnected ({err}); will retry", cap.device_name());
                }
                slot.capture = None;
                slot.next_retry = now + LIVE_SOURCE_RETRY_INTERVAL;
            }
            if slot.capture.is_none() && now >= slot.next_retry {
                let query = if device_id.is_empty() {
                    None
                } else {
                    Some(device_id.as_str())
                };
                match CameraCapture::open(query) {
                    Ok(cap) => {
                        slot.capture = Some(cap);
                    }
                    Err(err) => {
                        log::debug!("CameraCapture::open({device_id}) deferred: {err}");
                        slot.next_retry = now + LIVE_SOURCE_RETRY_INTERVAL;
                    }
                }
            }
            if let Some(cap) = slot.capture.as_ref() {
                match cap.upload_latest_to_gpu(&self.device, &self.context, &mut slot.gpu_tex) {
                    Ok(true) => any_updated = true,
                    Ok(false) => {}
                    Err(err) => {
                        log::warn!("Camera GPU upload failed: {err}");
                    }
                }
            }
        }

        for (&hwnd_id, slot) in &mut self.window_slots {
            if slot.capture.is_none() && now >= slot.next_retry {
                match WindowCapture::open_from_device(&self.device, &self.context, hwnd_id) {
                    Ok(cap) => {
                        slot.capture = Some(cap);
                    }
                    Err(err) => {
                        log::debug!("WindowCapture::open(0x{hwnd_id:x}) deferred: {err}");
                        slot.next_retry = now + LIVE_SOURCE_RETRY_INTERVAL;
                    }
                }
            }
            if let Some(cap) = slot.capture.as_mut() {
                match cap.poll_frame() {
                    Ok(true) => any_updated = true,
                    Ok(false) => {}
                    Err(err) => {
                        log::warn!("WindowCapture(0x{hwnd_id:x}) stopped: {err}");
                        slot.capture = None;
                        slot.next_retry = now + LIVE_SOURCE_RETRY_INTERVAL;
                    }
                }
            }
        }

        for (&layer_id, slot) in &mut self.web_slots {
            if let Some(cap) = slot.capture.as_ref()
                && !cap.is_alive()
            {
                if let Some(err) = cap.last_error() {
                    log::warn!("WebView2(layer={layer_id}) stopped ({err}); will retry");
                }
                slot.capture = None;
                slot.next_retry = now + LIVE_SOURCE_RETRY_INTERVAL;
            }
            if slot.capture.is_none() && now >= slot.next_retry {
                match WebViewCapture::open(&slot.url, slot.width, slot.height) {
                    Ok(cap) => {
                        slot.capture = Some(cap);
                    }
                    Err(err) => {
                        log::warn!("WebViewCapture::open({}) deferred: {err}", slot.url);
                        slot.next_retry = now + LIVE_SOURCE_RETRY_INTERVAL * 3;
                    }
                }
            }
            if let Some(cap) = slot.capture.as_ref() {
                match cap.upload_latest_to_gpu(&self.device, &self.context, &mut slot.gpu_tex) {
                    Ok(true) => any_updated = true,
                    Ok(false) => {}
                    Err(err) => {
                        log::warn!("WebView2 GPU upload failed: {err}");
                    }
                }
            }
        }

        self.live_textures.clear();
        let horiz = self.custom_layers.as_deref().unwrap_or(&[]);
        let vert = if self.vertical_enabled {
            self.vertical_layers.as_slice()
        } else {
            &[]
        };
        for layer in horiz.iter().chain(vert.iter()) {
            if !layer.visible || self.live_textures.contains_key(&layer.id) {
                continue;
            }
            match &layer.kind {
                LayerKind::Camera { device_id } => {
                    if let Some(slot) = self.camera_slots.get(device_id)
                        && let Some(gpu_tex) = slot.gpu_tex.as_ref()
                    {
                        let (w, h) = gpu_tex.size();
                        self.live_textures
                            .insert(layer.id, (gpu_tex.texture().clone(), w, h));
                    }
                }
                LayerKind::Window { hwnd_id } => {
                    if let Some(slot) = self.window_slots.get(hwnd_id)
                        && let Some(cap) = slot.capture.as_ref()
                        && let Some((tex, w, h)) = cap.latest_texture()
                    {
                        self.live_textures.insert(layer.id, (tex.clone(), w, h));
                    }
                }
                LayerKind::Web { .. } => {
                    if let Some(slot) = self.web_slots.get(&layer.id)
                        && let Some(gpu_tex) = slot.gpu_tex.as_ref()
                    {
                        let (w, h) = gpu_tex.size();
                        self.live_textures
                            .insert(layer.id, (gpu_tex.texture().clone(), w, h));
                    }
                }
                _ => {}
            }
        }

        any_updated
    }

    /// Devuelve el mapa `(layer_id -> (width, height))` de las texturas de cámara/ventana activas.
    pub fn live_source_sizes(&self) -> HashMap<u64, (u32, u32)> {
        self.live_textures
            .iter()
            .map(|(&id, (_, w, h))| (id, (*w, *h)))
            .collect()
    }

    pub fn vertical_enabled(&self) -> bool {
        self.vertical_enabled
    }

    pub fn vertical_size(&self) -> (u32, u32) {
        (VERTICAL_WIDTH, VERTICAL_HEIGHT)
    }

    pub fn vertical_bgra_texture(&self) -> Option<&ID3D11Texture2D> {
        self.vertical_bgra_output.as_ref()
    }

    /// Copia el último lienzo vertical BGRA (1080×1920) en VRAM hacia `slot` (no-op si no está activo o `!has_frame`).
    pub fn copy_vertical_preview_to(
        &self,
        slot: &super::preview::PreviewFrameSlot,
    ) -> Result<(), String> {
        if !self.has_frame || !self.vertical_enabled {
            return Ok(());
        }
        if let Some(tex) = self.vertical_bgra_output.as_ref() {
            slot.update_from_bgra(tex)?;
        }
        Ok(())
    }

    fn ensure_vertical_target(&mut self) -> Result<(), String> {
        if self.vertical_bgra_output.is_some() && self.vertical_bgra_rtv.is_some() {
            return Ok(());
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: VERTICAL_WIDTH,
            Height: VERTICAL_HEIGHT,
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
        // SAFETY: `self.device` es COM válido; crea textura BGRA 1080×1920 en VRAM.
        unsafe {
            self.device
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .map_err(|e| format!("CreateTexture2D(vertical BGRA output) failed: {e}"))?;
        }
        let tex = tex
            .ok_or_else(|| "CreateTexture2D(vertical BGRA output) returned null".to_string())?;
        let mut rtv: Option<ID3D11RenderTargetView> = None;
        // SAFETY: `tex` tiene `D3D11_BIND_RENDER_TARGET`.
        unsafe {
            self.device
                .CreateRenderTargetView(&tex, None, Some(&mut rtv))
                .map_err(|e| format!("CreateRenderTargetView(vertical BGRA output) failed: {e}"))?;
        }
        let rtv = rtv.ok_or_else(|| {
            "CreateRenderTargetView(vertical BGRA output) returned null".to_string()
        })?;
        self.vertical_bgra_output = Some(tex);
        self.vertical_bgra_rtv = Some(rtv);
        Ok(())
    }

    fn ensure_vertical_nv12_target(&mut self) -> Result<(), String> {
        self.ensure_vertical_target()?;
        if self.vertical_nv12_output.is_some()
            && self.vertical_processor.is_some()
            && self.vertical_vp_in_view.is_some()
            && self.vertical_vp_out_view.is_some()
        {
            return Ok(());
        }
        let bgra_tex = self
            .vertical_bgra_output
            .as_ref()
            .ok_or_else(|| "vertical_bgra_output not initialized".to_string())?;
        let video_device: ID3D11VideoDevice = self
            .device
            .cast()
            .map_err(|e| format!("ID3D11Device -> ID3D11VideoDevice failed: {e}"))?;

        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            InputWidth: VERTICAL_WIDTH,
            InputHeight: VERTICAL_HEIGHT,
            OutputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            OutputWidth: VERTICAL_WIDTH,
            OutputHeight: VERTICAL_HEIGHT,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_QUALITY,
        };
        // SAFETY: `video_device` es COM válido; crea enumerador 1:1 1080×1920.
        let enumerator = unsafe {
            video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .map_err(|e| format!("CreateVideoProcessorEnumerator(vertical) failed: {e}"))?
        };
        // SAFETY: Crea el procesador de vídeo hardware índice 0 para BGRA → NV12 vertical.
        let processor = unsafe {
            video_device
                .CreateVideoProcessor(&enumerator, 0)
                .map_err(|e| format!("CreateVideoProcessor(vertical) failed: {e}"))?
        };
        let full_rect = RECT {
            left: 0,
            top: 0,
            right: VERTICAL_WIDTH as i32,
            bottom: VERTICAL_HEIGHT as i32,
        };
        // SAFETY: `self.video_context` y `processor` son COM válidos; rectángulos 1:1.
        unsafe {
            self.video_context
                .VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&full_rect));
            self.video_context
                .VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&full_rect));
            self.video_context
                .VideoProcessorSetOutputTargetRect(&processor, true, Some(&full_rect));
        }
        configure_video_processor_color_space(&self.video_context, &processor);

        let nv12_desc = D3D11_TEXTURE2D_DESC {
            Width: VERTICAL_WIDTH,
            Height: VERTICAL_HEIGHT,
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
        // SAFETY: `self.device` es COM válido; asigna textura NV12 1080×1920 en VRAM.
        unsafe {
            self.device
                .CreateTexture2D(&nv12_desc, None, Some(&mut nv12_tex))
                .map_err(|e| format!("CreateTexture2D(vertical NV12) failed: {e}"))?;
        }
        let nv12_tex =
            nv12_tex.ok_or_else(|| "CreateTexture2D(vertical NV12) returned null".to_string())?;

        let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut out_view: Option<ID3D11VideoProcessorOutputView> = None;
        // SAFETY: `nv12_tex` tiene `D3D11_BIND_RENDER_TARGET` y coincide con `enumerator`.
        unsafe {
            video_device
                .CreateVideoProcessorOutputView(
                    &nv12_tex,
                    &enumerator,
                    &out_view_desc,
                    Some(&mut out_view),
                )
                .map_err(|e| format!("CreateVideoProcessorOutputView(vertical NV12) failed: {e}"))?;
        }
        let out_view = out_view
            .ok_or_else(|| "CreateVideoProcessorOutputView(vertical NV12) returned null".to_string())?;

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
        let mut in_view: Option<ID3D11VideoProcessorInputView> = None;
        // SAFETY: `bgra_tex` es `B8G8R8A8_UNORM` 1080×1920 y coincide con `enumerator`.
        unsafe {
            video_device
                .CreateVideoProcessorInputView(
                    bgra_tex,
                    &enumerator,
                    &in_view_desc,
                    Some(&mut in_view),
                )
                .map_err(|e| format!("CreateVideoProcessorInputView(vertical BGRA) failed: {e}"))?;
        }
        let in_view = in_view
            .ok_or_else(|| "CreateVideoProcessorInputView(vertical BGRA) returned null".to_string())?;

        self.vertical_nv12_output = Some(nv12_tex);
        self.vertical_vp_enum = Some(enumerator);
        self.vertical_processor = Some(processor);
        self.vertical_vp_in_view = Some(in_view);
        self.vertical_vp_out_view = Some(out_view);
        Ok(())
    }

    /// Convierte 1:1 en GPU (`BT.709`) la textura vertical compuesta (`1080×1920` BGRA) a NV12
    /// y devuelve la textura NV12 en VRAM lista para codificación hardware zero-copy.
    pub fn convert_vertical_to_nv12(&mut self) -> Result<&ID3D11Texture2D, String> {
        self.ensure_vertical_nv12_target()?;
        let in_view = self
            .vertical_vp_in_view
            .as_ref()
            .ok_or_else(|| "vertical_vp_in_view missing".to_string())?
            .clone();
        let out_view = self
            .vertical_vp_out_view
            .as_ref()
            .ok_or_else(|| "vertical_vp_out_view missing".to_string())?;
        let proc = self
            .vertical_processor
            .as_ref()
            .ok_or_else(|| "vertical_processor missing".to_string())?;

        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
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
        };
        let mut streams = [stream];

        // SAFETY: `VideoProcessorBlt` convierte 1:1 `vertical_bgra_output` → `vertical_nv12_output` en GPU.
        let res = unsafe {
            self.video_context
                .VideoProcessorBlt(proc, out_view, 0, &streams)
                .map_err(|e| format!("VideoProcessorBlt(vertical NV12) failed: {e}"))
        };
        // SAFETY: Liberamos el `ManuallyDrop` de `pInputSurface` para evitar fuga COM.
        let _ = unsafe { std::mem::ManuallyDrop::take(&mut streams[0].pInputSurface) };
        res?;
        self.vertical_nv12_output
            .as_ref()
            .ok_or_else(|| "vertical_nv12_output missing".to_string())
    }

    /// Re-compone inmediatamente el último frame en VRAM con las capas/transformación actuales sin
    /// esperar a `AcquireNextFrame` (latencia mínima al arrastrar/redimensionar en la UI).
    pub fn recomposite_now(&mut self) -> Result<bool, String> {
        let live_updated = self.poll_live_sources();
        if !self.transform_dirty && !self.layers_dirty && !live_updated {
            return Ok(false);
        }
        let cached = self.last_desktop_tex.clone();
        if cached.is_none() && self.custom_layers.is_none() {
            return Ok(false);
        }
        self.composite_all(cached.as_ref())?;
        self.has_frame = true;
        self.transform_dirty = false;
        self.layers_dirty = false;
        Ok(true)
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

    /// Compone el lienzo horizontal (multicapa o `Desktop` clásico) → `bgra_output`, convierte
    /// `bgra_output` → `nv12_output` 1:1 en GPU y, si `vertical_enabled`, compone también el
    /// lienzo vertical 1080×1920 con la misma textura de escritorio.
    fn composite_all(&mut self, clean_tex: Option<&ID3D11Texture2D>) -> Result<(), String> {
        if self.vertical_enabled {
            self.ensure_vertical_target()?;
        }

        let desktop = clean_tex.map(|t| (t, self.src_width, self.src_height));
        let default_layers;
        let horiz_layers: &[LayerSpec] = match self.custom_layers.as_deref() {
            Some(layers) => layers,
            None => {
                default_layers = [LayerSpec::desktop(0, self.rotation, self.transform)];
                &default_layers
            }
        };

        if self.vertical_enabled {
            self.compositor.composite_layers_no_prune(
                &self.device,
                &self.context,
                desktop,
                Some(&self.live_textures),
                &self.bgra_rtv,
                self.out_width,
                self.out_height,
                horiz_layers,
            )?;
            if let Some(vert_rtv) = self.vertical_bgra_rtv.as_ref() {
                self.compositor.composite_layers_no_prune(
                    &self.device,
                    &self.context,
                    desktop,
                    Some(&self.live_textures),
                    vert_rtv,
                    VERTICAL_WIDTH,
                    VERTICAL_HEIGHT,
                    &self.vertical_layers,
                )?;
            }
            self.compositor
                .prune_unused_images(&[horiz_layers, &self.vertical_layers]);
        } else {
            self.compositor.composite_layers_with_live(
                &self.device,
                &self.context,
                desktop,
                &self.live_textures,
                &self.bgra_rtv,
                self.out_width,
                self.out_height,
                horiz_layers,
            )?;
        }

        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            OutputIndex: 0,
            InputFrameOrField: 0,
            PastFrames: 0,
            FutureFrames: 0,
            ppPastSurfaces: std::ptr::null_mut(),
            pInputSurface: std::mem::ManuallyDrop::new(Some(self.bgra_vp_input_view.clone())),
            ppFutureSurfaces: std::ptr::null_mut(),
            ppPastSurfacesRight: std::ptr::null_mut(),
            pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
            ppFutureSurfacesRight: std::ptr::null_mut(),
        };
        let mut streams = [stream];

        // SAFETY: `VideoProcessorBlt` convierte 1:1 `bgra_output` → `nv12_output` BT.709 en GPU.
        let nv12_res = unsafe {
            self.video_context
                .VideoProcessorBlt(&self.processor, &self.output_view, 0, &streams)
                .map_err(|e| format!("VideoProcessorBlt(NV12) failed: {e}"))
        };
        // SAFETY: Liberamos el `ManuallyDrop` de `pInputSurface` para evitar fuga COM.
        let _ = unsafe { std::mem::ManuallyDrop::take(&mut streams[0].pInputSurface) };
        nv12_res
    }

    /// Inspecciona `desktop_tex.GetDesc()` y copia/convierte el frame a `last_desktop_tex`
    /// (`DXGI_FORMAT_B8G8R8A8_UNORM` limpia en VRAM) para composición y re-renderizado estático.
    fn prepare_clean_input_texture(
        &mut self,
        desktop_tex: &ID3D11Texture2D,
    ) -> Result<ID3D11Texture2D, String> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `desktop_tex` es una textura D3D11 válida y `desc` es memoria escribible.
        unsafe {
            desktop_tex.GetDesc(&mut desc);
        }

        let tex_w = desc.Width.max(2);
        let tex_h = desc.Height.max(2);
        let next_rotation = effective_stream_rotation(
            self.raw_rotation,
            tex_w,
            tex_h,
            self.logical_desktop_size,
        );
        self.src_width = tex_w;
        self.src_height = tex_h;
        self.rotation = next_rotation;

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
            let cached =
                cached.ok_or_else(|| "CreateTexture2D(clean BGRA input) returned null".to_string())?;
            let mut cached_rtv: Option<ID3D11RenderTargetView> = None;
            // SAFETY: `cached` tiene `D3D11_BIND_RENDER_TARGET`.
            unsafe {
                self.device
                    .CreateRenderTargetView(&cached, None, Some(&mut cached_rtv))
                    .map_err(|e| format!("CreateRenderTargetView(clean BGRA input) failed: {e}"))?;
            }
            self.last_desktop_tex = Some(cached);
            self.last_desktop_rtv = cached_rtv;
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
        } else if let Some(rtv) = self.last_desktop_rtv.clone() {
            self.compositor.blit_1to1(
                &self.device,
                &self.context,
                desktop_tex,
                &rtv,
                tex_w,
                tex_h,
            )?;
        }

        Ok(clean_tex)
    }

    /// Captura el siguiente frame del escritorio y lo convierte a NV12 + BGRA en GPU (zero-copy).
    ///
    /// Si el escritorio no cambió dentro de `timeout_ms` (`DXGI_ERROR_WAIT_TIMEOUT`) y ya
    /// existe un frame previo, reutiliza el frame en VRAM (o re-aplica `CaptureTransform` si cambió).
    pub fn capture_nv12(&mut self, timeout_ms: u32) -> Result<&ID3D11Texture2D, String> {
        let live_updated = self.poll_live_sources();

        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;

        // SAFETY: `AcquireNextFrame` devuelve la textura del escritorio en `resource` si hubo cambios.
        let acquire_res = unsafe {
            self.duplication
                .AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource)
        };

        match acquire_res {
            Ok(()) => {
                // Copiamos la superficie del escritorio a nuestra textura privada y soltamos
                // `ReleaseFrame()` + `Flush()` ANTES de componer/convertir NV12 para no retener
                // el swapchain del DWM/MPO (evita bucles de 3-4 frames en vídeo de Chrome/AMD).
                let clean_res = (|| -> Result<ID3D11Texture2D, String> {
                    let res = resource
                        .ok_or_else(|| "AcquireNextFrame succeeded with null resource".to_string())?;
                    let desktop_tex: ID3D11Texture2D = res
                        .cast()
                        .map_err(|e| format!("IDXGIResource -> ID3D11Texture2D failed: {e}"))?;
                    let clean_tex = self.prepare_clean_input_texture(&desktop_tex)?;
                    // SAFETY: Enviar `CopyResource` a la cola GPU antes de liberar el frame DXGI.
                    unsafe {
                        self.context.Flush();
                    }
                    Ok(clean_tex)
                })();

                // SAFETY: Toda llamada exitosa a `AcquireNextFrame` debe emparejarse con `ReleaseFrame`.
                unsafe {
                    let _ = self.duplication.ReleaseFrame();
                }

                let clean_tex = clean_res?;
                self.composite_all(Some(&clean_tex))?;
                self.has_frame = true;
                self.transform_dirty = false;
                self.layers_dirty = false;
                Ok(&self.nv12_output)
            }
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                if self.transform_dirty || self.layers_dirty || live_updated {
                    let cached = self.last_desktop_tex.clone();
                    if cached.is_some() || self.custom_layers.is_some() {
                        self.composite_all(cached.as_ref())?;
                        self.has_frame = true;
                        self.transform_dirty = false;
                        self.layers_dirty = false;
                    }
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
            scale_x: 5.0,
            scale_y: 0.05,
            offset_x: -4.0,
            offset_y: f32::NAN,
        }
        .sanitized();
        assert_eq!(clamped.scale_x, CaptureTransform::MAX_SCALE);
        assert_eq!(clamped.scale_y, CaptureTransform::MIN_SCALE);
        assert_eq!(clamped.offset_x, CaptureTransform::MIN_OFFSET);
        assert_eq!(clamped.offset_y, 0.0);

        // Escala 50% uniforme en 1920x1080 con offset (0.5, 0.0) -> 960x540 centrado en x=1440, y=540.
        let half_shifted = compute_dst_rect(
            1920,
            1080,
            1920,
            1080,
            CaptureTransform::uniform(CaptureScaleMode::Fit, 0.5, 0.5, 0.0),
        );
        assert_eq!(
            half_shifted,
            CaptureRect { left: 960, top: 270, right: 1920, bottom: 810 }
        );

        // Escala no uniforme (free-aspect: scale_x=0.5, scale_y=1.0) -> 960x1080 centrado.
        let stretched = compute_dst_rect(
            1920,
            1080,
            1920,
            1080,
            CaptureTransform {
                mode: CaptureScaleMode::Fit,
                scale_x: 0.5,
                scale_y: 1.0,
                offset_x: 0.0,
                offset_y: 0.0,
            },
        );
        assert_eq!(
            stretched,
            CaptureRect { left: 480, top: 0, right: 1440, bottom: 1080 }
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
    fn canvas_compositor_applies_letterbox_0d0f14_and_shrinks_at_50_percent_scale() {
        let gpu = GpuDevice::new().expect("GPU D3D11 should initialize");
        let src_w = 64u32;
        let src_h = 64u32;
        let out_w = 128u32;
        let out_h = 64u32;

        // Textura fuente cuadrada blanca 64x64 -> en lienzo 128x64:
        // - scale=1.0 Fit: cuadro blanco en x=32..96, y=0..64; pillarbox `#0D0F14` en x=0..32 y 96..128.
        // - scale=0.5 Fit: cuadro blanco en x=48..80, y=16..48; x=40,y=32 pasa a ser `#0D0F14`.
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
        let mut dst_rtv: Option<ID3D11RenderTargetView> = None;
        // SAFETY: `dst_tex` tiene `D3D11_BIND_RENDER_TARGET`.
        unsafe {
            gpu.device()
                .CreateRenderTargetView(&dst_tex, None, Some(&mut dst_rtv))
                .expect("CreateRenderTargetView(dst)");
        }
        let dst_rtv = dst_rtv.expect("dst_rtv");

        let mut compositor = CanvasCompositor::new(gpu.device()).expect("CanvasCompositor::new");
        let mut renderer = PreviewRenderer::new_offscreen(&gpu, out_w, out_h)
            .expect("PreviewRenderer::new_offscreen");

        let assert_bg = |bytes: &[u8], x: usize, y: usize, label: &str| {
            let off = (y * out_w as usize + x) * 4;
            let px = &bytes[off..off + 4];
            for (ch, expected) in [0x14u8, 0x0F, 0x0D].iter().enumerate() {
                let diff = px[ch].abs_diff(*expected);
                assert!(
                    diff <= 2,
                    "{label}: letterbox channel {ch} mismatch at ({x},{y}): actual={px:?}, expected BGRA=[20, 15, 13, 255]"
                );
            }
        };

        // 1) scale=1.0 Fit: x=8 es fondo `#0D0F14`, x=40 y x=64 son blancos.
        compositor
            .composite(
                gpu.device(),
                gpu.context(),
                &src_tex,
                &dst_rtv,
                src_w,
                src_h,
                DisplayRotation::Identity,
                out_w,
                out_h,
                CaptureTransform::default(),
            )
            .expect("composite 100%");
        renderer.stage_bgra_texture(&dst_tex, out_w, out_h).expect("stage 100%");
        let bytes_100 = renderer.map_staged_bgra(out_w, out_h).expect("map 100%");
        assert_bg(&bytes_100, 8, 32, "100% left pillarbox");
        let px_40_100 = &bytes_100[(32 * out_w as usize + 40) * 4..][..4];
        assert!(px_40_100[0] >= 250 && px_40_100[1] >= 250 && px_40_100[2] >= 250);

        // 2) scale=0.5 Fit: el cuadro blanco se encoge a x=48..80, y=16..48; x=40,y=32 DEBE ser `#0D0F14`.
        compositor
            .composite(
                gpu.device(),
                gpu.context(),
                &src_tex,
                &dst_rtv,
                src_w,
                src_h,
                DisplayRotation::Identity,
                out_w,
                out_h,
                CaptureTransform::uniform(CaptureScaleMode::Fit, 0.5, 0.0, 0.0),
            )
            .expect("composite 50%");
        renderer.stage_bgra_texture(&dst_tex, out_w, out_h).expect("stage 50%");
        let bytes_50 = renderer.map_staged_bgra(out_w, out_h).expect("map 50%");
        assert_bg(&bytes_50, 40, 32, "50% shrunk outer margin");
        let center_px = &bytes_50[(32 * out_w as usize + 64) * 4..][..4];
        assert!(center_px[0] >= 250 && center_px[1] >= 250 && center_px[2] >= 250);
    }
}
