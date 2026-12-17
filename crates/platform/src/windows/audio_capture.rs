// SPDX-License-Identifier: GPL-3.0-only
//! Captura de audio en Windows con WASAPI (loopback del sistema o micrófono)
//! normalizada a PCM 16-bit estéreo a 48 kHz.

use super::aac::AUDIO_SAMPLE_RATE;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
    IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX,
    WAVEFORMATEXTENSIBLE, eCapture, eConsole, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};

const WAVE_FORMAT_PCM_TAG: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;
// KSDATAFORMAT_SUBTYPE_IEEE_FLOAT = {00000003-0000-0010-8000-00aa00389b71}
const SUBTYPE_IEEE_FLOAT_DATA1: u32 = 0x0000_0003;

#[derive(Clone, Copy, Debug)]
enum SampleFmt {
    F32,
    I16,
}

struct ComGuard(bool);

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: Se libera como último campo de `WasapiCapture`, tras soltar todas las interfaces COM.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// Capturador WASAPI en modo compartido (baja latencia, sin exclusividad de dispositivo).
///
/// Orden de campos: `capture_client` y `audio_client` se liberan antes de `_com` (`CoUninitialize`).
pub struct WasapiCapture {
    capture_client: IAudioCaptureClient,
    audio_client: IAudioClient,
    src_rate: u32,
    src_channels: u16,
    sample_fmt: SampleFmt,
    _com: ComGuard,
}

impl WasapiCapture {
    /// Captura el audio del sistema (loopback del dispositivo de salida por defecto).
    pub fn system_loopback() -> Result<Self, String> {
        Self::open(true)
    }

    /// Captura el micrófono por defecto.
    pub fn microphone() -> Result<Self, String> {
        Self::open(false)
    }

    fn open(loopback: bool) -> Result<Self, String> {
        // SAFETY: Inicializa COM en modo multihilo en el hilo actual.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let com_initialized = hr.is_ok();

        let res = (|| -> Result<Self, String> {
            // SAFETY: Instancia el enumerador de dispositivos multimedia de Windows.
            let enumerator: IMMDeviceEnumerator = unsafe {
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .map_err(|e| format!("CoCreateInstance(MMDeviceEnumerator) failed: {e}"))?
            };
            let flow = if loopback { eRender } else { eCapture };
            // SAFETY: Obtiene el dispositivo de audio por defecto del sistema.
            let device = unsafe {
                enumerator
                    .GetDefaultAudioEndpoint(flow, eConsole)
                    .map_err(|e| format!("GetDefaultAudioEndpoint failed: {e}"))?
            };
            // SAFETY: Activa `IAudioClient` sobre el dispositivo seleccionado.
            let audio_client: IAudioClient = unsafe {
                device
                    .Activate(CLSCTX_ALL, None)
                    .map_err(|e| format!("IMMDevice::Activate(IAudioClient) failed: {e}"))?
            };
            // SAFETY: `GetMixFormat` devuelve el formato nativo del mezclador WASAPI, liberado con `CoTaskMemFree`.
            let mix_ptr = unsafe {
                audio_client
                    .GetMixFormat()
                    .map_err(|e| format!("IAudioClient::GetMixFormat failed: {e}"))?
            };
            let (src_rate, src_channels, sample_fmt) = parse_mix_format(mix_ptr)?;

            let stream_flags = if loopback { AUDCLNT_STREAMFLAGS_LOOPBACK } else { 0 };
            // Buffer de 100 ms (1_000_000 unidades de 100 ns) en modo compartido.
            // SAFETY: `mix_ptr` es un `WAVEFORMATEX` válido devuelto por `GetMixFormat`.
            let init_res = unsafe {
                audio_client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    stream_flags,
                    1_000_000,
                    0,
                    mix_ptr,
                    None,
                )
            };
            // SAFETY: Liberamos `mix_ptr` asignado por `GetMixFormat`.
            unsafe {
                CoTaskMemFree(Some(mix_ptr as *const std::ffi::c_void));
            }
            init_res.map_err(|e| format!("IAudioClient::Initialize failed: {e}"))?;

            // SAFETY: Obtiene la interfaz `IAudioCaptureClient` del cliente ya inicializado.
            let capture_client: IAudioCaptureClient = unsafe {
                audio_client
                    .GetService()
                    .map_err(|e| format!("IAudioClient::GetService(IAudioCaptureClient) failed: {e}"))?
            };
            // SAFETY: Inicia la captura de audio en el dispositivo.
            unsafe {
                audio_client
                    .Start()
                    .map_err(|e| format!("IAudioClient::Start failed: {e}"))?;
            }

            Ok(Self {
                capture_client,
                audio_client,
                src_rate,
                src_channels,
                sample_fmt,
                _com: ComGuard(com_initialized),
            })
        })();

