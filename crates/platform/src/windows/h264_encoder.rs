// SPDX-License-Identifier: GPL-3.0-only
//! Codificador H.264 por hardware en Windows usando Media Foundation (IMFTransform)
//! con IMFDXGIDeviceManager para entrada zero-copy desde texturas NV12 en Direct3D 11.

use super::gpu::GpuDevice;
use super::mf::MfSession;
use std::collections::VecDeque;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQuality,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVGOPSize, ICodecAPI, IMF2DBuffer,
    IMFActivate, IMFDXGIDeviceManager, IMFMediaEventGenerator, IMFMediaType, IMFSample,
    IMFShutdown, IMFTransform, METransformDrainComplete, METransformHaveOutput, METransformNeedInput,
    MF_EVENT_FLAG_NONE, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO,
    MF_MT_SUBTYPE, MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES,
    MF_MT_YUV_MATRIX, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MFCreateDXGIDeviceManager,
    MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFMediaType_Video, MFNominalRange_16_235, MFTEnumEx, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFSampleExtension_CleanPoint, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MFVideoPrimaries_BT709, MFVideoTransFunc_709,
    MFVideoTransferMatrix_BT709, eAVEncCommonRateControlMode_CBR,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_UI4};
use windows::core::{IUnknown, Interface};

/// Perfil H.264 High (`eAVEncH264VProfile_High`).
const H264_PROFILE_HIGH: u32 = 100;
/// Perfil H.264 Main (`eAVEncH264VProfile_Main`), usado como fallback.
const H264_PROFILE_MAIN: u32 = 77;

/// Configuración del codificador H.264 de Windows.
#[derive(Clone, Copy, Debug)]
pub struct H264EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
}

/// Paquete codificado listo para el muxer FLV/MP4 de Midulive (en formato AVCC).
#[derive(Clone, Debug)]
pub struct EncodedFrame {
    /// `Some(avcc)` en el primer keyframe (o cuando cambian SPS/PPS).
    pub avcc_header: Option<Vec<u8>>,
    /// NALUs con prefijo de longitud de 4 bytes big-endian (formato AVCC).
    pub avcc_data: Vec<u8>,
    pub keyframe: bool,
    pub pts_ms: u32,
}

/// Codificador H.264 nativo de Windows (hardware MFT vía D3D11 DXGI manager, o fallback software).
///
/// El orden de campos garantiza el teardown COM correcto:
/// primero se liberan `event_gen` y `mft`, luego `_dxgi_manager` y al final `_mf` (`MFShutdown`).
pub struct WindowsH264Encoder {
    event_gen: Option<IMFMediaEventGenerator>,
    mft: IMFTransform,
    _dxgi_manager: Option<IMFDXGIDeviceManager>,
    mft_provides_samples: bool,
    output_buf_size: u32,
    width: u32,
    height: u32,
    frame_duration_100ns: i64,
    hardware: bool,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    sent_header: bool,
    pending_frames: VecDeque<EncodedFrame>,
    _mf: MfSession,
}

impl Drop for WindowsH264Encoder {
    fn drop(&mut self) {
        if let Ok(shutdown) = self.mft.cast::<IMFShutdown>() {
            // SAFETY: Los MFT hardware asíncronos (AMF/NVENC/QSV) implementan `IMFShutdown`
            // para detener sus hilos internos antes de liberar sus referencias COM.
            unsafe {
                let _ = shutdown.Shutdown();
            }
        }
    }
}

impl WindowsH264Encoder {
    pub fn new(gpu: &GpuDevice, cfg: H264EncoderConfig) -> Result<Self, String> {
        let mf = MfSession::start()?;

        // Intentar primero hardware MFT (AMF / NVENC / QuickSync) con DXGI Device Manager.
        if let Ok(enc) = Self::create_with_flags(
            gpu,
            cfg,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            true,
            mf,
        ) {
            return Ok(enc);
        }

        // Fallback automático a software MFT si el hardware MFT rechaza el perfil/formato.
        let mf_sw = MfSession::start()?;
        Self::create_with_flags(
            gpu,
            cfg,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            false,
            mf_sw,
        )
    }

