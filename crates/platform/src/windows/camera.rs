// SPDX-License-Identifier: GPL-3.0-only
//! Captura de cámara web en Windows usando Media Foundation (`IMFSourceReader`)
//! en un hilo dedicado que nunca bloquea la UI ni el compositor GPU.
//!
//! Decodifica frames RGB32 (o NV12 como respaldo) a BGRA8 opaco listo para subir
//! a una textura `ID3D11Texture2D` (`DXGI_FORMAT_B8G8R8A8_UNORM`) en VRAM.

use super::devices::enumerate_cameras;
use super::mf::MfSession;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFActivate, IMFAttributes, IMFMediaSource, IMFMediaType, IMFSample,
    IMFSourceReader, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READERF_ENDOFSTREAM,
    MF_SOURCE_READERF_ERROR, MF_SOURCE_READERF_STREAMTICK, MFCreateAttributes,
    MFCreateMediaType, MFCreateSourceReaderFromMediaSource, MFEnumDeviceSources,
    MFMediaType_Video, MFVideoFormat_NV12, MFVideoFormat_RGB32,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::{GUID, Interface, PWSTR};

/// Frame de cámara web ya convertido a BGRA8 opaco (top-down, 4 bytes por píxel).
#[derive(Clone, Debug)]
pub struct CameraFrame {
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// Textura D3D11 persistente en VRAM para subir frames de `CameraCapture` sin realocar cada frame.
pub struct CameraGpuTexture {
    texture: ID3D11Texture2D,
    width: u32,
    height: u32,
    last_seq: u64,
}

impl CameraGpuTexture {
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn last_seq(&self) -> u64 {
        self.last_seq
    }
}

struct SharedCameraState {
    latest_frame: Mutex<Option<CameraFrame>>,
    last_error: Mutex<Option<String>>,
    frame_seq: AtomicU64,
    alive: AtomicBool,
    stop: AtomicBool,
}

/// Capturador asíncrono de cámara web basado en Media Foundation `IMFSourceReader`.
///
/// Corre en un hilo propio; si la cámara se desconecta o no está disponible,
/// registra el error y termina limpiamente sin paniquear nunca.
pub struct CameraCapture {
    device_id: String,
    device_name: String,
    shared: Arc<SharedCameraState>,
    worker: Option<JoinHandle<()>>,
}

impl CameraCapture {
    /// Abre una cámara por `device_id` (enlace simbólico MF). Si `device_id` es `None` o vacío,
    /// selecciona la primera cámara conectada. Devuelve `Err` limpio si no hay cámaras disponibles.
    pub fn open(device_id: Option<&str>) -> Result<Self, String> {
        let cameras = enumerate_cameras()?;
        if cameras.is_empty() {
            return Err("No camera devices found".to_string());
        }
        let chosen = match device_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(wanted) => cameras
                .iter()
                .find(|c| c.id == wanted)
                .or_else(|| cameras.iter().find(|c| c.name.eq_ignore_ascii_case(wanted)))
                .cloned()
                .ok_or_else(|| format!("Camera device not found: {wanted}"))?,
            None => cameras[0].clone(),
        };

        let shared = Arc::new(SharedCameraState {
            latest_frame: Mutex::new(None),
            last_error: Mutex::new(None),
            frame_seq: AtomicU64::new(0),
            alive: AtomicBool::new(true),
            stop: AtomicBool::new(false),
        });

        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        let worker_shared = Arc::clone(&shared);
        let worker_id = chosen.id.clone();
        let worker_name = chosen.name.clone();

        let worker = std::thread::Builder::new()
            .name("vantalive-camera".to_string())
            .spawn(move || {
                camera_worker_loop(&worker_id, &worker_name, worker_shared, init_tx);
            })
            .map_err(|e| format!("Failed to spawn camera thread: {e}"))?;

