// SPDX-License-Identifier: GPL-3.0-only
//! Mezclador de audio seguro en Rust puro (48 kHz estéreo `f32` -> `i16`)
//! con protección contra recorte (`soft_clip`), ganancia/mute independientes y
//! colas acotadas para evitar deriva respecto al reloj de vídeo.

use std::collections::VecDeque;

/// Configuración del mezclador de audio de Windows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MixerConfig {
    /// Ganancia lineal del audio del sistema (loopback), acotada a `0.0..=10.0`.
    pub system_gain: f32,
    /// Ganancia lineal del micrófono, acotada a `0.0..=10.0` (hasta +20 dB).
    pub mic_gain: f32,
    /// Silencia el audio del sistema sin detener el drenado de su cola.
    pub system_muted: bool,
    /// Silencia el micrófono sin detener el drenado de su cola.
    pub mic_muted: bool,
    /// Límite de frames en cola por fuente (~167 ms a 48 kHz por defecto).
    pub max_buffered_frames: usize,
}

impl Default for MixerConfig {
    fn default() -> Self {
        Self {
            system_gain: 1.0,
            mic_gain: 1.0,
            system_muted: false,
            mic_muted: false,
            max_buffered_frames: 8_000,
        }
    }
}

/// Picos de nivel observados por canal (`[L, R]`) desde la última lectura.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MixerPeaks {
    pub system: [f32; 2],
    pub mic: [f32; 2],
    pub master: [f32; 2],
}

/// Ganancia lineal máxima permitida (+20 dB = 10.0x, protegida por `Limiter`).
pub const MAX_LINEAR_GAIN: f32 = 10.0;

/// Normaliza una ganancia lineal: valores no finitos pasan a `1.0`, finitos a `0.0..=10.0`.
#[inline]
pub fn sanitize_gain(gain: f32) -> f32 {
    if gain.is_finite() {
        gain.clamp(0.0, MAX_LINEAR_GAIN)
    } else {
        1.0
    }
}

/// Sanitiza una muestra `f32` reemplazando `NaN`/`Inf` por `0.0`.
#[inline]
fn sanitize_sample(sample: f32) -> f32 {
    if sample.is_finite() { sample } else { 0.0 }
}

/// Limitador suave sin estado para evitar recorte duro y desbordamiento de `i16`.
///
/// Lineal para `|s| <= 0.9` y rodilla asintótica suave por encima de `0.9`,
/// manteniendo la salida estrictamente acotada en `(-1.0, 1.0)`.
#[inline]
pub fn soft_clip(sample: f32) -> f32 {
    let s = sanitize_sample(sample);
    let a = s.abs();
    if a <= 0.9 {
        s
    } else {
        let over = (a - 0.9).max(0.0);
        (0.9 + 0.1 * (over / (over + 0.1))).copysign(s)
    }
}

/// Convierte frames estéreo `f32` a PCM `i16` intercalado aplicando `soft_clip`.
pub fn f32_stereo_to_i16(frames: &[[f32; 2]], out_i16: &mut Vec<i16>) {
    out_i16.reserve(frames.len() * 2);
    for &[l, r] in frames {
        let cl = soft_clip(l);
        let cr = soft_clip(r);
        out_i16.push((cl * 32767.0).round().clamp(-32767.0, 32767.0) as i16);
        out_i16.push((cr * 32767.0).round().clamp(-32767.0, 32767.0) as i16);
    }
}

/// Mezcla sin estado dos slices alineados de frames estéreo a PCM `i16` intercalado.
///
/// Si un slice es más corto que el otro, la cola faltante se trata como silencio (`0.0`).
pub fn mix_slices_to_i16(
    system: &[[f32; 2]],
    mic: &[[f32; 2]],
    system_gain: f32,
    mic_gain: f32,
    out_i16: &mut Vec<i16>,
) {
    let sg = sanitize_gain(system_gain);
    let mg = sanitize_gain(mic_gain);
    let len = system.len().max(mic.len());
    out_i16.reserve(len * 2);
    for i in 0..len {
        let s = system.get(i).copied().unwrap_or([0.0, 0.0]);
        let m = mic.get(i).copied().unwrap_or([0.0, 0.0]);
        let l = soft_clip(sanitize_sample(s[0]) * sg + sanitize_sample(m[0]) * mg);
        let r = soft_clip(sanitize_sample(s[1]) * sg + sanitize_sample(m[1]) * mg);
        out_i16.push((l * 32767.0).round().clamp(-32767.0, 32767.0) as i16);
        out_i16.push((r * 32767.0).round().clamp(-32767.0, 32767.0) as i16);
    }
}