    pub fn is_hardware(&self) -> bool {
        self.hardware
    }

    fn create_with_flags(
        gpu: &GpuDevice,
        cfg: H264EncoderConfig,
        flags: windows::Win32::Media::MediaFoundation::MFT_ENUM_FLAG,
        hardware: bool,
        mf: MfSession,
    ) -> Result<Self, String> {
        let mft = activate_first_h264_mft(flags)?;

        // Desbloquear MFT asíncrono si es hardware.
        let mut is_async = false;
        // SAFETY: `mft` es un puntero COM válido recién activado.
        if let Ok(attrs) = unsafe { mft.GetAttributes() } {
            // SAFETY: `attrs` es válido; `GetUINT32` lee un atributo escalar.
            if unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0) != 0 {
                // SAFETY: `SetUINT32` desbloquea el uso asíncrono del MFT.
                unsafe {
                    attrs
                        .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                        .map_err(|e| format!("MF_TRANSFORM_ASYNC_UNLOCK failed: {e}"))?;
                }
                is_async = true;
            }
        }

        let mut dxgi_manager = None;
        if hardware {
            let mut reset_token: u32 = 0;
            let mut mgr: Option<IMFDXGIDeviceManager> = None;
            // SAFETY: `MFCreateDXGIDeviceManager` escribe el token y el puntero COM de salida.
            unsafe {
                MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr)
                    .map_err(|e| format!("MFCreateDXGIDeviceManager failed: {e}"))?;
            }
            let mgr = mgr.ok_or_else(|| "MFCreateDXGIDeviceManager returned null".to_string())?;
            let dev_unk: IUnknown = gpu
                .device()
                .cast()
                .map_err(|e| format!("ID3D11Device -> IUnknown cast failed: {e}"))?;
            // SAFETY: `mgr` y `dev_unk` son COM válidos; `reset_token` coincide con `mgr`.
            unsafe {
                mgr.ResetDevice(&dev_unk, reset_token)
                    .map_err(|e| format!("IMFDXGIDeviceManager::ResetDevice failed: {e}"))?;
                let mgr_raw = mgr.as_raw() as usize;
                let _ = mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr_raw);
            }
            dxgi_manager = Some(mgr);
        }

        // 1. Configurar tipo de salida (H.264 High Profile con fallback a Main Profile).
        let high_type = build_h264_output_type(cfg, H264_PROFILE_HIGH)?;
        // SAFETY: `mft` y `high_type` son COM válidos; stream 0 es la salida principal.
        let out_res = unsafe { mft.SetOutputType(0, &high_type, 0) };
        if let Err(high_err) = out_res {
            log::debug!("SetOutputType(H264 High) rejected ({high_err}); falling back to Main");
            let main_type = build_h264_output_type(cfg, H264_PROFILE_MAIN)?;
            // SAFETY: `mft` y `main_type` son COM válidos; fallback estándar a perfil Main.
            unsafe {
                mft.SetOutputType(0, &main_type, 0)
                    .map_err(|e| format!("SetOutputType(H264) failed: {e}"))?;
            }
        }

        // 2. Configurar tipo de entrada (NV12 BT.709 limited range).
        let in_type = build_nv12_input_type(cfg)?;
        // SAFETY: `mft` y `in_type` son COM válidos; stream 0 es la entrada principal.
        unsafe {
            mft.SetInputType(0, &in_type, 0)
                .map_err(|e| format!("SetInputType(NV12) failed: {e}"))?;
        }

        // 2b. Configurar control de tasa, GOP y calidad vía `ICodecAPI` si el MFT lo soporta.
        configure_codec_api(&mft, cfg);

        // Consultar si el MFT asigna sus propios samples de salida.
        // SAFETY: `GetOutputStreamInfo` devuelve una estructura POD para stream 0.
        let out_info = unsafe {
            mft.GetOutputStreamInfo(0)
                .map_err(|e| format!("GetOutputStreamInfo failed: {e}"))?
        };
        let mft_provides_samples = (out_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        let output_buf_size = out_info.cbSize.max(cfg.width * cfg.height);

        let event_gen = if is_async {
            Some(
                mft.cast::<IMFMediaEventGenerator>()
                    .map_err(|e| format!("MFT async missing IMFMediaEventGenerator: {e}"))?,
            )
        } else {
            None
        };

        // 3. Arrancar streaming en el MFT.
        // SAFETY: Mensajes estándar de inicio de streaming sobre `mft` configurado.
        unsafe {
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| format!("MFT_MESSAGE_NOTIFY_BEGIN_STREAMING failed: {e}"))?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| format!("MFT_MESSAGE_NOTIFY_START_OF_STREAM failed: {e}"))?;
        }

        Ok(Self {
            _mf: mf,
            _dxgi_manager: dxgi_manager,
            mft,
            event_gen,
            mft_provides_samples,
            output_buf_size,
            width: cfg.width,
            height: cfg.height,
            frame_duration_100ns: 10_000_000 / i64::from(cfg.fps.max(1)),
            hardware,
            sps: None,
            pps: None,
            sent_header: false,
            pending_frames: VecDeque::new(),
        })
    }

    /// Codifica una textura NV12 ya residente en la GPU D3D11 (zero-copy).
    pub fn encode_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        pts_ms: u32,
    ) -> Result<Vec<EncodedFrame>, String> {
        let sample = self.sample_from_texture(texture, pts_ms)?;
        self.submit_sample(&sample)?;
        Ok(self.pending_frames.drain(..).collect())
    }

    /// Crea una textura NV12 en la GPU con un patrón animado de barras de color
    /// (útil para `--selftest` sin cámara ni captura).
    pub fn make_test_nv12_texture(
        gpu: &GpuDevice,
        width: u32,
        height: u32,
        frame_idx: u32,
    ) -> Result<ID3D11Texture2D, String> {
        let w = width as usize;
        let h = height as usize;
        let mut nv12 = vec![0u8; w * h * 3 / 2];

        // 8 barras de color BT.709 (Y, U, V) con desplazamiento horizontal suave.
        const BARS: [(u8, u8, u8); 8] = [
            (235, 128, 128), // blanco
            (210, 16, 146),  // amarillo
            (170, 166, 16),  // cian
            (145, 54, 34),   // verde
            (106, 202, 222), // magenta
            (81, 90, 240),   // rojo
            (41, 240, 110),  // azul
            (16, 128, 128),  // negro
        ];
        let shift = (frame_idx as usize * 8) % w.max(1);
        for y in 0..h {
            let row = &mut nv12[y * w..(y + 1) * w];
            for (x, px) in row.iter_mut().enumerate() {
                let bar = (((x + shift) % w) * BARS.len()) / w;
                *px = BARS[bar].0;
            }
        }
        let uv_offset = w * h;
        for y in 0..(h / 2) {
            let row = &mut nv12[uv_offset + y * w..uv_offset + (y + 1) * w];
            for x in (0..w).step_by(2) {
                let bar = (((x + shift) % w) * BARS.len()) / w;
                row[x] = BARS[bar].1;
                row[x + 1] = BARS[bar].2;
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
            pSysMem: nv12.as_ptr() as *const std::ffi::c_void,
            SysMemPitch: width,
            SysMemSlicePitch: (w * h * 3 / 2) as u32,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        // SAFETY: `gpu.device()` es un ID3D11Device válido y `nv12` permanece vivo durante `CreateTexture2D`.
        unsafe {
            gpu.device()
                .CreateTexture2D(&desc, Some(&init), Some(&mut tex))
                .map_err(|e| format!("CreateTexture2D(NV12) failed: {e}"))?;
        }
        tex.ok_or_else(|| "CreateTexture2D returned null".to_string())
    }

    /// Vacía el encoder al terminar la grabación y devuelve los últimos frames pendientes.
    pub fn finish(&mut self) -> Result<Vec<EncodedFrame>, String> {
        // SAFETY: Secuencia estándar de cierre y drenado de Media Foundation.
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }

        if let Some(ev_gen) = self.event_gen.clone() {
            for _ in 0..256 {
                // SAFETY: `GetEvent` devuelve el siguiente evento del MFT asíncrono.
                let event = match unsafe { ev_gen.GetEvent(MF_EVENT_FLAG_NONE) } {
                    Ok(ev) => ev,
                    Err(_) => break,
                };
                // SAFETY: `GetType` devuelve el código de evento Media Foundation.
                let ev_type = unsafe { event.GetType().unwrap_or(0) };
                if ev_type == METransformHaveOutput.0 as u32 {
                    self.pull_one_output()?;
                } else if ev_type == METransformDrainComplete.0 as u32 {
                    break;
                }
            }
        } else {
            while self.pull_one_output().is_ok_and(|got| got) {}
        }

        Ok(self.pending_frames.drain(..).collect())
    }

    fn sample_from_texture(
        &self,
        texture: &ID3D11Texture2D,
        pts_ms: u32,
    ) -> Result<IMFSample, String> {
        // SAFETY: `MFCreateSample` devuelve un nuevo `IMFSample` COM.
        let sample = unsafe { MFCreateSample().map_err(|e| format!("MFCreateSample failed: {e}"))? };
        let tex_unk: IUnknown = texture
            .cast()
            .map_err(|e| format!("ID3D11Texture2D -> IUnknown failed: {e}"))?;
        // SAFETY: `MFCreateDXGISurfaceBuffer` envuelve la textura D3D11 sin copiar píxeles.
        let buffer = unsafe {
            MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &tex_unk, 0, false)
                .map_err(|e| format!("MFCreateDXGISurfaceBuffer failed: {e}"))?
        };
        if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>() {
            // SAFETY: `GetContiguousLength` consulta el tamaño lógico NV12 para `SetCurrentLength`.
            if let Ok(len) = unsafe { buf2d.GetContiguousLength() } {
                // SAFETY: `len` es el tamaño contiguo reportado por el propio buffer 2D.
                unsafe {
                    let _ = buffer.SetCurrentLength(len);
                }
            }
        } else {
            let expected = self.width * self.height * 3 / 2;
            // SAFETY: `expected` es el tamaño exacto de un frame NV12 `width x height`.
            unsafe {
                let _ = buffer.SetCurrentLength(expected);
            }
        }
        // SAFETY: `sample` y `buffer` son COM válidos; tiempos en unidades de 100 ns.
        unsafe {
            sample
                .AddBuffer(&buffer)
                .map_err(|e| format!("IMFSample::AddBuffer failed: {e}"))?;
            sample
                .SetSampleTime(i64::from(pts_ms) * 10_000)
                .map_err(|e| format!("SetSampleTime failed: {e}"))?;
            sample
                .SetSampleDuration(self.frame_duration_100ns)
                .map_err(|e| format!("SetSampleDuration failed: {e}"))?;
        }
        Ok(sample)
    }

    fn submit_sample(&mut self, sample: &IMFSample) -> Result<(), String> {
        if let Some(ev_gen) = self.event_gen.clone() {
            loop {
                // SAFETY: En MFT asíncrono esperamos `METransformNeedInput` drenando cualquier
                // `METransformHaveOutput` que llegue antes.
                let event = unsafe {
                    ev_gen
                        .GetEvent(MF_EVENT_FLAG_NONE)
                        .map_err(|e| format!("IMFMediaEventGenerator::GetEvent failed: {e}"))?
                };
                // SAFETY: `GetType` devuelve el tipo de evento Media Foundation.
                let ev_type = unsafe { event.GetType().map_err(|e| format!("GetType failed: {e}"))? };
                if ev_type == METransformNeedInput.0 as u32 {
                    // SAFETY: El MFT pidió explícitamente una entrada en stream 0.
                    unsafe {
                        self.mft
                            .ProcessInput(0, sample, 0)
                            .map_err(|e| format!("ProcessInput failed: {e}"))?;
                    }
                    break;
                } else if ev_type == METransformHaveOutput.0 as u32 {
                    self.pull_one_output()?;
                }
            }
        } else {
            // SAFETY: MFT síncrono acepta `ProcessInput` directo y luego drenamos `ProcessOutput`.
            unsafe {
                self.mft
                    .ProcessInput(0, sample, 0)
                    .map_err(|e| format!("ProcessInput(sync) failed: {e}"))?;
            }
            while self.pull_one_output()? {}
        }
        Ok(())
    }

    fn pull_one_output(&mut self) -> Result<bool, String> {
        let preallocated_sample = if self.mft_provides_samples {
            None
        } else {
            // SAFETY: `MFCreateSample` crea un nuevo `IMFSample` de salida.
            let sample = unsafe { MFCreateSample().map_err(|e| format!("MFCreateSample(out) failed: {e}"))? };
            // SAFETY: `MFCreateMemoryBuffer` reserva `output_buf_size` bytes para la salida del MFT.
            let buffer = unsafe {
                MFCreateMemoryBuffer(self.output_buf_size)
                    .map_err(|e| format!("MFCreateMemoryBuffer failed: {e}"))?
            };
            // SAFETY: Adjuntamos el buffer recién creado al sample.
            unsafe {
                sample
                    .AddBuffer(&buffer)
                    .map_err(|e| format!("AddBuffer(out) failed: {e}"))?;
            }
            Some(sample)
        };

        let mut output_buffers = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: std::mem::ManuallyDrop::new(preallocated_sample),
            dwStatus: 0,
            pEvents: std::mem::ManuallyDrop::new(None),
        }];
        let mut status: u32 = 0;

        // SAFETY: `output_buffers` apunta a un array válido de 1 elemento; liberamos `ManuallyDrop` abajo.
        let res = unsafe { self.mft.ProcessOutput(0, &mut output_buffers, &mut status) };

        // SAFETY: Tomamos posesión de `pSample` para liberar su referencia COM al salir del ámbito.
        let out_sample = unsafe { std::mem::ManuallyDrop::take(&mut output_buffers[0].pSample) };
        // SAFETY: Tomamos posesión de `pEvents` para liberar cualquier evento COM devuelto por el MFT.
        let _out_events = unsafe { std::mem::ManuallyDrop::take(&mut output_buffers[0].pEvents) };

        if res.is_err() {
            return Ok(false);
        }

        let Some(sample) = out_sample else {
            return Ok(false);
        };

        let (annex_b, pts_ms, clean_point) = read_sample_bytes(&sample)?;
        if let Some(frame) = self.package_annex_b(&annex_b, pts_ms, clean_point) {
            self.pending_frames.push_back(frame);
        }
        Ok(true)
    }

    fn package_annex_b(
        &mut self,
        annex_b: &[u8],
        pts_ms: u32,
        clean_point: bool,
    ) -> Option<EncodedFrame> {
        let nalus = split_annex_b_nalus(annex_b);
        let mut avcc_data = Vec::with_capacity(annex_b.len() + 16);
        let mut is_idr = false;
        let mut header_changed = false;

        for nalu in nalus {
            if nalu.is_empty() {
                continue;
            }
            let nal_type = nalu[0] & 0x1F;
            match nal_type {
                7 => {
                    if self.sps.as_deref() != Some(nalu) {
                        self.sps = Some(nalu.to_vec());
                        header_changed = true;
                    }
                }
                8 => {
                    if self.pps.as_deref() != Some(nalu) {
                        self.pps = Some(nalu.to_vec());
                        header_changed = true;
                    }
                }
                9 => {
                    // Access Unit Delimiter: innecesario en AVCC/MP4.
                }
                _ => {
                    if nal_type == 5 {
                        is_idr = true;
                    }
                    let len = u32::try_from(nalu.len()).ok()?;
                    avcc_data.extend_from_slice(&len.to_be_bytes());
                    avcc_data.extend_from_slice(nalu);
                }
            }
        }

        if avcc_data.is_empty() {
            return None;
        }

        let avcc_header = if (!self.sent_header || header_changed)
            && let (Some(sps), Some(pps)) = (&self.sps, &self.pps)
        {
            self.sent_header = true;
            Some(build_avcc_record(sps, pps))
        } else {
            None
        };

        Some(EncodedFrame {
            avcc_header,
            avcc_data,
            keyframe: is_idr || clean_point,
            pts_ms,
        })
    }
}