        match init_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Self {
                device_id: chosen.id,
                device_name: chosen.name,
                shared,
                worker: Some(worker),
            }),
            Ok(Err(err)) => {
                shared.stop.store(true, Ordering::Release);
                let _ = worker.join();
                Err(err)
            }
            Err(_) => {
                shared.stop.store(true, Ordering::Release);
                let _ = worker.join();
                Err(format!(
                    "Timed out opening camera '{}'",
                    chosen.name
                ))
            }
        }
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn is_alive(&self) -> bool {
        self.shared.alive.load(Ordering::Acquire)
    }

    pub fn frame_seq(&self) -> u64 {
        self.shared.frame_seq.load(Ordering::Acquire)
    }

    pub fn last_error(&self) -> Option<String> {
        self.shared
            .last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Devuelve el último frame BGRA disponible (clonado) sin bloquear la captura.
    pub fn latest_frame(&self) -> Option<CameraFrame> {
        self.shared
            .latest_frame
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Sube el último frame de la cámara a `cached` en VRAM (`DXGI_FORMAT_B8G8R8A8_UNORM`)
    /// sólo cuando `frame_seq` avanzó. Devuelve `Ok(true)` si se subió un frame nuevo.
    pub fn upload_latest_to_gpu(
        &self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        cached: &mut Option<CameraGpuTexture>,
    ) -> Result<bool, String> {
        let cur_seq = self.frame_seq();
        if cur_seq == 0 {
            return Ok(false);
        }
        if cached.as_ref().is_some_and(|c| c.last_seq == cur_seq) {
            return Ok(false);
        }

        let frame = {
            let guard = self
                .shared
                .latest_frame
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.clone()
        };
        let Some(frame) = frame else {
            return Ok(false);
        };
        let expected = (frame.width as usize)
            .saturating_mul(frame.height as usize)
            .saturating_mul(4);
        if frame.width == 0 || frame.height == 0 || frame.bgra.len() < expected {
            return Ok(false);
        }

        let needs_alloc = cached
            .as_ref()
            .is_none_or(|c| c.width != frame.width || c.height != frame.height);
        if needs_alloc {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: frame.width,
                Height: frame.height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex: Option<ID3D11Texture2D> = None;
            // SAFETY: `device` es un `ID3D11Device` válido; crea textura BGRA en VRAM para la cámara.
            unsafe {
                device
                    .CreateTexture2D(&desc, None, Some(&mut tex))
                    .map_err(|e| format!("CreateTexture2D(camera BGRA) failed: {e}"))?;
            }
            let texture =
                tex.ok_or_else(|| "CreateTexture2D(camera BGRA) returned null".to_string())?;
            *cached = Some(CameraGpuTexture {
                texture,
                width: frame.width,
                height: frame.height,
                last_seq: 0,
            });
        }

        if let Some(gpu_tex) = cached.as_mut() {
            // SAFETY: `gpu_tex.texture` tiene dimensiones `frame.width x frame.height` BGRA8 y
            // `frame.bgra` contiene al menos `width * height * 4` bytes válidos.
            unsafe {
                context.UpdateSubresource(
                    &gpu_tex.texture,
                    0,
                    None,
                    frame.bgra.as_ptr().cast::<c_void>(),
                    frame.width * 4,
                    0,
                );
            }
            gpu_tex.last_seq = frame.seq;
            return Ok(true);
        }
        Ok(false)
    }

    /// Detiene el hilo de captura de cámara de forma ordenada.
    pub fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        self.shared.alive.store(false, Ordering::Release);
    }
}

impl Drop for CameraCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CameraPixelFormat {
    Rgb32,
    Nv12,
}