        if res.is_err() && com_initialized {
            // SAFETY: Balancea `CoInitializeEx` si falló la apertura.
            unsafe {
                CoUninitialize();
            }
        }
        res
    }

    pub fn format_info(&self) -> (u32, u16) {
        (self.src_rate, self.src_channels)
    }

    /// Drena todos los paquetes disponibles en WASAPI y los añade a `out_pcm_48k_stereo`
    /// como PCM 16-bit estéreo a 48 kHz.
    pub fn drain_into(&mut self, out_pcm_48k_stereo: &mut Vec<i16>) -> Result<usize, String> {
        let mut total_out_frames = 0usize;
        loop {
            // SAFETY: Consulta el tamaño en frames del siguiente paquete disponible.
            let packet_len = unsafe {
                self.capture_client
                    .GetNextPacketSize()
                    .map_err(|e| format!("GetNextPacketSize failed: {e}"))?
            };
            if packet_len == 0 {
                break;
            }

            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut num_frames: u32 = 0;
            let mut flags: u32 = 0;
            // SAFETY: `GetBuffer` bloquea el paquete WASAPI hasta `ReleaseBuffer`.
            unsafe {
                self.capture_client
                    .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                    .map_err(|e| format!("IAudioCaptureClient::GetBuffer failed: {e}"))?;
            }

            let silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null();
            let stereo_src = decode_to_stereo_i16(
                data_ptr,
                num_frames as usize,
                self.src_channels as usize,
                self.sample_fmt,
                silent,
            );

            // SAFETY: Siempre liberamos el buffer bloqueado por `GetBuffer`.
            unsafe {
                self.capture_client
                    .ReleaseBuffer(num_frames)
                    .map_err(|e| format!("ReleaseBuffer failed: {e}"))?;
            }

            if self.src_rate == AUDIO_SAMPLE_RATE {
                total_out_frames += stereo_src.len() / 2;
                out_pcm_48k_stereo.extend_from_slice(&stereo_src);
            } else {
                let resampled = resample_stereo_linear(&stereo_src, self.src_rate, AUDIO_SAMPLE_RATE);
                total_out_frames += resampled.len() / 2;
                out_pcm_48k_stereo.extend_from_slice(&resampled);
            }
        }
        Ok(total_out_frames)
    }
}

impl Drop for WasapiCapture {
    fn drop(&mut self) {
        // SAFETY: Detiene el flujo WASAPI antes de liberar las interfaces COM.
        unsafe {
            let _ = self.audio_client.Stop();
        }
    }
}

