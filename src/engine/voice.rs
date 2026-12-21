//! Procesado de la voz y protección de la salida.
//!
//! - Micrófono: filtro paso alto (golpes de aire, retumbe y efecto de
//!   proximidad) y compresor suave (subidas de voz), antes del volumen.
//! - Máster: limitador con anticipación, siempre activo; nada sale por encima
//!   de −1 dBFS y la onda no se deforma como con un recorte.
//! - Detección de saturación en la entrada: lo que ya llega recortado del micro
//!   o de la interfaz no se puede reparar, sólo avisar.

use super::audio::SAMPLE_RATE;
use nnnoiseless::DenoiseState;
use std::collections::VecDeque;

const CHANNELS: usize = 2;
/// Tamaño de bloque nativo de RNNoise a 48 kHz (10 ms).
pub const RNNOISE_FRAME_SIZE: usize = DenoiseState::FRAME_SIZE;
const PCM16_SCALE: f32 = 32_768.0;

/// Corte del paso alto: por debajo no hay voz útil, sólo golpes de aire y retumbe.
const HIGH_PASS_HZ: f64 = 80.0;

/// Noise Gate: valores por defecto, histéresis y tiempos de apertura/retención/cierre.
pub const NOISE_GATE_DEFAULT_THRESHOLD_DB: f32 = -42.0;
pub const NOISE_GATE_MIN_THRESHOLD_DB: f32 = -70.0;
pub const NOISE_GATE_MAX_THRESHOLD_DB: f32 = -10.0;
const NOISE_GATE_HYSTERESIS_DB: f32 = 4.0;
const NOISE_GATE_ATTACK_MS: f32 = 5.0;
const NOISE_GATE_HOLD_MS: f32 = 80.0;
const NOISE_GATE_RELEASE_MS: f32 = 120.0;

/// Compresor: umbral, relación, rodilla, tiempos y ganancia de compensación.
const COMP_THRESHOLD_DB: f32 = -18.0;
const COMP_RATIO: f32 = 3.0;
const COMP_KNEE_DB: f32 = 6.0;
const COMP_ATTACK_MS: f32 = 5.0;
const COMP_RELEASE_MS: f32 = 150.0;
/// Compensa lo que el compresor quita a la voz normal: el nivel habitual
/// apenas cambia y las subidas quedan contenidas.
const COMP_MAKEUP_DB: f32 = 3.0;

/// Techo del limitador: −1 dBFS deja margen para los picos entre muestras que
/// añade el codificador AAC al reconstruir la onda.
pub const LIMITER_CEILING: f32 = 0.891_250_9;
/// Anticipación del limitador (5 ms): el audio sale con este retraso, que se
/// descuenta de las marcas de tiempo del AAC para no desincronizar el vídeo.
pub const LIMITER_LOOKAHEAD: usize = SAMPLE_RATE as usize / 200;
const LIMITER_RELEASE_MS: f32 = 80.0;

/// Una muestra a 0 dBFS (o más): el convertidor del micro o de la interfaz ya
/// no tiene margen. Un recorte aplana la onda durante varias muestras seguidas.
const CLIP_LEVEL: f32 = 0.999;
const CLIP_RUN: u8 = 3;

/// Coeficiente de un filtro de un polo con la constante de tiempo dada.
fn time_coef(ms: f32) -> f32 {
    (-1.0 / (ms * 0.001 * SAMPLE_RATE as f32)).exp()
}