fn camera_worker_loop(
    device_id: &str,
    device_name: &str,
    shared: Arc<SharedCameraState>,
    init_tx: std::sync::mpsc::SyncSender<Result<(), String>>,
) {
    let _session = match MfSession::start() {
        Ok(s) => s,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            shared.alive.store(false, Ordering::Release);
            return;
        }
    };

    let (source, reader, format, mut width, mut height, mut stride) =
        match open_source_reader(device_id) {
            Ok(tuple) => tuple,
            Err(err) => {
                let _ = init_tx.send(Err(err));
                shared.alive.store(false, Ordering::Release);
                return;
            }
        };

    log::info!(
        "CameraCapture opened '{}' ({}x{}, format={:?}, stride={})",
        device_name,
        width,
        height,
        format,
        stride
    );
    let _ = init_tx.send(Ok(()));

    let mut consecutive_errors = 0u32;
    while !shared.stop.load(Ordering::Acquire) {
        let mut actual_stream = 0u32;
        let mut flags = 0u32;
        let mut timestamp = 0i64;
        let mut sample: Option<IMFSample> = None;

        // SAFETY: `reader` es un `IMFSourceReader` válido inicializado en este hilo COM/MF.
        let read_res = unsafe {
            reader.ReadSample(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                0,
                Some(&mut actual_stream),
                Some(&mut flags),
                Some(&mut timestamp),
                Some(&mut sample),
            )
        };

        if let Err(err) = read_res {
            consecutive_errors += 1;
            if consecutive_errors >= 5 {
                let msg = format!("Camera ReadSample failed: {err}");
                log::warn!("{msg}");
                *shared.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        consecutive_errors = 0;

        if (flags & (MF_SOURCE_READERF_ERROR.0 as u32 | MF_SOURCE_READERF_ENDOFSTREAM.0 as u32))
            != 0
        {
            let msg = format!("Camera stream ended or errored (flags=0x{flags:x})");
            log::warn!("{msg}");
            *shared.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
            break;
        }

        if (flags & (MF_SOURCE_READERF_STREAMTICK.0 as u32)) != 0 {
            continue;
        }

        // Actualiza geometría si el media type cambió dinámicamente.
        if let Ok((cur_w, cur_h, cur_stride)) = query_reader_geometry(&reader, format)
            && cur_w > 0
            && cur_h > 0
        {
            width = cur_w;
            height = cur_h;
            stride = cur_stride;
        }

        let Some(sample) = sample else {
            continue;
        };

        if let Ok(bgra) = extract_sample_bgra(&sample, width, height, stride, format) {
            let seq = shared.frame_seq.fetch_add(1, Ordering::AcqRel) + 1;
            let mut guard = shared.latest_frame.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(CameraFrame {
                seq,
                width,
                height,
                bgra,
            });
        }
    }

    // SAFETY: Cerramos explícitamente `IMFMediaSource` para liberar el dispositivo físico al instante.
    unsafe {
        let _ = source.Shutdown();
    }
    shared.alive.store(false, Ordering::Release);
}

fn open_source_reader(
    device_id: &str,
) -> Result<(IMFMediaSource, IMFSourceReader, CameraPixelFormat, u32, u32, i32), String> {
    let mut enum_attrs: Option<IMFAttributes> = None;
    // SAFETY: `MFCreateAttributes` crea un `IMFAttributes` válido.
    unsafe {
        MFCreateAttributes(&mut enum_attrs, 1)
            .map_err(|e| format!("MFCreateAttributes(camera open) failed: {e}"))?;
    }
    let enum_attrs =
        enum_attrs.ok_or_else(|| "MFCreateAttributes(camera open) returned null".to_string())?;
    // SAFETY: Configura filtro VIDCAP en `enum_attrs`.
    unsafe {
        enum_attrs
            .SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            )
            .map_err(|e| format!("SetGUID(VIDCAP) failed: {e}"))?;
    }

    let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count: u32 = 0;
    // SAFETY: `MFEnumDeviceSources` asigna `count` slots `IMFActivate` liberados con `CoTaskMemFree`.
    unsafe {
        MFEnumDeviceSources(&enum_attrs, &mut activates_ptr, &mut count)
            .map_err(|e| format!("MFEnumDeviceSources(camera open) failed: {e}"))?;
    }

    let mut matched: Option<IMFActivate> = None;
    if !activates_ptr.is_null() {
        // SAFETY: `activates_ptr` apunta a `count` slots válidos.
        let slice = unsafe { std::slice::from_raw_parts_mut(activates_ptr, count as usize) };
        for slot in slice.iter_mut() {
            if let Some(act) = slot.take() {
                if let Some(sym) =
                    activate_string(&act, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK)
                    && sym == device_id
                {
                    matched = Some(act);
                    break;
                }
                if matched.is_none() && device_id.is_empty() {
                    matched = Some(act);
                }
            }
        }
        // SAFETY: Libera el array devuelto por `MFEnumDeviceSources`.
        unsafe {
            CoTaskMemFree(Some(activates_ptr as *const c_void));
        }
    }

    let activate = matched.ok_or_else(|| format!("Camera activate not found for '{device_id}'"))?;
    // SAFETY: `activate` es un `IMFActivate` válido; instancia el `IMFMediaSource` físico.
    let source: IMFMediaSource = unsafe {
        activate
            .ActivateObject()
            .map_err(|e| format!("IMFActivate::ActivateObject(camera) failed: {e}"))?
    };

    let mut reader_attrs: Option<IMFAttributes> = None;
    // SAFETY: Crea atributos del source reader para habilitar conversión de vídeo a RGB32.
    unsafe {
        MFCreateAttributes(&mut reader_attrs, 1)
            .map_err(|e| format!("MFCreateAttributes(reader) failed: {e}"))?;
    }
    let reader_attrs =
        reader_attrs.ok_or_else(|| "MFCreateAttributes(reader) returned null".to_string())?;
    // SAFETY: Activa `MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING` para convertir MJPG/YUY2 → RGB32.
    unsafe {
        let _ = reader_attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1);
    }

    // SAFETY: `source` y `reader_attrs` son COM válidos en el hilo MF activo.
    let reader = unsafe {
        MFCreateSourceReaderFromMediaSource(&source, &reader_attrs)
            .map_err(|e| format!("MFCreateSourceReaderFromMediaSource failed: {e}"))?
    };

    let format = if try_set_output_subtype(&reader, &MFVideoFormat_RGB32).is_ok() {
        CameraPixelFormat::Rgb32
    } else if try_set_output_subtype(&reader, &MFVideoFormat_NV12).is_ok() {
        CameraPixelFormat::Nv12
    } else {
        // SAFETY: Apaga el source antes de propagar error.
        unsafe {
            let _ = source.Shutdown();
        }
        return Err("Camera does not support RGB32 or NV12 output format".to_string());
    };

    let (width, height, stride) = query_reader_geometry(&reader, format)?;
    if width == 0 || height == 0 {
        // SAFETY: Apaga el source antes de propagar error.
        unsafe {
            let _ = source.Shutdown();
        }
        return Err("Camera reported zero frame dimensions".to_string());
    }

    Ok((source, reader, format, width, height, stride))
}