fn activate_first_h264_mft(
    flags: windows::Win32::Media::MediaFoundation::MFT_ENUM_FLAG,
) -> Result<IMFTransform, String> {
    let output_type = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count: u32 = 0;

    // SAFETY: `MFTEnumEx` devuelve un array COM de `count` elementos que liberamos con `CoTaskMemFree`.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            None,
            Some(&output_type),
            &mut activates_ptr,
            &mut count,
        )
        .map_err(|e| format!("MFTEnumEx(H264) failed: {e}"))?;
    }

    let mut result = Err("No H.264 MFT found".to_string());
    if !activates_ptr.is_null() {
        // SAFETY: `activates_ptr` apunta a `count` slots válidos.
        let slice = unsafe { std::slice::from_raw_parts_mut(activates_ptr, count as usize) };
        for slot in slice.iter_mut() {
            if let Some(activate) = slot.take()
                && result.is_err()
            {
                // SAFETY: `ActivateObject` instancia el `IMFTransform` del MFT seleccionado.
                result = unsafe {
                    activate
                        .ActivateObject::<IMFTransform>()
                        .map_err(|e| format!("IMFActivate::ActivateObject failed: {e}"))
                };
            }
        }
        // SAFETY: `activates_ptr` fue asignado por `MFTEnumEx` con el asignador COM.
        unsafe {
            CoTaskMemFree(Some(activates_ptr as *const std::ffi::c_void));
        }
    }
    result
}

