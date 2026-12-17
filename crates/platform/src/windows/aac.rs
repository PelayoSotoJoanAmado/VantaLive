// SPDX-License-Identifier: GPL-3.0-only
//! Codificador AAC-LC nativo en Windows mediante Media Foundation (`MFT_CATEGORY_AUDIO_ENCODER`).
//!
//! Recibe PCM 16-bit estéreo a 48 kHz y emite paquetes AAC-LC crudos (`payload_type = 0`,
//! sin cabecera ADTS), listos para `flv::audio_frame_track` y el muxer MP4 de Midulive.

use super::mf::MfSession;
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFMediaType, IMFTransform, MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION,
    MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFMediaType_Audio, MFTEnumEx, MFT_CATEGORY_AUDIO_ENCODER, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO,
};
use windows::Win32::System::Com::CoTaskMemFree;

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u32 = 2;

/// Paquete AAC-LC crudo (sin cabecera ADTS) con su marca de tiempo en ms.
#[derive(Clone, Debug)]
pub struct EncodedAudioPacket {
    pub data: Vec<u8>,
    pub pts_ms: u32,
}

/// Codificador AAC-LC de Media Foundation (48 kHz estéreo).
///
/// Orden de campos: `mft` se libera antes de `_mf` (`MFShutdown`).
pub struct WindowsAacEncoder {
    mft: IMFTransform,
    mft_provides_samples: bool,
    output_buf_size: u32,
    samples_fed: u64,
    _mf: MfSession,
}

impl WindowsAacEncoder {
    /// Crea un codificador AAC-LC estéreo a 48 kHz con bitrate `bitrate_bps` (ej. 128_000 o 160_000).
    pub fn new(bitrate_bps: u32) -> Result<Self, String> {
        let mf = MfSession::start()?;
        let mft = activate_aac_mft()?;

        // En el encoder AAC de Media Foundation se configura primero la entrada (PCM 16-bit 48 kHz estéreo)
        // y luego la salida (AAC-LC raw payload).
        let in_type = build_pcm_input_type()?;
        // SAFETY: `mft` y `in_type` son punteros COM válidos; stream 0 es la entrada principal.
        unsafe {
            mft.SetInputType(0, &in_type, 0)
                .map_err(|e| format!("AAC SetInputType(PCM) failed: {e}"))?;
        }

        let out_type = build_aac_output_type(bitrate_bps)?;
        // SAFETY: `mft` y `out_type` son punteros COM válidos; stream 0 es la salida principal.
        unsafe {
            mft.SetOutputType(0, &out_type, 0)
                .map_err(|e| format!("AAC SetOutputType(AAC) failed: {e}"))?;
        }

        // SAFETY: `GetOutputStreamInfo` devuelve una estructura POD para stream 0.
        let out_info = unsafe {
            mft.GetOutputStreamInfo(0)
                .map_err(|e| format!("AAC GetOutputStreamInfo failed: {e}"))?
        };
        let mft_provides_samples =
            (out_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        let output_buf_size = out_info.cbSize.max(4096);

        // SAFETY: Secuencia estándar de arranque de streaming en el MFT.
        unsafe {
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| format!("AAC BEGIN_STREAMING failed: {e}"))?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| format!("AAC START_OF_STREAM failed: {e}"))?;
        }