fn activate_string(activate: &IMFActivate, key: &GUID) -> Option<String> {
    let mut raw = PWSTR::null();
    let mut len: u32 = 0;
    // SAFETY: `GetAllocatedString` devuelve cadena UTF-16 asignada por COM.
    let res = unsafe { activate.GetAllocatedString(key, &mut raw, &mut len) };
    match res {
        Ok(()) if !raw.is_null() => {
            // SAFETY: `raw` contiene `len` code units UTF-16 válidos.
            let s = unsafe {
                String::from_utf16_lossy(std::slice::from_raw_parts(raw.0, len as usize))
            };
            // SAFETY: Libera el puntero de `GetAllocatedString`.
            unsafe {
                CoTaskMemFree(Some(raw.0 as *const c_void));
            }
            Some(s)
        }
        _ => None,
    }
}

fn try_set_output_subtype(reader: &IMFSourceReader, subtype: &GUID) -> Result<(), String> {
    // SAFETY: `MFCreateMediaType` devuelve un nuevo `IMFMediaType`.
    let mt: IMFMediaType = unsafe {
        MFCreateMediaType().map_err(|e| format!("MFCreateMediaType failed: {e}"))?
    };
    // SAFETY: Configura tipo mayor vídeo y subtipo deseado (`RGB32` o `NV12`).
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| format!("SetGUID(MF_MT_MAJOR_TYPE) failed: {e}"))?;
        mt.SetGUID(&MF_MT_SUBTYPE, subtype)
            .map_err(|e| format!("SetGUID(MF_MT_SUBTYPE) failed: {e}"))?;
        reader
            .SetCurrentMediaType(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                None,
                &mt,
            )
            .map_err(|e| format!("SetCurrentMediaType failed: {e}"))?;
    }
    Ok(())
}