fn pack_u32_pair(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

fn variant_u32(value: u32) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_UI4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { ulVal: value },
            }),
        },
    }
}

fn configure_codec_api(mft: &IMFTransform, cfg: H264EncoderConfig) {
    let Ok(codec_api) = mft.cast::<ICodecAPI>() else {
        return;
    };
    let gop_size = cfg.fps.max(1).saturating_mul(2);
    let props = [
        (
            &CODECAPI_AVEncCommonRateControlMode,
            eAVEncCommonRateControlMode_CBR.0 as u32,
            "RateControlMode(CBR)",
        ),
        (&CODECAPI_AVEncCommonMeanBitRate, cfg.bitrate_bps, "MeanBitRate"),
        (&CODECAPI_AVEncMPVGOPSize, gop_size, "GOPSize"),
        (&CODECAPI_AVEncCommonQuality, 85u32, "Quality"),
    ];
    for (guid, val, name) in props {
        let var = variant_u32(val);
        // SAFETY: `codec_api` es un `ICodecAPI` válido; `guid` y `var` (VT_UI4 escalar sin
        // asignaciones en heap) permanecen válidos durante la llamada síncrona a `SetValue`.
        if let Err(err) = unsafe { codec_api.SetValue(guid, &var) } {
            log::debug!("ICodecAPI::SetValue({name}={val}) skipped: {err}");
        }
    }
}