/// Mezclador de audio con colas independientes acotadas para sistema y micrófono.
#[derive(Debug)]
pub struct WindowsAudioMixer {
    config: MixerConfig,
    system_queue: VecDeque<[f32; 2]>,
    mic_queue: VecDeque<[f32; 2]>,
    peaks: MixerPeaks,
}

impl Default for WindowsAudioMixer {
    fn default() -> Self {
        Self::new(MixerConfig::default())
    }
}

impl WindowsAudioMixer {
    pub fn new(mut config: MixerConfig) -> Self {
        config.system_gain = sanitize_gain(config.system_gain);
        config.mic_gain = sanitize_gain(config.mic_gain);
        config.max_buffered_frames = config.max_buffered_frames.max(1);
        let cap = config.max_buffered_frames.min(16_384);
        Self {
            config,
            system_queue: VecDeque::with_capacity(cap),
            mic_queue: VecDeque::with_capacity(cap),
            peaks: MixerPeaks::default(),
        }
    }

    pub fn config(&self) -> MixerConfig {
        self.config
    }

    pub fn set_system_gain(&mut self, gain: f32) {
        self.config.system_gain = sanitize_gain(gain);
    }

    pub fn set_mic_gain(&mut self, gain: f32) {
        self.config.mic_gain = sanitize_gain(gain);
    }

    pub fn set_system_muted(&mut self, muted: bool) {
        self.config.system_muted = muted;
    }

    pub fn set_mic_muted(&mut self, muted: bool) {
        self.config.mic_muted = muted;
    }

    pub fn system_buffered_frames(&self) -> usize {
        self.system_queue.len()
    }

    pub fn mic_buffered_frames(&self) -> usize {
        self.mic_queue.len()
    }

    /// Añade frames del sistema a la cola, descartando los más antiguos si supera el máximo.
    pub fn push_system(&mut self, frames: &[[f32; 2]]) {
        push_bounded(
            &mut self.system_queue,
            frames,
            self.config.max_buffered_frames,
            &mut self.peaks.system,
        );
    }

    /// Añade frames del micrófono a la cola, descartando los más antiguos si supera el máximo.
    pub fn push_mic(&mut self, frames: &[[f32; 2]]) {
        push_bounded(
            &mut self.mic_queue,
            frames,
            self.config.max_buffered_frames,
            &mut self.peaks.mic,
        );
    }

    /// Emite exactamente `frames` mezclados extrayendo hasta `frames` de cada cola
    /// de forma independiente (rellena con `[0.0, 0.0]` si alguna fuente va corta).
    ///
    /// Devuelve el número de frames añadidos a `out_f32` (`frames`).
    pub fn mix_exact_f32(&mut self, frames: usize, out_f32: &mut Vec<[f32; 2]>) -> usize {
        out_f32.reserve(frames);
        let sg = if self.config.system_muted { 0.0 } else { self.config.system_gain };
        let mg = if self.config.mic_muted { 0.0 } else { self.config.mic_gain };

        for _ in 0..frames {
            let s = self.system_queue.pop_front().unwrap_or([0.0, 0.0]);
            let m = self.mic_queue.pop_front().unwrap_or([0.0, 0.0]);
            let l = s[0] * sg + m[0] * mg;
            let r = s[1] * sg + m[1] * mg;
            self.peaks.master[0] = self.peaks.master[0].max(l.abs());
            self.peaks.master[1] = self.peaks.master[1].max(r.abs());
            out_f32.push([l, r]);
        }
        frames
    }

    /// Emite exactamente `frames` sincronizados para grabación multipista:
    /// `out_mix` (Mezcla), `out_sys` (Sistema/Juego) y `out_mic` (Micrófono).
    pub fn mix_exact_f32_multitrack(
        &mut self,
        frames: usize,
        out_mix: &mut Vec<[f32; 2]>,
        out_sys: &mut Vec<[f32; 2]>,
        out_mic: &mut Vec<[f32; 2]>,
    ) -> usize {
        out_mix.reserve(frames);
        out_sys.reserve(frames);
        out_mic.reserve(frames);
        let sg = if self.config.system_muted { 0.0 } else { self.config.system_gain };
        let mg = if self.config.mic_muted { 0.0 } else { self.config.mic_gain };

        for _ in 0..frames {
            let s = self.system_queue.pop_front().unwrap_or([0.0, 0.0]);
            let m = self.mic_queue.pop_front().unwrap_or([0.0, 0.0]);
            let sl = s[0] * sg;
            let sr = s[1] * sg;
            let ml = m[0] * mg;
            let mr = m[1] * mg;
            let l = sl + ml;
            let r = sr + mr;
            self.peaks.master[0] = self.peaks.master[0].max(l.abs());
            self.peaks.master[1] = self.peaks.master[1].max(r.abs());
            out_sys.push([sl, sr]);
            out_mic.push([ml, mr]);
            out_mix.push([l, r]);
        }
        frames
    }