fn query_reader_geometry(
    reader: &IMFSourceReader,
    format: CameraPixelFormat,
) -> Result<(u32, u32, i32), String> {
    // SAFETY: Consulta el `IMFMediaType` activo del stream de vídeo.
    let mt = unsafe {
        reader
            .GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
            .map_err(|e| format!("GetCurrentMediaType failed: {e}"))?
    };
    // SAFETY: `MF_MT_FRAME_SIZE` empaqueta `(width << 32) | height` como `u64`.
    let packed = unsafe {
        mt.GetUINT64(&MF_MT_FRAME_SIZE)
            .map_err(|e| format!("GetUINT64(MF_MT_FRAME_SIZE) failed: {e}"))?
    };
    let width = (packed >> 32) as u32;
    let height = (packed & 0xFFFF_FFFF) as u32;
    // SAFETY: `MF_MT_DEFAULT_STRIDE` es un `i32` almacenado como `u32` (puede ser negativo en DIB bottom-up).
    let stride = unsafe { mt.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
        .map(|v| v as i32)
        .unwrap_or_else(|_| match format {
            CameraPixelFormat::Rgb32 => (width * 4) as i32,
            CameraPixelFormat::Nv12 => width as i32,
        });
    Ok((width, height, stride))
}

fn extract_sample_bgra(
    sample: &IMFSample,
    width: u32,
    height: u32,
    default_stride: i32,
    format: CameraPixelFormat,
) -> Result<Vec<u8>, String> {
    // SAFETY: Convierte el sample a un buffer contiguo válido.
    let buffer = unsafe {
        sample
            .ConvertToContiguousBuffer()
            .map_err(|e| format!("ConvertToContiguousBuffer failed: {e}"))?
    };

    if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>() {
        let mut scanline0: *mut u8 = std::ptr::null_mut();
        let mut pitch: i32 = 0;
        // SAFETY: `Lock2D` bloquea la memoria del buffer hasta `Unlock2D`.
        let lock_res = unsafe { buf2d.Lock2D(&mut scanline0, &mut pitch) };
        if lock_res.is_ok() && !scanline0.is_null() {
            let res = copy_2d_to_bgra(scanline0, pitch, width, height, format);
            // SAFETY: Empareja exactamente `Lock2D`.
            unsafe {
                let _ = buf2d.Unlock2D();
            }
            return res;
        }
    }

    let mut data_ptr: *mut u8 = std::ptr::null_mut();
    let mut cur_len: u32 = 0;
    // SAFETY: `Lock` bloquea el buffer lineal hasta `Unlock`.
    unsafe {
        buffer
            .Lock(&mut data_ptr, None, Some(&mut cur_len))
            .map_err(|e| format!("IMFMediaBuffer::Lock failed: {e}"))?;
    }
    let res = if !data_ptr.is_null() && cur_len > 0 {
        // SAFETY: `data_ptr` es válido durante `cur_len` bytes mientras el buffer está bloqueado.
        let bytes = unsafe { std::slice::from_raw_parts(data_ptr, cur_len as usize) };
        decode_linear_to_bgra(bytes, width, height, default_stride, format)
    } else {
        Err("Empty camera buffer".to_string())
    };
    // SAFETY: Empareja exactamente `IMFMediaBuffer::Lock`.
    unsafe {
        let _ = buffer.Unlock();
    }
    res
}

fn copy_2d_to_bgra(
    scanline0: *const u8,
    pitch: i32,
    width: u32,
    height: u32,
    format: CameraPixelFormat,
) -> Result<Vec<u8>, String> {
    let w = width as usize;
    let h = height as usize;
    match format {
        CameraPixelFormat::Rgb32 => {
            let row_bytes = w * 4;
            let mut out = vec![0u8; row_bytes * h];
            for y in 0..h {
                // SAFETY: `scanline0` apunta a la fila 0 y `pitch` es el desplazamiento con signo
                // validado por `IMF2DBuffer::Lock2D` para las `h` filas de `row_bytes` bytes.
                let src_row = unsafe {
                    let ptr = scanline0.offset((y as isize) * (pitch as isize));
                    std::slice::from_raw_parts(ptr, row_bytes)
                };
                let dst_row = &mut out[y * row_bytes..(y + 1) * row_bytes];
                dst_row.copy_from_slice(src_row);
                for px in dst_row.as_chunks_mut::<4>().0 {
                    px[3] = 0xFF;
                }
            }
            Ok(out)
        }
        CameraPixelFormat::Nv12 => {
            if pitch <= 0 {
                return Err("Unsupported negative pitch for NV12 camera buffer".to_string());
            }
            let p = pitch as usize;
            let total = p * (h + h / 2);
            // SAFETY: Un buffer NV12 2D con `pitch > 0` contiene `h` filas Y seguidas de `h/2` filas UV.
            let bytes = unsafe { std::slice::from_raw_parts(scanline0, total) };
            Ok(nv12_to_bgra(bytes, width, height, p))
        }
    }
}

fn decode_linear_to_bgra(
    bytes: &[u8],
    width: u32,
    height: u32,
    default_stride: i32,
    format: CameraPixelFormat,
) -> Result<Vec<u8>, String> {
    let w = width as usize;
    let h = height as usize;
    match format {
        CameraPixelFormat::Rgb32 => {
            let row_bytes = w * 4;
            let abs_stride = default_stride.unsigned_abs() as usize;
            let stride = abs_stride.max(row_bytes);
            if bytes.len() < stride * h {
                return Err("Truncated RGB32 camera buffer".to_string());
            }
            let bottom_up = default_stride < 0;
            let mut out = vec![0u8; row_bytes * h];
            for y in 0..h {
                let src_y = if bottom_up { h - 1 - y } else { y };
                let src_row = &bytes[src_y * stride..src_y * stride + row_bytes];
                let dst_row = &mut out[y * row_bytes..(y + 1) * row_bytes];
                dst_row.copy_from_slice(src_row);
                for px in dst_row.as_chunks_mut::<4>().0 {
                    px[3] = 0xFF;
                }
            }
            Ok(out)
        }
        CameraPixelFormat::Nv12 => {
            let stride = (default_stride.unsigned_abs() as usize).max(w);
            let min_len = stride * (h + h / 2);
            if bytes.len() < min_len {
                return Err("Truncated NV12 camera buffer".to_string());
            }
            Ok(nv12_to_bgra(bytes, width, height, stride))
        }
    }
}

/// Conversión NV12 (BT.601) → BGRA8 opaco para cámaras que sólo entregan NV12.
pub(crate) fn nv12_to_bgra(nv12: &[u8], width: u32, height: u32, stride: usize) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let uv_base = stride * h;
    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        let y_row = y * stride;
        let uv_row = uv_base + (y / 2) * stride;
        let dst_row = y * w * 4;
        for x in 0..w {
            let yv = nv12[y_row + x] as i32;
            let uv_idx = uv_row + (x & !1);
            let u = nv12.get(uv_idx).copied().unwrap_or(128) as i32 - 128;
            let v = nv12.get(uv_idx + 1).copied().unwrap_or(128) as i32 - 128;

            let c = (yv - 16).max(0);
            let r = ((298 * c + 409 * v + 128) >> 8).clamp(0, 255) as u8;
            let g = ((298 * c - 100 * u - 208 * v + 128) >> 8).clamp(0, 255) as u8;
            let b = ((298 * c + 516 * u + 128) >> 8).clamp(0, 255) as u8;

            let off = dst_row + x * 4;
            out[off] = b;
            out[off + 1] = g;
            out[off + 2] = r;
            out[off + 3] = 0xFF;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_nonexistent_camera_returns_clean_error_without_panicking() {
        let res = CameraCapture::open(Some("__nonexistent_val_live_camera_id__"));
        assert!(res.is_err(), "Opening a non-existent camera id should return Err");
    }

    #[test]
    fn nv12_to_bgra_converts_neutral_gray_correctly() {
        // 2x2 NV12: Y=128, U=128, V=128 -> gris neutro opaco (~130, 130, 130, 255)
        let nv12 = vec![128u8, 128, 128, 128, 128, 128];
        let bgra = nv12_to_bgra(&nv12, 2, 2, 2);
        assert_eq!(bgra.len(), 2 * 2 * 4);
        for px in bgra.as_chunks::<4>().0 {
            assert_eq!(px[3], 0xFF);
            assert!((px[0] as i32 - 130).abs() <= 4);
            assert!((px[1] as i32 - 130).abs() <= 4);
            assert!((px[2] as i32 - 130).abs() <= 4);
        }
    }
}