fn apply_bt709_color_metadata(mt: &IMFMediaType) {
    // SAFETY: `mt` es un `IMFMediaType` válido; fijamos metadatos estándar BT.709 video-range.
    unsafe {
        let _ = mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);
    }
}

fn build_h264_output_type(cfg: H264EncoderConfig, profile: u32) -> Result<IMFMediaType, String> {
    // SAFETY: `MFCreateMediaType` crea un `IMFMediaType` vacío.
    let mt = unsafe { MFCreateMediaType().map_err(|e| format!("MFCreateMediaType failed: {e}"))? };
    // SAFETY: Atributos estándar H.264 sobre `mt` recién creado.
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| format!("SetGUID(major) failed: {e}"))?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
            .map_err(|e| format!("SetGUID(H264) failed: {e}"))?;
        mt.SetUINT32(&MF_MT_AVG_BITRATE, cfg.bitrate_bps)
            .map_err(|e| format!("SetUINT32(bitrate) failed: {e}"))?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| format!("SetUINT32(interlace) failed: {e}"))?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(cfg.width, cfg.height))
            .map_err(|e| format!("SetUINT64(frame_size) failed: {e}"))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(cfg.fps, 1))
            .map_err(|e| format!("SetUINT64(frame_rate) failed: {e}"))?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))
            .map_err(|e| format!("SetUINT64(par) failed: {e}"))?;
        let _ = mt.SetUINT32(&MF_MT_MPEG2_PROFILE, profile);
    }
    apply_bt709_color_metadata(&mt);
    Ok(mt)
}

