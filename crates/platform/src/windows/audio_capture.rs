// SPDX-License-Identifier: GPL-3.0-only
//! Captura de audio en Windows con WASAPI (loopback del sistema o micrófono)
//! normalizada a 48 kHz estéreo (`f32` o PCM 16-bit).

use super::aac::AUDIO_SAMPLE_RATE;
use super::mixer::f32_stereo_to_i16;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
    IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eCapture, eConsole, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::core::PCWSTR;

const WAVE_FORMAT_PCM_TAG: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;
// KSDATAFORMAT_SUBTYPE_PCM = {00000001-0000-0010-8000-00aa00389b71}
const SUBTYPE_PCM_DATA1: u32 = 0x0000_0001;
// KSDATAFORMAT_SUBTYPE_IEEE_FLOAT = {00000003-0000-0010-8000-00aa00389b71}
const SUBTYPE_IEEE_FLOAT_DATA1: u32 = 0x0000_0003;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SampleFmt {
    F32,
    I16,
    I24,
    I32,
}

impl SampleFmt {
    fn bytes_per_sample(self) -> usize {
        match self {
            Self::F32 | Self::I32 => 4,
            Self::I24 => 3,
            Self::I16 => 2,
        }
    }
}

#[derive(Clone, Debug)]
struct LinearResampler {
    in_rate: u32,
    out_rate: u32,
    initialized: bool,
    phase: f64,
    previous: [f32; 2],
}

impl LinearResampler {
    fn new(in_rate: u32, out_rate: u32) -> Self {
        Self {
            in_rate: in_rate.max(1),
            out_rate: out_rate.max(1),
            initialized: false,
            phase: 0.0,
            previous: [0.0, 0.0],
        }
    }

    fn process(&mut self, input: &[[f32; 2]], out: &mut Vec<[f32; 2]>) -> usize {
        if input.is_empty() {
            return 0;
        }
        if self.in_rate == self.out_rate {
            if !self.initialized {
                self.initialized = true;
            }
            self.previous = *input.last().unwrap_or(&[0.0, 0.0]);
            out.extend_from_slice(input);
            return input.len();
        }

        if !self.initialized {
            self.previous = input[0];
            self.phase = 0.0;
            self.initialized = true;
        }

        let step = f64::from(self.in_rate) / f64::from(self.out_rate);
        let n = input.len();
        let limit = (n - 1) as f64;
        let mut pos = self.phase;
        let mut emitted = 0usize;

        let estimated = ((n as f64 / step).ceil() as usize).saturating_add(2);
        out.reserve(estimated);

        while pos < limit {
            let frame = if pos < 0.0 {
                let frac = (pos + 1.0).clamp(0.0, 1.0) as f32;
                lerp_frame(self.previous, input[0], frac)
            } else {
                let idx = (pos as usize).min(n - 2);
                let frac = (pos - idx as f64).clamp(0.0, 1.0) as f32;
                lerp_frame(input[idx], input[idx + 1], frac)
            };
            out.push(frame);
            emitted += 1;
            pos += step;
        }

        self.previous = input[n - 1];
        self.phase = pos - n as f64;
        emitted
    }
}

#[inline]
fn lerp_frame(a: [f32; 2], b: [f32; 2], frac: f32) -> [f32; 2] {
    [a[0] + (b[0] - a[0]) * frac, a[1] + (b[1] - a[1]) * frac]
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
    resampler: LinearResampler,
    scratch_src: Vec<[f32; 2]>,
    _com: ComGuard,
}

impl WasapiCapture {
    /// Captura el audio del sistema (loopback del dispositivo de salida por defecto).
    pub fn system_loopback() -> Result<Self, String> {
        Self::system_loopback_device(None)
    }

    /// Captura el audio del sistema (loopback) en el endpoint de salida `device_id`
    /// de WASAPI, o el dispositivo de salida predeterminado si es `None`.
    pub fn system_loopback_device(device_id: Option<&str>) -> Result<Self, String> {
        Self::open(true, device_id)
    }

    /// Captura el micrófono por defecto.
    pub fn microphone() -> Result<Self, String> {
        Self::open(false, None)
    }

    /// Captura el micrófono especificado por su `device_id` de WASAPI, o el predeterminado si es `None`.
    pub fn microphone_device(device_id: Option<&str>) -> Result<Self, String> {
        Self::open(false, device_id)
    }