fn parse_mix_format(ptr: *const WAVEFORMATEX) -> Result<(u32, u16, SampleFmt), String> {
    if ptr.is_null() {
        return Err("GetMixFormat returned null".to_string());
    }
    // SAFETY: `ptr` es un `WAVEFORMATEX` válido devuelto por `GetMixFormat`.
    let wf = unsafe { std::ptr::read_unaligned(ptr) };
    let rate = wf.nSamplesPerSec.max(8_000);
    let channels = wf.nChannels.max(1);
    let bits = wf.wBitsPerSample;
    let tag = wf.wFormatTag;
    let fmt = match tag {
        WAVE_FORMAT_IEEE_FLOAT_TAG => SampleFmt::F32,
        WAVE_FORMAT_PCM_TAG if bits == 16 => SampleFmt::I16,
        WAVE_FORMAT_EXTENSIBLE_TAG => {
            // SAFETY: Cuando `wFormatTag == WAVE_FORMAT_EXTENSIBLE`, la estructura es `WAVEFORMATEXTENSIBLE`.
            let ext = unsafe { std::ptr::read_unaligned(ptr as *const WAVEFORMATEXTENSIBLE) };
            let sub = ext.SubFormat;
            if sub.data1 == SUBTYPE_IEEE_FLOAT_DATA1 && bits == 32 {
                SampleFmt::F32
            } else if bits == 16 {
                SampleFmt::I16
            } else {
                return Err(format!("Unsupported WASAPI extensible format: {bits} bits"));
            }
        }
        other => return Err(format!("Unsupported WASAPI format tag: {other}")),
    };
    Ok((rate, channels, fmt))
}

fn decode_to_stereo_i16(
    data_ptr: *const u8,
    frames: usize,
    channels: usize,
    fmt: SampleFmt,
    silent: bool,
) -> Vec<i16> {
    let mut out = vec![0i16; frames * 2];
    if silent || frames == 0 {
        return out;
    }
    match fmt {
        SampleFmt::F32 => {
            // SAFETY: WASAPI entrega `frames * channels` muestras `f32` contiguas.
            let samples = unsafe {
                std::slice::from_raw_parts(data_ptr as *const f32, frames * channels)
            };
            for i in 0..frames {
                let l = samples[i * channels];
                let r = if channels >= 2 { samples[i * channels + 1] } else { l };
                out[i * 2] = (l.clamp(-1.0, 1.0) * 32767.0) as i16;
                out[i * 2 + 1] = (r.clamp(-1.0, 1.0) * 32767.0) as i16;
            }
        }
        SampleFmt::I16 => {
            // SAFETY: WASAPI entrega `frames * channels` muestras `i16` contiguas.
            let samples = unsafe {
                std::slice::from_raw_parts(data_ptr as *const i16, frames * channels)
            };
            for i in 0..frames {
                let l = samples[i * channels];
                let r = if channels >= 2 { samples[i * channels + 1] } else { l };
                out[i * 2] = l;
                out[i * 2 + 1] = r;
            }
        }
    }
    out
}

fn resample_stereo_linear(src: &[i16], in_rate: u32, out_rate: u32) -> Vec<i16> {
    let in_frames = src.len() / 2;
    if in_frames == 0 {
        return Vec::new();
    }
    let out_frames = ((in_frames as u64 * u64::from(out_rate)) / u64::from(in_rate)).max(1) as usize;
    let mut out = Vec::with_capacity(out_frames * 2);
    let step = f64::from(in_rate) / f64::from(out_rate);
    for i in 0..out_frames {
        let pos = i as f64 * step;
        let idx = (pos as usize).min(in_frames - 1);
        let next = (idx + 1).min(in_frames - 1);
        let frac = (pos - idx as f64) as f32;
        for ch in 0..2 {
            let a = f32::from(src[idx * 2 + ch]);
            let b = f32::from(src[next * 2 + ch]);
            out.push((a + (b - a) * frac).round().clamp(-32768.0, 32767.0) as i16);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wasapi_system_loopback_opens_and_drains() {
        let mut cap = WasapiCapture::system_loopback().expect("WASAPI loopback should open");
        let (rate, ch) = cap.format_info();
        println!("[WASAPI] loopback native format: {} Hz, {} ch", rate, ch);
        assert!(rate >= 8_000 && ch >= 1);
        std::thread::sleep(std::time::Duration::from_millis(40));
        let mut buf = Vec::new();
        let _frames = cap.drain_into(&mut buf).expect("drain_into should succeed");
    }
}
