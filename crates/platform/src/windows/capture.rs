// SPDX-License-Identifier: GPL-3.0-only
//! Captura de pantalla zero-copy en Windows con DXGI Desktop Duplication
//! y conversión BGRA → NV12 + escalado en GPU mediante `ID3D11VideoProcessor`.

use super::gpu::GpuDevice;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_16_235, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_OPTIMAL_QUALITY, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter, IDXGIDevice, IDXGIOutput1,
    IDXGIOutputDuplication, IDXGIResource,
};
use windows::core::Interface;

/// Capturador de monitor zero-copy en GPU (DXGI → D3D11 VideoProcessor → NV12).
pub struct DesktopCapture {
    duplication: IDXGIOutputDuplication,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    nv12_output: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
    output_index: u32,
    src_width: u32,
    src_height: u32,
    out_width: u32,
    out_height: u32,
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
        let output1: IDXGIOutput1 = output
            .cast()
            .map_err(|e| format!("IDXGIOutput({output_index}) -> IDXGIOutput1 cast failed: {e}"))?;
        // SAFETY: `DuplicateOutput` crea la sesión de duplicación DXGI asociada a `gpu.device()`.
        let duplication = unsafe {
            output1
                .DuplicateOutput(gpu.device())
                .map_err(|e| format!("IDXGIOutput1::DuplicateOutput({output_index}) failed: {e}"))?
        };
        // SAFETY: `GetDesc` devuelve una estructura POD con la resolución exacta de la superficie duplicada.
        let dup_desc = unsafe { duplication.GetDesc() };
        let src_width = dup_desc.ModeDesc.Width.max(2);
        let src_height = dup_desc.ModeDesc.Height.max(2);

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
        // SAFETY: Crea el procesador de vídeo hardware índice 0 sobre `enumerator`.
        let processor = unsafe {
            video_device
                .CreateVideoProcessor(&enumerator, 0)
                .map_err(|e| format!("CreateVideoProcessor failed: {e}"))?
        };

        let src_rect = RECT {
            left: 0,
            top: 0,
            right: src_width as i32,
            bottom: src_height as i32,
        };
        let dst_rect = RECT {
            left: 0,
            top: 0,
            right: out_width as i32,
            bottom: out_height as i32,
        };
        // SAFETY: Fija rectángulos fuente/destino en `video_context` sobre `processor` válido.
        unsafe {
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src_rect));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst_rect));
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst_rect));
        }
        configure_video_processor_color_space(&video_context, &processor);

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
                .map_err(|e| format!("CreateVideoProcessorOutputView failed: {e}"))?;
        }
        let output_view =
            output_view.ok_or_else(|| "CreateVideoProcessorOutputView returned null".to_string())?;

        Ok(Self {
            duplication,
            video_device,
            video_context,
            enumerator,
            processor,
            nv12_output,
            output_view,
            output_index,
            src_width,
            src_height,
            out_width,
            out_height,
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

    /// Copia el último frame NV12 capturado en VRAM hacia `slot` (no-op si `!has_frame`).
    pub fn copy_preview_to(&self, slot: &super::preview::PreviewFrameSlot) -> Result<(), String> {
        if !self.has_frame {
            return Ok(());
        }
        slot.update_from_texture(&self.nv12_output)
    }

    pub fn desktop_size(&self) -> (u32, u32) {
        (self.src_width, self.src_height)
    }

    pub fn output_size(&self) -> (u32, u32) {
        (self.out_width, self.out_height)
    }

    /// Captura el siguiente frame del escritorio y lo convierte a NV12 en GPU (zero-copy).
    ///
    /// Si el escritorio no cambió dentro de `timeout_ms` (`DXGI_ERROR_WAIT_TIMEOUT`) y ya
    /// existe un frame previo, devuelve directamente la textura NV12 en VRAM sin redibujar.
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
                    // SAFETY: `desktop_tex` es una textura DXGI válida mientras dure el lock de `AcquireNextFrame`.
                    unsafe {
                        self.video_device
                            .CreateVideoProcessorInputView(
                                &desktop_tex,
                                &self.enumerator,
                                &in_view_desc,
                                Some(&mut input_view),
                            )
                            .map_err(|e| format!("CreateVideoProcessorInputView failed: {e}"))?;
                    }
                    let input_view = input_view
                        .ok_or_else(|| "CreateVideoProcessorInputView returned null".to_string())?;

                    let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                        Enable: true.into(),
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
                    // SAFETY: `VideoProcessorBlt` ejecuta conversión BGRA → NV12 y escalado en GPU.
                    let blt_res = unsafe {
                        self.video_context
                            .VideoProcessorBlt(&self.processor, &self.output_view, 0, &streams)
                            .map_err(|e| format!("VideoProcessorBlt failed: {e}"))
                    };
                    // SAFETY: Liberamos el `ManuallyDrop` de `pInputSurface` para evitar fuga COM.
                    let _ = unsafe { std::mem::ManuallyDrop::take(&mut streams[0].pInputSurface) };
                    blt_res?;
                    self.has_frame = true;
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
                // Escritorio estático: reutilizamos la textura NV12 ya en VRAM.
                Ok(&self.nv12_output)
            }
            Err(e) => Err(format!("AcquireNextFrame failed: {e}")),
        }
    }

    pub fn has_captured_frame(&self) -> bool {
        self.has_frame
    }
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
}