        Ok(Self {
            mft,
            mft_provides_samples,
            output_buf_size,
            samples_fed: 0,
            _mf: mf,
        })
    }

    /// Codifica muestras PCM 16-bit estéreo intercaladas (`[L0, R0, L1, R1, ...]`) a 48 kHz.
    pub fn encode_pcm_i16(&mut self, pcm: &[i16]) -> Result<Vec<EncodedAudioPacket>, String> {
        if pcm.is_empty() {
            return Ok(Vec::new());
        }
        let frames = (pcm.len() / AUDIO_CHANNELS as usize) as u64;
        let byte_len = std::mem::size_of_val(pcm) as u32;
        let pts_100ns = (self.samples_fed * 10_000_000 / u64::from(AUDIO_SAMPLE_RATE)) as i64;
        let dur_100ns = (frames * 10_000_000 / u64::from(AUDIO_SAMPLE_RATE)) as i64;
        self.samples_fed += frames;

        // SAFETY: Creamos un `IMFSample` y un `IMFMediaBuffer` contiguo de `byte_len` bytes.
        let sample = unsafe { MFCreateSample().map_err(|e| format!("MFCreateSample failed: {e}"))? };
        // SAFETY: `MFCreateMemoryBuffer` asigna un buffer lineal de `byte_len` bytes.
        let buffer = unsafe {
            MFCreateMemoryBuffer(byte_len).map_err(|e| format!("MFCreateMemoryBuffer failed: {e}"))?
        };
        let mut dst_ptr: *mut u8 = std::ptr::null_mut();
        // SAFETY: `Lock` entrega un puntero válido de al menos `byte_len` bytes hasta `Unlock`.
        unsafe {
            buffer
                .Lock(&mut dst_ptr, None, None)
                .map_err(|e| format!("IMFMediaBuffer::Lock failed: {e}"))?;
            if !dst_ptr.is_null() {
                std::ptr::copy_nonoverlapping(pcm.as_ptr() as *const u8, dst_ptr, byte_len as usize);
            }
            let _ = buffer.Unlock();
            buffer
                .SetCurrentLength(byte_len)
                .map_err(|e| format!("SetCurrentLength failed: {e}"))?;
            sample
                .AddBuffer(&buffer)
                .map_err(|e| format!("AddBuffer failed: {e}"))?;
            sample
                .SetSampleTime(pts_100ns)
                .map_err(|e| format!("SetSampleTime failed: {e}"))?;
            sample
                .SetSampleDuration(dur_100ns)
                .map_err(|e| format!("SetSampleDuration failed: {e}"))?;
        }

        // SAFETY: `ProcessInput` envía el bloque PCM al encoder síncrono AAC.
        unsafe {
            self.mft
                .ProcessInput(0, &sample, 0)
                .map_err(|e| format!("AAC ProcessInput failed: {e}"))?;
        }

        self.drain_outputs()
    }

    /// Vacía los últimos paquetes AAC pendientes al finalizar la grabación.
    pub fn finish(&mut self) -> Result<Vec<EncodedAudioPacket>, String> {
        // SAFETY: Secuencia estándar de drenado en Media Foundation.
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }
        self.drain_outputs()
    }

    fn drain_outputs(&mut self) -> Result<Vec<EncodedAudioPacket>, String> {
        let mut out = Vec::new();
        while let Some(pkt) = self.pull_one_output()? {
            out.push(pkt);
        }
        Ok(out)
    }

    fn pull_one_output(&mut self) -> Result<Option<EncodedAudioPacket>, String> {
        let preallocated = if self.mft_provides_samples {
            None
        } else {
            // SAFETY: Reservamos `IMFSample` de salida.
            let sample = unsafe { MFCreateSample().map_err(|e| format!("MFCreateSample(out) failed: {e}"))? };
            // SAFETY: Reservamos `IMFMediaBuffer` de `output_buf_size` bytes.
            let buffer = unsafe {
                MFCreateMemoryBuffer(self.output_buf_size)
                    .map_err(|e| format!("MFCreateMemoryBuffer(out) failed: {e}"))?
            };
            // SAFETY: Adjuntamos el buffer al sample recién creado.
            unsafe {
                sample
                    .AddBuffer(&buffer)
                    .map_err(|e| format!("AddBuffer(out) failed: {e}"))?;
            }
            Some(sample)
        };

        let mut output_buffers = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: std::mem::ManuallyDrop::new(preallocated),
            dwStatus: 0,
            pEvents: std::mem::ManuallyDrop::new(None),
        }];
        let mut status: u32 = 0;

        // SAFETY: `output_buffers` apunta a 1 slot válido; liberamos los `ManuallyDrop` abajo.
        let res = unsafe { self.mft.ProcessOutput(0, &mut output_buffers, &mut status) };
        // SAFETY: Recuperamos `pSample` para liberar su referencia COM al salir.
        let out_sample = unsafe { std::mem::ManuallyDrop::take(&mut output_buffers[0].pSample) };
        // SAFETY: Recuperamos `pEvents` para liberar cualquier evento COM devuelto.
        let _out_events = unsafe { std::mem::ManuallyDrop::take(&mut output_buffers[0].pEvents) };

        if res.is_err() {
            return Ok(None);
        }
        let Some(sample) = out_sample else {
            return Ok(None);
        };

        // SAFETY: `ConvertToContiguousBuffer` devuelve los bytes AAC crudos del paquete.
        let buffer = unsafe {
            sample
                .ConvertToContiguousBuffer()
                .map_err(|e| format!("AAC ConvertToContiguousBuffer failed: {e}"))?
        };
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut len: u32 = 0;
        // SAFETY: `Lock` fija el puntero válido por `len` bytes hasta `Unlock`.
        let data = unsafe {
            buffer
                .Lock(&mut ptr, None, Some(&mut len))
                .map_err(|e| format!("AAC Lock failed: {e}"))?;
            let bytes = if !ptr.is_null() && len > 0 {
                std::slice::from_raw_parts(ptr, len as usize).to_vec()
            } else {
                Vec::new()
            };
            let _ = buffer.Unlock();
            bytes
        };
        // SAFETY: Consulta escalar de timestamp en unidades de 100 ns.
        let pts_100ns = unsafe { sample.GetSampleTime().unwrap_or(0) }.max(0);
        let pts_ms = (pts_100ns / 10_000) as u32;
        if data.is_empty() {
            return Ok(None);
        }
        Ok(Some(EncodedAudioPacket { data, pts_ms }))
    }
}