    /// Mezcla todos los frames disponibles hasta `max_frames` (si se especifica).
    pub fn mix_available_f32(
        &mut self,
        max_frames: Option<usize>,
        out_f32: &mut Vec<[f32; 2]>,
    ) -> usize {
        let n = self
            .system_queue
            .len()
            .max(self.mic_queue.len())
            .min(max_frames.unwrap_or(usize::MAX));
        self.mix_exact_f32(n, out_f32)
    }

    /// Emite exactamente `frames` mezclados en PCM `i16` intercalado con `soft_clip`.
    pub fn mix_exact_i16(&mut self, frames: usize, out_i16: &mut Vec<i16>) -> usize {
        let mut mixed = Vec::with_capacity(frames);
        self.mix_exact_f32(frames, &mut mixed);
        f32_stereo_to_i16(&mixed, out_i16);
        frames
    }

    /// Mezcla los frames disponibles en PCM `i16` intercalado con `soft_clip`.
    pub fn mix_available_i16(
        &mut self,
        max_frames: Option<usize>,
        out_i16: &mut Vec<i16>,
    ) -> usize {
        let n = self
            .system_queue
            .len()
            .max(self.mic_queue.len())
            .min(max_frames.unwrap_or(usize::MAX));
        self.mix_exact_i16(n, out_i16)
    }

    /// Devuelve los picos acumulados desde la última llamada y los reinicia a cero.
    pub fn take_peaks(&mut self) -> MixerPeaks {
        std::mem::take(&mut self.peaks)
    }
}