    fn open(loopback: bool, device_id: Option<&str>) -> Result<Self, String> {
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
            let device: IMMDevice = match device_id {
                Some(id) => {
                    if id.is_empty() {
                        return Err("WASAPI device id must not be empty".to_string());
                    }
                    let mut wide: Vec<u16> = id.encode_utf16().collect();
                    if wide.contains(&0) {
                        return Err("WASAPI device id contains interior NUL".to_string());
                    }
                    wide.push(0);
                    // SAFETY: `wide` es una cadena UTF-16 terminada en nulo válida durante toda la llamada a `GetDevice`.
                    unsafe {
                        enumerator
                            .GetDevice(PCWSTR(wide.as_ptr()))
                            .map_err(|e| format!("IMMDeviceEnumerator::GetDevice('{id}') failed: {e}"))?
                    }
                }
                None => {
                    // SAFETY: Obtiene el dispositivo de audio por defecto del sistema.
                    unsafe {
                        enumerator
                            .GetDefaultAudioEndpoint(flow, eConsole)
                            .map_err(|e| format!("GetDefaultAudioEndpoint failed: {e}"))?
                    }
                }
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
            let parsed = parse_mix_format(mix_ptr);

            let init_res = match parsed {
                Ok((src_rate, src_channels, sample_fmt)) => {
                    let stream_flags = if loopback { AUDCLNT_STREAMFLAGS_LOOPBACK } else { 0 };
                    // Buffer de 100 ms (1_000_000 unidades de 100 ns) en modo compartido.
                    // SAFETY: `mix_ptr` es un `WAVEFORMATEX` válido devuelto por `GetMixFormat`.
                    let res = unsafe {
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
                    res.map_err(|e| format!("IAudioClient::Initialize failed: {e}"))?;
                    (src_rate, src_channels, sample_fmt)
                }
                Err(err) => {
                    // SAFETY: Liberamos `mix_ptr` incluso si `parse_mix_format` devuelve error.
                    unsafe {
                        CoTaskMemFree(Some(mix_ptr as *const std::ffi::c_void));
                    }
                    return Err(err);
                }
            };
            let (src_rate, src_channels, sample_fmt) = init_res;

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
                resampler: LinearResampler::new(src_rate, AUDIO_SAMPLE_RATE),
                scratch_src: Vec::with_capacity(4096),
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

    /// Drena todos los paquetes disponibles en WASAPI y los añade a `out_48k_stereo`
    /// como frames `f32` estéreo `[L, R]` a 48 kHz.
    pub fn drain_f32_into(&mut self, out_48k_stereo: &mut Vec<[f32; 2]>) -> Result<usize, String> {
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

            let frames = num_frames as usize;
            let silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null();

            self.scratch_src.clear();
            if frames > 0 {
                if silent {
                    self.scratch_src.resize(frames, [0.0, 0.0]);
                } else {
                    let byte_len = frames
                        .saturating_mul(self.src_channels as usize)
                        .saturating_mul(self.sample_fmt.bytes_per_sample());
                    // SAFETY: WASAPI garantiza que `data_ptr` apunta a `num_frames` frames contiguos
                    // del formato reportado por `GetMixFormat` hasta llamar a `ReleaseBuffer`.
                    let raw_bytes = unsafe { std::slice::from_raw_parts(data_ptr, byte_len) };
                    decode_bytes_to_stereo_f32(
                        raw_bytes,
                        frames,
                        self.src_channels as usize,
                        self.sample_fmt,
                        &mut self.scratch_src,
                    );
                }
            }

            // SAFETY: Siempre liberamos el buffer bloqueado por `GetBuffer`.
            unsafe {
                self.capture_client
                    .ReleaseBuffer(num_frames)
                    .map_err(|e| format!("ReleaseBuffer failed: {e}"))?;
            }

            if frames == 0 {
                continue;
            }
            total_out_frames += self.resampler.process(&self.scratch_src, out_48k_stereo);
        }
        Ok(total_out_frames)
    }

    /// Drena todos los paquetes disponibles en WASAPI y los añade a `out_pcm_48k_stereo`
    /// como PCM 16-bit estéreo a 48 kHz.
    pub fn drain_into(&mut self, out_pcm_48k_stereo: &mut Vec<i16>) -> Result<usize, String> {
        let mut f32_buf = Vec::new();
        let frames = self.drain_f32_into(&mut f32_buf)?;
        f32_stereo_to_i16(&f32_buf, out_pcm_48k_stereo);
        Ok(frames)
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
        WAVE_FORMAT_IEEE_FLOAT_TAG if bits == 32 => SampleFmt::F32,
        WAVE_FORMAT_PCM_TAG if bits == 16 => SampleFmt::I16,
        WAVE_FORMAT_PCM_TAG if bits == 24 => SampleFmt::I24,
        WAVE_FORMAT_PCM_TAG if bits == 32 => SampleFmt::I32,
        WAVE_FORMAT_EXTENSIBLE_TAG => {
            // SAFETY: Cuando `wFormatTag == WAVE_FORMAT_EXTENSIBLE`, la estructura es `WAVEFORMATEXTENSIBLE`.
            let ext = unsafe { std::ptr::read_unaligned(ptr as *const WAVEFORMATEXTENSIBLE) };
            let sub = ext.SubFormat;
            if sub.data1 == SUBTYPE_IEEE_FLOAT_DATA1 && bits == 32 {
                SampleFmt::F32
            } else if sub.data1 == SUBTYPE_PCM_DATA1 && bits == 16 {
                SampleFmt::I16
            } else if sub.data1 == SUBTYPE_PCM_DATA1 && bits == 24 {
                SampleFmt::I24
            } else if sub.data1 == SUBTYPE_PCM_DATA1 && bits == 32 {
                SampleFmt::I32
            } else {
                return Err(format!(
                    "Unsupported WASAPI extensible format: subformat=0x{:08x}, {bits} bits",
                    sub.data1
                ));
            }
        }
        other => return Err(format!("Unsupported WASAPI format tag: {other} ({bits} bits)")),
    };
    Ok((rate, channels, fmt))
}

#[inline]
fn sanitize_f32(x: f32) -> f32 {
    if x.is_finite() { x } else { 0.0 }
}

fn decode_bytes_to_stereo_f32(
    bytes: &[u8],
    frames: usize,
    channels: usize,
    fmt: SampleFmt,
    out: &mut Vec<[f32; 2]>,
) {
    if frames == 0 || channels == 0 {
        return;
    }
    let bps = fmt.bytes_per_sample();
    let needed = frames.saturating_mul(channels).saturating_mul(bps);
    if bytes.len() < needed {
        return;
    }

    out.reserve(frames);
    let stride = channels * bps;
    for i in 0..frames {
        let base = i * stride;
        let l = read_sample_f32(&bytes[base..base + bps], fmt);
        let r = if channels >= 2 {
            read_sample_f32(&bytes[base + bps..base + 2 * bps], fmt)
        } else {
            l
        };
        out.push([l, r]);
    }
}

#[inline]
fn read_sample_f32(bytes: &[u8], fmt: SampleFmt) -> f32 {
    match fmt {
        SampleFmt::F32 => {
            let v = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            sanitize_f32(v)
        }
        SampleFmt::I16 => {
            let v = i16::from_le_bytes([bytes[0], bytes[1]]);
            f32::from(v) / 32_768.0
        }
        SampleFmt::I24 => {
            let raw = ((i32::from(bytes[0]))
                | (i32::from(bytes[1]) << 8)
                | (i32::from(bytes[2]) << 16))
                << 8
                >> 8;
            raw as f32 / 8_388_608.0
        }
        SampleFmt::I32 => {
            let v = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            (f64::from(v) / 2_147_483_648.0) as f32
        }
    }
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

    #[test]
    fn decode_mono_f32_and_sanitizes_non_finite() {
        let mut raw = Vec::new();
        for &v in &[0.5f32, f32::NAN, -0.25f32, f32::INFINITY] {
            raw.extend_from_slice(&v.to_le_bytes());
        }
        let mut out = Vec::new();
        decode_bytes_to_stereo_f32(&raw, 4, 1, SampleFmt::F32, &mut out);
        assert_eq!(out.len(), 4);
        assert_eq!(out[0], [0.5, 0.5]);
        assert_eq!(out[1], [0.0, 0.0]);
        assert_eq!(out[2], [-0.25, -0.25]);
        assert_eq!(out[3], [0.0, 0.0]);
    }

    #[test]
    fn decode_i24_and_i32_pcm_samples() {
        // 24-bit packed stereo: frame 0 = (+max, min), frame 1 = (-1, 0)
        let raw_24 = [
            0xFF, 0xFF, 0x7F, // +8388607
            0x00, 0x00, 0x80, // -8388608 (-1.0)
            0xFF, 0xFF, 0xFF, // -1
            0x00, 0x00, 0x00, // 0
        ];
        let mut out_24 = Vec::new();
        decode_bytes_to_stereo_f32(&raw_24, 2, 2, SampleFmt::I24, &mut out_24);
        assert_eq!(out_24.len(), 2);
        assert!((out_24[0][0] - (8_388_607.0 / 8_388_608.0)).abs() < 1e-6);
        assert_eq!(out_24[0][1], -1.0);
        assert!((out_24[1][0] + (1.0 / 8_388_608.0)).abs() < 1e-7);
        assert_eq!(out_24[1][1], 0.0);

        // 32-bit PCM (y 24-in-32 MSB-aligned): +0.5 y -1.0
        let mut raw_32 = Vec::new();
        raw_32.extend_from_slice(&(i32::MAX / 2 + 1).to_le_bytes()); // ~0.5
        raw_32.extend_from_slice(&i32::MIN.to_le_bytes()); // -1.0
        raw_32.extend_from_slice(&0i32.to_le_bytes()); // extra ch2 ignored
        let mut out_32 = Vec::new();
        decode_bytes_to_stereo_f32(&raw_32, 1, 3, SampleFmt::I32, &mut out_32);
        assert_eq!(out_32.len(), 1);
        assert!((out_32[0][0] - 0.5).abs() < 1e-6);
        assert_eq!(out_32[0][1], -1.0);
    }

    #[test]
    fn stateful_resampler_44100_to_48000_across_split_packets() {
        // Rampa lineal: y[k] = k / 1000.0 (al inicio no hay salto desde [0.0, 0.0]).
        let input: Vec<[f32; 2]> = (100..541)
            .map(|k| {
                let v = k as f32 * 0.001;
                [v, -v]
            })
            .collect();

        // Resampleado en un único bloque.
        let mut whole_resampler = LinearResampler::new(44_100, 48_000);
        let mut whole_out = Vec::new();
        whole_resampler.process(&input, &mut whole_out);

        // Resampleado en trozos pequeños + un paquete vacío intermedio que NO debe alterar el estado.
        let mut split_resampler = LinearResampler::new(44_100, 48_000);
        let mut split_out = Vec::new();
        split_resampler.process(&input[..1], &mut split_out);
        let empty_added = split_resampler.process(&[], &mut split_out);
        assert_eq!(empty_added, 0);
        split_resampler.process(&input[1..137], &mut split_out);
        split_resampler.process(&[], &mut split_out);
        split_resampler.process(&input[137..290], &mut split_out);
        split_resampler.process(&input[290..], &mut split_out);

        assert_eq!(split_out.len(), whole_out.len());
        assert!(!split_out.is_empty());
        // Sin transitorio desde cero: la primera muestra empieza exactamente en `input[0]`.
        assert!((split_out[0][0] - input[0][0]).abs() < 1e-6);
        for (i, (a, b)) in whole_out.iter().zip(split_out.iter()).enumerate() {
            assert!(
                (a[0] - b[0]).abs() < 1e-5 && (a[1] - b[1]).abs() < 1e-5,
                "mismatch at output frame {i}: whole={a:?} vs split={b:?}"
            );
        }
    }

    #[test]
    fn system_loopback_device_rejects_empty_and_interior_nul_ids() {
        let empty = WasapiCapture::system_loopback_device(Some(""));
        assert!(empty.is_err(), "empty device id should be rejected");
        let nul = WasapiCapture::system_loopback_device(Some("dev\0id"));
        assert!(nul.is_err(), "interior NUL device id should be rejected");
    }

    #[test]
    fn empty_packet_before_first_audio_does_not_initialize_resampler() {
        let mut resampler = LinearResampler::new(44_100, 48_000);
        let mut out = Vec::new();
        assert_eq!(resampler.process(&[], &mut out), 0);
        assert!(!resampler.initialized);
        assert_eq!(resampler.phase, 0.0);
        assert!(out.is_empty());
    }
}