fn activate_aac_mft() -> Result<IMFTransform, String> {
    let output_type = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Audio,
        guidSubtype: MFAudioFormat_AAC,
    };
    let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count: u32 = 0;

    // SAFETY: `MFTEnumEx` asigna un array COM de `count` elementos que liberamos con `CoTaskMemFree`.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_AUDIO_ENCODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&output_type),
            &mut activates_ptr,
            &mut count,
        )
        .map_err(|e| format!("MFTEnumEx(AAC) failed: {e}"))?;
    }

    let mut result = Err("No Windows Media Foundation AAC encoder MFT found".to_string());
    if !activates_ptr.is_null() {
        // SAFETY: `activates_ptr` apunta a `count` slots válidos.
        let slice = unsafe { std::slice::from_raw_parts_mut(activates_ptr, count as usize) };
        for slot in slice.iter_mut() {
            if let Some(activate) = slot.take()
                && result.is_err()
            {
                // SAFETY: `ActivateObject` instancia el `IMFTransform` del encoder AAC.
                result = unsafe {
                    activate
                        .ActivateObject::<IMFTransform>()
                        .map_err(|e| format!("AAC ActivateObject failed: {e}"))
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

fn build_pcm_input_type() -> Result<IMFMediaType, String> {
    // SAFETY: `MFCreateMediaType` crea un `IMFMediaType` vacío.
    let mt = unsafe { MFCreateMediaType().map_err(|e| format!("MFCreateMediaType failed: {e}"))? };
    // SAFETY: Atributos PCM estándar (48 kHz, 2 canales, 16-bit).
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
            .map_err(|e| format!("AAC in major failed: {e}"))?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
            .map_err(|e| format!("AAC in subtype failed: {e}"))?;
        mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
            .map_err(|e| format!("AAC in bits failed: {e}"))?;
        mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_SAMPLE_RATE)
            .map_err(|e| format!("AAC in rate failed: {e}"))?;
        mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, AUDIO_CHANNELS)
            .map_err(|e| format!("AAC in channels failed: {e}"))?;
    }
    Ok(mt)
}

fn build_aac_output_type(bitrate_bps: u32) -> Result<IMFMediaType, String> {
    // Media Foundation AAC soporta bitrates estándar: 96k, 128k, 160k, 192k.
    let bytes_per_sec = match bitrate_bps {
        0..=112_000 => 12_000,
        112_001..=144_000 => 16_000,
        144_001..=176_000 => 20_000,
        _ => 24_000,
    };
    // SAFETY: `MFCreateMediaType` crea un `IMFMediaType` vacío.
    let mt = unsafe { MFCreateMediaType().map_err(|e| format!("MFCreateMediaType failed: {e}"))? };
    // SAFETY: Atributos AAC-LC crudo (payload_type = 0, perfil 0x29 = AAC-LC L2).
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
            .map_err(|e| format!("AAC out major failed: {e}"))?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)
            .map_err(|e| format!("AAC out subtype failed: {e}"))?;
        mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
            .map_err(|e| format!("AAC out bits failed: {e}"))?;
        mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_SAMPLE_RATE)
            .map_err(|e| format!("AAC out rate failed: {e}"))?;
        mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, AUDIO_CHANNELS)
            .map_err(|e| format!("AAC out channels failed: {e}"))?;
        mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bytes_per_sec)
            .map_err(|e| format!("AAC out bitrate failed: {e}"))?;
        mt.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)
            .map_err(|e| format!("AAC payload type failed: {e}"))?;
        let _ = mt.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29);
    }
    Ok(mt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_stereo_pcm_into_raw_aac_packets() {
        let mut enc = WindowsAacEncoder::new(160_000).expect("WindowsAacEncoder should initialize");
        let mut pcm = Vec::with_capacity(AUDIO_SAMPLE_RATE as usize * 2);
        for i in 0..AUDIO_SAMPLE_RATE {
            let t = i as f32 / AUDIO_SAMPLE_RATE as f32;
            let sample = ((t * 440.0 * std::f32::consts::TAU).sin() * 8000.0) as i16;
            pcm.push(sample);
            pcm.push(sample);
        }
        let mut packets = Vec::new();
        for chunk in pcm.chunks(1024 * 2) {
            packets.extend(enc.encode_pcm_i16(chunk).expect("encode_pcm_i16 should succeed"));
        }
        packets.extend(enc.finish().expect("finish should succeed"));

        println!("[AAC] encoded_packets={} first_len={}", packets.len(), packets.first().map_or(0, |p| p.data.len()));
        assert!(packets.len() >= 40, "expected ~46 AAC packets for 1s of audio, got {}", packets.len());
        assert!(packets.iter().all(|p| !p.data.is_empty()));
    }
}