fn push_bounded(
    queue: &mut VecDeque<[f32; 2]>,
    frames: &[[f32; 2]],
    max_frames: usize,
    peak: &mut [f32; 2],
) {
    if frames.is_empty() {
        return;
    }
    // Si el bloque completo excede la capacidad máxima, nos quedamos sólo con la cola más reciente.
    let slice = if frames.len() >= max_frames {
        queue.clear();
        &frames[frames.len() - max_frames..]
    } else {
        let overflow = (queue.len() + frames.len()).saturating_sub(max_frames);
        if overflow > 0 {
            queue.drain(..overflow);
        }
        frames
    };

    for &[raw_l, raw_r] in slice {
        let l = sanitize_sample(raw_l);
        let r = sanitize_sample(raw_r);
        peak[0] = peak[0].max(l.abs());
        peak[1] = peak[1].max(r.abs());
        queue.push_back([l, r]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soft_clip_bounds_and_linearity() {
        assert_eq!(soft_clip(0.0), 0.0);
        assert_eq!(soft_clip(0.5), 0.5);
        assert_eq!(soft_clip(-0.9), -0.9);
        assert_eq!(soft_clip(0.9), 0.9);

        assert_eq!(soft_clip(f32::NAN), 0.0);
        assert_eq!(soft_clip(f32::INFINITY), 0.0);
        assert_eq!(soft_clip(f32::NEG_INFINITY), 0.0);

        for &x in &[0.95f32, 1.8, 10.0, 100.0] {
            let pos = soft_clip(x);
            let neg = soft_clip(-x);
            assert!(pos > 0.9 && pos < 1.0, "soft_clip({x}) = {pos}");
            assert!(neg < -0.9 && neg > -1.0, "soft_clip(-{x}) = {neg}");
        }
    }

    #[test]
    fn mix_silence_produces_zero_i16() {
        let mut mixer = WindowsAudioMixer::default();
        mixer.push_system(&[[0.0, 0.0]; 16]);
        mixer.push_mic(&[[0.0, 0.0]; 16]);
        let mut out = Vec::new();
        let n = mixer.mix_exact_i16(16, &mut out);
        assert_eq!(n, 16);
        assert_eq!(out.len(), 32);
        assert!(out.iter().all(|&s| s == 0));

        let mut slice_out = Vec::new();
        mix_slices_to_i16(&[[0.0, 0.0]; 4], &[[0.0, 0.0]; 4], 1.0, 1.0, &mut slice_out);
        assert_eq!(slice_out, vec![0i16; 8]);
    }

    #[test]
    fn mix_hot_signals_prevents_clipping_and_overflow() {
        let mut mixer = WindowsAudioMixer::default();
        mixer.push_system(&[[0.9, -0.9]; 8]);
        mixer.push_mic(&[[0.9, -0.9]; 8]);

        let mut out = Vec::new();
        mixer.mix_exact_i16(8, &mut out);
        let (pairs, rem) = out.as_chunks::<2>();
        assert!(rem.is_empty());
        assert_eq!(pairs.len(), 8);
        for &[l, r] in pairs {
            assert!(l > 0 && l < 32767, "unexpected L sample {l}");
            assert!(r < 0 && r > -32767, "unexpected R sample {r}");
        }

        let mut slice_out = Vec::new();
        mix_slices_to_i16(&[[0.9, -0.9]], &[[0.9, -0.9]], 1.0, 1.0, &mut slice_out);
        assert!(slice_out[0] > 0 && slice_out[0] < 32767);
        assert!(slice_out[1] < 0 && slice_out[1] > -32767);
    }

    #[test]
    fn gain_and_mute_controls() {
        let mut mixer = WindowsAudioMixer::new(MixerConfig {
            system_gain: 0.5,
            mic_gain: 2.0,
            system_muted: false,
            mic_muted: false,
            max_buffered_frames: 64,
        });
        mixer.push_system(&[[0.4, 0.2]]);
        mixer.push_mic(&[[0.1, 0.15]]);
        let mut out = Vec::new();
        mixer.mix_exact_f32(1, &mut out);
        assert!((out[0][0] - 0.4).abs() < 1e-6);
        assert!((out[0][1] - 0.4).abs() < 1e-6);

        mixer.set_system_muted(true);
        mixer.set_mic_gain(1.5);
        mixer.push_system(&[[0.8, 0.8]]);
        mixer.push_mic(&[[0.2, 0.2]]);
        out.clear();
        mixer.mix_exact_f32(1, &mut out);
        assert!((out[0][0] - 0.3).abs() < 1e-6);

        mixer.set_system_muted(false);
        mixer.set_mic_muted(true);
        mixer.set_system_gain(f32::NAN);
        mixer.set_mic_gain(100.0);
        assert_eq!(mixer.config().system_gain, 1.0);
        assert_eq!(mixer.config().mic_gain, MAX_LINEAR_GAIN);
        mixer.push_system(&[[0.25, -0.25]]);
        mixer.push_mic(&[[0.5, 0.5]]);
        out.clear();
        mixer.mix_exact_f32(1, &mut out);
        assert!((out[0][0] - 0.25).abs() < 1e-6);
        assert!((out[0][1] + 0.25).abs() < 1e-6);
    }

    #[test]
    fn mismatched_lengths_and_queue_overflow_protection() {
        let mut mixer = WindowsAudioMixer::new(MixerConfig {
            max_buffered_frames: 4,
            ..MixerConfig::default()
        });

        let sys: Vec<[f32; 2]> = (1..=6).map(|i| [i as f32 * 0.1, 0.0]).collect();
        mixer.push_system(&sys);
        // Al superar `max_buffered_frames = 4`, se descartan los frames más antiguos (1 y 2).
        assert_eq!(mixer.system_buffered_frames(), 4);

        // `mic` tiene sólo 2 frames.
        mixer.push_mic(&[[0.01, 0.02], [0.03, 0.04]]);
        assert_eq!(mixer.mic_buffered_frames(), 2);

        // Pedir exactamente 3 frames saca 3 de system (quedando 1) y 2+1 cero de mic (quedando 0).
        let mut out = Vec::new();
        let emitted = mixer.mix_exact_f32(3, &mut out);
        assert_eq!(emitted, 3);
        assert_eq!(out.len(), 3);
        assert_eq!(mixer.system_buffered_frames(), 1);
        assert_eq!(mixer.mic_buffered_frames(), 0);

        // Primer frame: sys[2]=0.3 + mic[0]=0.01
        assert!((out[0][0] - 0.31).abs() < 1e-6);
        assert!((out[0][1] - 0.02).abs() < 1e-6);
        // Segundo frame: sys[3]=0.4 + mic[1]=0.03
        assert!((out[1][0] - 0.43).abs() < 1e-6);
        assert!((out[1][1] - 0.04).abs() < 1e-6);
        // Tercer frame: sys[4]=0.5 + mic padded 0.0
        assert!((out[2][0] - 0.5).abs() < 1e-6);
        assert!((out[2][1] - 0.0).abs() < 1e-6);

        let peaks = mixer.take_peaks();
        assert!((peaks.system[0] - 0.6).abs() < 1e-6);
        assert!((peaks.mic[1] - 0.04).abs() < 1e-6);
        assert!((peaks.master[0] - 0.5).abs() < 1e-6);
        assert_eq!(mixer.take_peaks(), MixerPeaks::default());
    }
}