fn build_nv12_input_type(cfg: H264EncoderConfig) -> Result<IMFMediaType, String> {
    // SAFETY: `MFCreateMediaType` crea un `IMFMediaType` vacío.
    let mt = unsafe { MFCreateMediaType().map_err(|e| format!("MFCreateMediaType failed: {e}"))? };
    // SAFETY: Atributos estándar NV12 sobre `mt` recién creado.
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| format!("SetGUID(major) failed: {e}"))?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
            .map_err(|e| format!("SetGUID(NV12) failed: {e}"))?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| format!("SetUINT32(interlace) failed: {e}"))?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(cfg.width, cfg.height))
            .map_err(|e| format!("SetUINT64(frame_size) failed: {e}"))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(cfg.fps, 1))
            .map_err(|e| format!("SetUINT64(frame_rate) failed: {e}"))?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))
            .map_err(|e| format!("SetUINT64(par) failed: {e}"))?;
    }
    apply_bt709_color_metadata(&mt);
    Ok(mt)
}

fn read_sample_bytes(sample: &IMFSample) -> Result<(Vec<u8>, u32, bool), String> {
    // SAFETY: `ConvertToContiguousBuffer` devuelve un único buffer contiguo con el payload codificado.
    let buffer = unsafe {
        sample
            .ConvertToContiguousBuffer()
            .map_err(|e| format!("ConvertToContiguousBuffer failed: {e}"))?
    };
    let mut ptr: *mut u8 = std::ptr::null_mut();
    let mut current_len: u32 = 0;
    // SAFETY: `Lock` fija el puntero del buffer hasta `Unlock`; copiamos `current_len` bytes y desbloqueamos.
    let bytes = unsafe {
        buffer
            .Lock(&mut ptr, None, Some(&mut current_len))
            .map_err(|e| format!("IMFMediaBuffer::Lock failed: {e}"))?;
        let data = if !ptr.is_null() && current_len > 0 {
            std::slice::from_raw_parts(ptr, current_len as usize).to_vec()
        } else {
            Vec::new()
        };
        let _ = buffer.Unlock();
        data
    };
    // SAFETY: Consultas de metadatos escalares sobre `sample`.
    let pts_100ns = unsafe { sample.GetSampleTime().unwrap_or(0) }.max(0);
    let pts_ms = (pts_100ns / 10_000) as u32;
    // SAFETY: Atributo booleano opcional que marca keyframes (IDR).
    let clean_point = unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) } != 0;
    Ok((bytes, pts_ms, clean_point))
}