fn db_to_gain(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// Paso alto de segundo orden (Butterworth, 12 dB/octava). En f64: a 80 Hz con
/// 48 kHz los polos están muy cerca de 1 y en f32 el filtro añadiría ruido.
#[derive(Clone, Copy)]
struct HighPass {
    b: [f64; 3],
    a: [f64; 2],
    state: [[f64; 2]; CHANNELS],
}

impl HighPass {
    fn new(cutoff_hz: f64) -> Self {
        let w0 = std::f64::consts::TAU * cutoff_hz / f64::from(SAMPLE_RATE);
        let alpha = w0.sin() / (2.0 * std::f64::consts::FRAC_1_SQRT_2);
        let cos = w0.cos();
        let a0 = 1.0 + alpha;
        let b = [(1.0 + cos) / 2.0 / a0, -(1.0 + cos) / a0, (1.0 + cos) / 2.0 / a0];
        Self { b, a: [-2.0 * cos / a0, (1.0 - alpha) / a0], state: [[0.0; 2]; CHANNELS] }
    }

    fn reset(&mut self) {
        self.state = [[0.0; 2]; CHANNELS];
    }

    #[inline(always)]
    fn process(&mut self, frame: &mut [f32; CHANNELS]) {
        let Self { b, a, state } = self;
        for (x, z) in frame.iter_mut().zip(state) {
            // Forma directa II transpuesta.
            let input = f64::from(*x);
            let y = b[0] * input + z[0];
            z[0] = b[1] * input - a[0] * y + z[1];
            z[1] = b[2] * input - a[1] * y;
            *x = y as f32;
        }
    }
}

/// Compresor estéreo enlazado con detector de picos y suavizado en dB.
#[derive(Clone, Copy)]
struct Compressor {
    /// Reducción de ganancia actual (dB, ≥ 0).
    reduction: f32,
    attack: f32,
    release: f32,
    makeup: f32,
    makeup_gain: f32,
    /// Por debajo de este nivel no hay reducción: se evitan logaritmos en
    /// silencio y en la voz tranquila.
    knee_start: f32,
}

impl Compressor {
    fn new() -> Self {
        Self {
            reduction: 0.0,
            attack: time_coef(COMP_ATTACK_MS),
            release: time_coef(COMP_RELEASE_MS),
            makeup: COMP_MAKEUP_DB,
            makeup_gain: db_to_gain(COMP_MAKEUP_DB),
            knee_start: db_to_gain(COMP_THRESHOLD_DB - COMP_KNEE_DB / 2.0),
        }
    }

    fn reset(&mut self) {
        self.reduction = 0.0;
    }

    /// Reducción estática (dB) para un nivel de entrada (dB), con rodilla suave.
    fn static_reduction(level_db: f32) -> f32 {
        let over = level_db - COMP_THRESHOLD_DB;
        let slope = 1.0 - 1.0 / COMP_RATIO;
        if 2.0 * over <= -COMP_KNEE_DB {
            0.0
        } else if 2.0 * over < COMP_KNEE_DB {
            let x = over + COMP_KNEE_DB / 2.0;
            slope * x * x / (2.0 * COMP_KNEE_DB)
        } else {
            slope * over
        }
    }

    #[inline(always)]
    fn process(&mut self, frame: &mut [f32; CHANNELS]) {
        let level = frame[0].abs().max(frame[1].abs());
        let target = if level > self.knee_start { Self::static_reduction(20.0 * level.log10()) } else { 0.0 };
        let coef = if target > self.reduction { self.attack } else { self.release };
        self.reduction = target + (self.reduction - target) * coef;
        if self.reduction < 1e-6 {
            self.reduction = 0.0;
        }
        let gain = if self.reduction == 0.0 { self.makeup_gain } else { db_to_gain(self.makeup - self.reduction) };
        for x in frame {
            *x *= gain;
        }
    }
}

/// Noise Gate DSP ligero (~0% CPU) con histéresis, tiempo de retención y
/// ataque/liberación suaves para silenciar ruido de fondo bajo el umbral sin
/// cortar el inicio ni el final de las palabras.
#[derive(Clone, Copy, Debug)]
pub struct NoiseGate {
    enabled: bool,
    threshold_db: f32,
    open_threshold: f32,
    close_threshold: f32,
    attack: f32,
    release: f32,
    hold_samples: u32,
    hold_remaining: u32,
    is_open: bool,
    gain: f32,
}

impl Default for NoiseGate {
    fn default() -> Self {
        Self::new(false, NOISE_GATE_DEFAULT_THRESHOLD_DB)
    }
}

impl NoiseGate {
    pub fn new(enabled: bool, threshold_db: f32) -> Self {
        let mut gate = Self {
            enabled,
            threshold_db: NOISE_GATE_DEFAULT_THRESHOLD_DB,
            open_threshold: 0.0,
            close_threshold: 0.0,
            attack: time_coef(NOISE_GATE_ATTACK_MS),
            release: time_coef(NOISE_GATE_RELEASE_MS),
            hold_samples: (NOISE_GATE_HOLD_MS * 0.001 * SAMPLE_RATE as f32).round() as u32,
            hold_remaining: 0,
            is_open: false,
            gain: if enabled { 0.0 } else { 1.0 },
        };
        gate.set_threshold_db(threshold_db);
        gate
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled != enabled {
            self.enabled = enabled;
            if !enabled {
                self.gain = 1.0;
                self.is_open = false;
                self.hold_remaining = 0;
            }
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_threshold_db(&mut self, threshold_db: f32) {
        let clamped = if threshold_db.is_finite() {
            threshold_db.clamp(NOISE_GATE_MIN_THRESHOLD_DB, NOISE_GATE_MAX_THRESHOLD_DB)
        } else {
            NOISE_GATE_DEFAULT_THRESHOLD_DB
        };
        self.threshold_db = clamped;
        self.open_threshold = db_to_gain(clamped);
        self.close_threshold = db_to_gain(clamped - NOISE_GATE_HYSTERESIS_DB);
    }

    pub fn threshold_db(&self) -> f32 {
        self.threshold_db
    }

    pub fn reset(&mut self) {
        self.is_open = false;
        self.hold_remaining = 0;
        self.gain = if self.enabled { 0.0 } else { 1.0 };
    }

    #[inline(always)]
    pub fn process_frame(&mut self, frame: &mut [f32; CHANNELS]) {
        if !self.enabled {
            return;
        }
        let level = frame[0].abs().max(frame[1].abs());
        if level >= self.open_threshold {
            self.is_open = true;
            self.hold_remaining = self.hold_samples;
        } else if self.is_open {
            if level >= self.close_threshold {
                self.hold_remaining = self.hold_samples;
            } else if self.hold_remaining > 0 {
                self.hold_remaining -= 1;
            } else {
                self.is_open = false;
            }
        }
        let target = if self.is_open { 1.0 } else { 0.0 };
        let coef = if target > self.gain { self.attack } else { self.release };
        self.gain = target + (self.gain - target) * coef;
        if self.gain < 1e-6 {
            self.gain = 0.0;
        }
        frame[0] *= self.gain;
        frame[1] *= self.gain;
    }

    pub fn process(&mut self, frames: &mut [[f32; CHANNELS]]) {
        if !self.enabled {
            return;
        }
        for frame in frames {
            self.process_frame(frame);
        }
    }
}

/// Supresor de ruido de fondo por IA en tiempo real (RNNoise vía `nnnoiseless`,
/// 100% Rust seguro, 48 kHz en bloques de 480 muestras / 10 ms).
/// Elimina ventiladores, estática y teclado incluso mientras el usuario habla.
pub struct AiDenoiser {
    enabled: bool,
    states: Option<[Box<DenoiseState<'static>>; CHANNELS]>,
    in_buf: [[f32; RNNOISE_FRAME_SIZE]; CHANNELS],
    out_buf: [[f32; RNNOISE_FRAME_SIZE]; CHANNELS],
    pos: usize,
}

impl Default for AiDenoiser {
    fn default() -> Self {
        Self::new(false)
    }
}

impl AiDenoiser {
    pub fn new(enabled: bool) -> Self {
        let states = enabled.then(|| [DenoiseState::new(), DenoiseState::new()]);
        Self {
            enabled,
            states,
            in_buf: [[0.0; RNNOISE_FRAME_SIZE]; CHANNELS],
            out_buf: [[0.0; RNNOISE_FRAME_SIZE]; CHANNELS],
            pos: 0,
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled != enabled {
            self.enabled = enabled;
            if enabled && self.states.is_none() {
                self.states = Some([DenoiseState::new(), DenoiseState::new()]);
            }
            self.pos = 0;
            self.in_buf = [[0.0; RNNOISE_FRAME_SIZE]; CHANNELS];
            self.out_buf = [[0.0; RNNOISE_FRAME_SIZE]; CHANNELS];
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn reset(&mut self) {
        self.pos = 0;
        self.in_buf = [[0.0; RNNOISE_FRAME_SIZE]; CHANNELS];
        self.out_buf = [[0.0; RNNOISE_FRAME_SIZE]; CHANNELS];
        if self.enabled {
            self.states = Some([DenoiseState::new(), DenoiseState::new()]);
        }
    }

    pub fn process(&mut self, frames: &mut [[f32; CHANNELS]]) {
        if !self.enabled {
            return;
        }
        let states = self
            .states
            .get_or_insert_with(|| [DenoiseState::new(), DenoiseState::new()]);
        for frame in frames {
            for ch in 0..CHANNELS {
                let sample = if frame[ch].is_finite() { frame[ch] } else { 0.0 };
                self.in_buf[ch][self.pos] = (sample * PCM16_SCALE).clamp(-PCM16_SCALE, 32_767.0);
                let out = self.out_buf[ch][self.pos] / PCM16_SCALE;
                frame[ch] = if out.is_finite() { out.clamp(-2.0, 2.0) } else { 0.0 };
            }
            self.pos += 1;
            if self.pos == RNNOISE_FRAME_SIZE {
                for ch in 0..CHANNELS {
                    states[ch].process_frame(&mut self.out_buf[ch], &self.in_buf[ch]);
                }
                self.pos = 0;
            }
        }
    }
}

/// Cadena de la voz: paso alto, supresión de ruido IA opcional (RNNoise),
/// noise gate opcional y compresor.
pub struct VoiceChain {
    high_pass: HighPass,
    ai_denoiser: AiDenoiser,
    noise_gate: NoiseGate,
    compressor: Compressor,
}

impl Default for VoiceChain {
    fn default() -> Self {
        Self {
            high_pass: HighPass::new(HIGH_PASS_HZ),
            ai_denoiser: AiDenoiser::default(),
            noise_gate: NoiseGate::default(),
            compressor: Compressor::new(),
        }
    }
}

impl VoiceChain {
    pub fn reset(&mut self) {
        self.high_pass.reset();
        self.ai_denoiser.reset();
        self.noise_gate.reset();
        self.compressor.reset();
    }

    pub fn set_ai_noise_suppression(&mut self, enabled: bool) {
        self.ai_denoiser.set_enabled(enabled);
    }

    #[allow(dead_code)]
    pub fn ai_noise_suppression_enabled(&self) -> bool {
        self.ai_denoiser.enabled()
    }

    pub fn set_noise_gate(&mut self, enabled: bool, threshold_db: f32) {
        self.noise_gate.set_threshold_db(threshold_db);
        self.noise_gate.set_enabled(enabled);
    }

    #[allow(dead_code)]
    pub fn noise_gate_enabled(&self) -> bool {
        self.noise_gate.enabled()
    }

    #[allow(dead_code)]
    pub fn noise_gate_threshold_db(&self) -> f32 {
        self.noise_gate.threshold_db()
    }

    pub fn process(&mut self, frames: &mut [[f32; CHANNELS]]) {
        for frame in frames.iter_mut() {
            self.high_pass.process(frame);
        }
        self.ai_denoiser.process(frames);
        for frame in frames.iter_mut() {
            self.noise_gate.process_frame(frame);
            self.compressor.process(frame);
        }
    }
}

/// Cuenta los recortes de la señal tal como llega del dispositivo.
#[derive(Clone, Copy, Default)]
pub struct ClipDetector {
    /// Muestras seguidas a 0 dBFS por canal.
    run: [u8; CHANNELS],
}

impl ClipDetector {
    pub fn reset(&mut self) {
        self.run = [0; CHANNELS];
    }

    /// Número de recortes nuevos (cada tramo aplanado cuenta una vez).
    pub fn scan(&mut self, frames: &[[f32; CHANNELS]]) -> u32 {
        let mut clips = 0;
        for frame in frames {
            for (run, x) in self.run.iter_mut().zip(frame) {
                if x.abs() >= CLIP_LEVEL {
                    *run = run.saturating_add(1);
                    clips += u32::from(*run == CLIP_RUN);
                } else {
                    *run = 0;
                }
            }
        }
        clips
    }
}

/// Limitador con anticipación, estéreo enlazado.
///
/// La ganancia necesaria de cada muestra (techo / pico) pasa por una
/// recuperación exponencial, un mínimo deslizante y una media móvil, ambos de
/// `LIMITER_LOOKAHEAD + 1` muestras, y se aplica a la señal retrasada
/// `LIMITER_LOOKAHEAD` muestras. Así la ganancia ya ha bajado del todo, en
/// rampa, cuando el pico sale: la salida nunca pasa del techo y no se recorta.
pub struct Limiter {
    delay: Box<[[f32; CHANNELS]]>,
    delay_pos: usize,
    /// Ganancia con recuperación lenta (baja al instante, sube en `LIMITER_RELEASE_MS`).
    envelope: f32,
    release: f32,
    /// Mínimo deslizante: (índice de muestra, ganancia), crecientes.
    window: VecDeque<(u64, f32)>,
    index: u64,
    average: Box<[f32]>,
    average_pos: usize,
}

const LIMITER_WINDOW: usize = LIMITER_LOOKAHEAD + 1;

impl Default for Limiter {
    fn default() -> Self {
        Self {
            delay: vec![[0.0; CHANNELS]; LIMITER_LOOKAHEAD].into_boxed_slice(),
            delay_pos: 0,
            envelope: 1.0,
            release: time_coef(LIMITER_RELEASE_MS),
            window: VecDeque::with_capacity(LIMITER_WINDOW + 1),
            index: 0,
            average: vec![1.0; LIMITER_WINDOW].into_boxed_slice(),
            average_pos: 0,
        }
    }
}

impl Limiter {
    pub fn reset(&mut self) {
        self.delay.fill([0.0; CHANNELS]);
        self.delay_pos = 0;
        self.envelope = 1.0;
        self.window.clear();
        self.index = 0;
        self.average.fill(1.0);
        self.average_pos = 0;
    }

    pub fn process(&mut self, frames: &mut [[f32; CHANNELS]]) {
        // La suma se rehace en cada bloque: no acumula errores de redondeo en
        // directos de horas.
        let mut sum: f64 = self.average.iter().map(|&g| f64::from(g)).sum();
        for frame in frames {
            let input = frame.map(|x| if x.is_finite() { x } else { 0.0 });
            let peak = input[0].abs().max(input[1].abs());
            let needed = if peak > LIMITER_CEILING { LIMITER_CEILING / peak } else { 1.0 };
            // Baja al instante y se recupera poco a poco (nunca por encima de `needed`).
            self.envelope = needed + (self.envelope - needed) * self.release;
            self.envelope = self.envelope.min(needed);

            while self.window.back().is_some_and(|&(_, g)| g >= self.envelope) {
                self.window.pop_back();
            }
            self.window.push_back((self.index, self.envelope));
            while self.window.front().is_some_and(|&(i, _)| i + LIMITER_WINDOW as u64 <= self.index) {
                self.window.pop_front();
            }
            let held = self.window.front().map_or(1.0, |&(_, g)| g);
            self.index += 1;

            sum += f64::from(held) - f64::from(self.average[self.average_pos]);
            self.average[self.average_pos] = held;
            self.average_pos = (self.average_pos + 1) % LIMITER_WINDOW;
            let gain = (sum / LIMITER_WINDOW as f64) as f32;

            let delayed = std::mem::replace(&mut self.delay[self.delay_pos], input);
            self.delay_pos = (self.delay_pos + 1) % LIMITER_LOOKAHEAD;
            *frame = delayed.map(|x| x * gain);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f32, amp: f32, frames: usize) -> Vec<[f32; 2]> {
        (0..frames)
            .map(|i| {
                let s = amp * (std::f32::consts::TAU * freq * i as f32 / SAMPLE_RATE as f32).sin();
                [s, s]
            })
            .collect()
    }

    fn peak(frames: &[[f32; 2]]) -> f32 {
        frames.iter().flatten().fold(0f32, |m, x| m.max(x.abs()))
    }

    fn rms(frames: &[[f32; 2]]) -> f32 {
        (frames.iter().map(|f| f[0] * f[0]).sum::<f32>() / frames.len() as f32).sqrt()
    }

    #[test]
    fn high_pass_removes_air_bursts_and_keeps_the_voice() {
        // 40 Hz (golpe de aire): al menos 10 dB menos. 1 kHz (voz): intacto.
        let mut hp = HighPass::new(HIGH_PASS_HZ);
        let mut low = sine(40.0, 0.5, SAMPLE_RATE as usize);
        low.iter_mut().for_each(|f| hp.process(f));
        assert!(rms(&low[24_000..]) < rms(&sine(40.0, 0.5, 24_000)) * 0.32, "40 Hz atenuado");
        let mut hp = HighPass::new(HIGH_PASS_HZ);
        let mut voice = sine(1000.0, 0.5, SAMPLE_RATE as usize);
        voice.iter_mut().for_each(|f| hp.process(f));
        let ratio = rms(&voice[24_000..]) / rms(&sine(1000.0, 0.5, 24_000));
        assert!((ratio - 1.0).abs() < 0.01, "1 kHz sin tocar: {ratio}");
    }

    #[test]
    fn compressor_tames_shouts_and_leaves_quiet_voice() {
        // Voz tranquila (−30 dBFS): sólo la compensación de +3 dB.
        let mut chain = VoiceChain::default();
        let mut quiet = sine(300.0, 0.0316, SAMPLE_RATE as usize);
        chain.process(&mut quiet);
        let gain = peak(&quiet[24_000..]) / 0.0316;
        assert!((gain - db_to_gain(COMP_MAKEUP_DB)).abs() < 0.02, "ganancia {gain}");
        // Un grito a 0 dBFS queda muy por debajo del techo del limitador.
        let mut chain = VoiceChain::default();
        let mut shout = sine(300.0, 1.0, SAMPLE_RATE as usize);
        chain.process(&mut shout);
        let out = peak(&shout[24_000..]);
        assert!(out < 0.4, "grito comprimido a {out}");
        // Tras un corte seco el filtro resuena unos milisegundos y se apaga;
        // nada de NaN ni de ruido residual en un silencio largo.
        let mut silence = vec![[0.0; 2]; SAMPLE_RATE as usize * 4];
        chain.process(&mut silence);
        assert!(silence.iter().flatten().all(|x| x.is_finite()));
        assert!(peak(&silence[SAMPLE_RATE as usize / 10..]) < 1e-4, "resto {}", peak(&silence[4800..]));
    }

    #[test]
    fn static_curve_is_continuous_across_the_knee() {
        let mut prev = Compressor::static_reduction(-40.0);
        for i in 1..=4000 {
            let db = -40.0 + i as f32 * 0.01;
            let r = Compressor::static_reduction(db);
            assert!(r >= prev && r - prev < 0.01, "salto en {db} dB: {prev} → {r}");
            prev = r;
        }
        assert_eq!(Compressor::static_reduction(-30.0), 0.0);
        assert!((Compressor::static_reduction(0.0) - 12.0).abs() < 1e-4);
    }

    #[test]
    fn limiter_never_exceeds_the_ceiling() {
        let mut limiter = Limiter::default();
        // Ráfagas de +12 dB sobre el techo, golpes de una sola muestra y silencio.
        let mut signal = sine(150.0, 4.0, 4800);
        signal.extend(sine(3000.0, 0.5, 48_000));
        signal.extend((0..4800).map(|i| if i % 997 == 0 { [8.0, -8.0] } else { [0.1, 0.1] }));
        signal.extend(vec![[0.0; 2]; 4800]);
        signal.extend(sine(60.0, 2.0, 9600));
        let input = signal.clone();
        for block in signal.chunks_mut(1024) {
            limiter.process(block);
        }
        assert!(peak(&signal) <= LIMITER_CEILING + 1e-5, "pico {}", peak(&signal));
        // Lo que no pasa del techo sale igual, retrasado `LIMITER_LOOKAHEAD`,
        // una vez recuperada la ganancia tras la ráfaga (unos 8 τ de 80 ms).
        let (start, end) = (4800 + 30_000, 4800 + 48_000 - LIMITER_LOOKAHEAD - 1);
        for i in start..end {
            let out = signal[i + LIMITER_LOOKAHEAD][0];
            assert!((out - input[i][0]).abs() < 1e-3, "muestra {i}: {out} ≠ {}", input[i][0]);
        }
    }

    #[test]
    fn limiter_is_transparent_below_the_ceiling_and_survives_nan() {
        let mut limiter = Limiter::default();
        let mut signal = sine(440.0, 0.8, 4096);
        let input = signal.clone();
        limiter.process(&mut signal);
        assert!(signal[..LIMITER_LOOKAHEAD].iter().all(|f| *f == [0.0, 0.0]));
        assert!(signal[LIMITER_LOOKAHEAD..].iter().zip(&input).all(|(o, i)| (o[0] - i[0]).abs() < 1e-6));
        let mut bad = vec![[f32::NAN, f32::INFINITY]; 512];
        limiter.process(&mut bad);
        let mut after = vec![[0.5, 0.5]; 2048];
        limiter.process(&mut after);
        assert!(bad.iter().chain(&after).flatten().all(|x| x.is_finite()));
    }

    #[test]
    fn clip_detector_counts_flat_tops_not_single_peaks() {
        let mut detector = ClipDetector::default();
        // Un pico aislado a 0 dBFS no es un recorte.
        assert_eq!(detector.scan(&[[1.0, 0.0], [0.5, 0.0], [1.0, 0.0]]), 0);
        // Dos tramos aplanados en el izquierdo y uno en el derecho.
        let mut frames = vec![[1.0, 0.2]; 10];
        frames.extend(vec![[0.2, -1.0]; 5]);
        frames.extend(vec![[-1.0, 0.2]; 4]);
        assert_eq!(detector.scan(&frames), 3);
        // Un recorte que cruza dos paquetes cuenta una vez.
        detector.reset();
        assert_eq!(detector.scan(&[[1.0, 0.0]; 2]) + detector.scan(&[[1.0, 0.0]; 2]), 1);
    }

    #[test]
    fn noise_gate_attenuates_background_noise_and_passes_clean_voice() {
        let mut gate = NoiseGate::new(true, -36.0);
        // 1. Ruido de fondo a −50 dBFS (muy por debajo de −36 dB): debe atenuarse a silencio.
        let noise_amp = db_to_gain(-50.0);
        let mut noise = sine(200.0, noise_amp, SAMPLE_RATE as usize / 2);
        gate.process(&mut noise);
        assert!(
            rms(&noise) < noise_amp * 0.01,
            "ruido bajo umbral debería silenciarse, rms={}",
            rms(&noise)
        );

        // 2. Voz limpia a −18 dBFS (por encima de −36 dB): debe pasar intacta tras el ataque suave.
        let voice_amp = db_to_gain(-18.0);
        let ref_voice = sine(440.0, voice_amp, SAMPLE_RATE as usize / 2);
        let mut voice = ref_voice.clone();
        gate.process(&mut voice);
        let steady_ratio = rms(&voice[SAMPLE_RATE as usize / 4..]) / rms(&ref_voice[SAMPLE_RATE as usize / 4..]);
        assert!(
            (steady_ratio - 1.0).abs() < 0.01,
            "voz sobre umbral debe pasar limpia, ratio={steady_ratio}"
        );

        // 3. Vuelve el ruido de fondo: tras hold (80 ms) + release (120 ms), vuelve a cerrar.
        let mut tail = sine(200.0, noise_amp, SAMPLE_RATE as usize);
        gate.process(&mut tail);
        assert!(
            rms(&tail[SAMPLE_RATE as usize * 3 / 4..]) < noise_amp * 0.05,
            "gate debe volver a atenuar ruido tras soltar voz, rms={}",
            rms(&tail[SAMPLE_RATE as usize * 3 / 4..])
        );
    }

    #[test]
    fn voice_chain_noise_gate_keeps_background_quiet_and_voice_clean() {
        let mut chain = VoiceChain::default();
        chain.set_noise_gate(true, -35.0);
        let mut noise = sine(250.0, db_to_gain(-55.0), SAMPLE_RATE as usize);
        chain.process(&mut noise);
        assert!(
            peak(&noise[SAMPLE_RATE as usize * 3 / 4..]) < 1e-4,
            "ruido en VoiceChain con gate: {}",
            peak(&noise[SAMPLE_RATE as usize * 3 / 4..])
        );

        let mut voice = sine(400.0, db_to_gain(-20.0), SAMPLE_RATE as usize / 2);
        chain.process(&mut voice);
        assert!(rms(&voice[SAMPLE_RATE as usize / 4..]) > db_to_gain(-20.0) * 0.5);
    }

    #[test]
    fn ai_denoiser_processes_48khz_blocks_and_attenuates_stationary_noise() {
        let mut denoiser = AiDenoiser::new(true);
        // Ruido blanco estacionario pseudoaleatorio (LCG determinista) a −36 dBFS
        // (suelo típico de ventilador / estática de micrófono).
        let mut state: u32 = 0x1234_5678;
        let noise_amp = db_to_gain(-36.0);
        let original: Vec<[f32; 2]> = (0..SAMPLE_RATE as usize)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let u = ((state >> 8) as f32 / (1u32 << 24) as f32) * 2.0 - 1.0;
                let s = u * noise_amp;
                [s, s]
            })
            .collect();
        let mut processed = original.clone();
        // Bloques de tamaño arbitrario (no múltiplos de 480) para verificar buffering.
        for chunk in processed.chunks_mut(313) {
            denoiser.process(chunk);
        }
        assert!(
            processed.iter().flatten().all(|x| x.is_finite()),
            "AI denoiser must never emit NaN/Inf"
        );
        // Tras 500 ms de convergencia de RNNoise, el ruido estacionario queda claramente atenuado.
        let in_rms = rms(&original[SAMPLE_RATE as usize / 2..]);
        let out_rms = rms(&processed[SAMPLE_RATE as usize / 2..]);
        assert!(
            out_rms < in_rms * 0.65,
            "RNNoise debería atenuar ruido estacionario (in_rms={in_rms:.5}, out_rms={out_rms:.5})"
        );

        // También sobrevive a NaN/Inf en la entrada sin propagar valores no finitos.
        let mut bad = vec![[f32::NAN, f32::INFINITY]; RNNOISE_FRAME_SIZE * 2];
        denoiser.process(&mut bad);
        assert!(bad.iter().flatten().all(|x| x.is_finite()));
    }
}