/// Divide un bitstream H.264 Annex-B (`00 00 01` o `00 00 00 01`) en sus NALUs sin código de inicio.
pub fn split_annex_b_nalus(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 2 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if i + 3 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
            if data[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            }
        }
        i += 1;
    }

    let mut nalus = Vec::with_capacity(starts.len());
    for (idx, &(_, payload_start)) in starts.iter().enumerate() {
        let end = starts.get(idx + 1).map_or(data.len(), |&(next_start, _)| next_start);
        if payload_start < end {
            nalus.push(&data[payload_start..end]);
        }
    }
    nalus
}

/// Construye un `AVCDecoderConfigurationRecord` (ISO 14496-15) a partir de SPS y PPS.
pub fn build_avcc_record(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let profile = sps.get(1).copied().unwrap_or(0x4D);
    let compat = sps.get(2).copied().unwrap_or(0x40);
    let level = sps.get(3).copied().unwrap_or(0x1F);
    let mut out = Vec::with_capacity(11 + sps.len() + pps.len());
    out.push(1); // configurationVersion
    out.push(profile);
    out.push(compat);
    out.push(level);
    out.push(0xFF); // 4-byte NALU length size
    out.push(0xE1); // 1 SPS
    out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    out.extend_from_slice(sps);
    out.push(1); // 1 PPS
    out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    out.extend_from_slice(pps);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_annex_b_3_and_4_byte_start_codes_and_builds_avcc() {
        let bitstream = [
            0, 0, 0, 1, 0x67, 0x4D, 0x40, 0x1F, // SPS
            0, 0, 1, 0x68, 0xEE, 0x3C, 0x80,    // PPS
            0, 0, 0, 1, 0x65, 0x88, 0x84,       // IDR
        ];
        let nalus = split_annex_b_nalus(&bitstream);
        assert_eq!(nalus.len(), 3);
        assert_eq!(nalus[0], &[0x67, 0x4D, 0x40, 0x1F]);
        assert_eq!(nalus[1], &[0x68, 0xEE, 0x3C, 0x80]);
        assert_eq!(nalus[2], &[0x65, 0x88, 0x84]);

        let avcc = build_avcc_record(nalus[0], nalus[1]);
        assert_eq!(avcc[0], 1);
        assert_eq!(avcc[1], 0x4D);
        assert_eq!(avcc[4], 0xFF);
        assert_eq!(avcc[5], 0xE1);
    }

    #[test]
    fn hardware_h264_encoder_encodes_d3d11_nv12_frames() {
        let gpu = GpuDevice::new().expect("GPU D3D11 should initialize");
        let cfg = H264EncoderConfig {
            width: 640,
            height: 360,
            fps: 30,
            bitrate_bps: 2_000_000,
        };
        let mut enc = WindowsH264Encoder::new(&gpu, cfg).expect("WindowsH264Encoder should initialize");
        let mut total_frames = 0usize;
        let mut saw_header = false;
        let mut saw_keyframe = false;

        for i in 0..30u32 {
            let tex = WindowsH264Encoder::make_test_nv12_texture(&gpu, cfg.width, cfg.height, i)
                .expect("test NV12 texture should be created");
            for pkt in enc.encode_texture(&tex, i * 33).expect("encode_texture should succeed") {
                saw_header |= pkt.avcc_header.is_some();
                saw_keyframe |= pkt.keyframe;
                total_frames += 1;
            }
        }
        for pkt in enc.finish().expect("finish should succeed") {
            saw_header |= pkt.avcc_header.is_some();
            saw_keyframe |= pkt.keyframe;
            total_frames += 1;
        }

        println!(
            "[ENC] hardware={} encoded_frames={} header={} keyframe={}",
            enc.is_hardware(),
            total_frames,
            saw_header,
            saw_keyframe
        );
        assert!(total_frames >= 20, "expected encoded H.264 frames, got {total_frames}");
        assert!(saw_header, "expected AVCDecoderConfigurationRecord (SPS/PPS)");
        assert!(saw_keyframe, "expected at least one H.264 keyframe");
    }
}
