// SPDX-License-Identifier: GPL-3.0-only
//! Paso UI-3 (Paridad visual Midulive): Interfaz GPUI nativa en Windows con
//! `AppAssets` (iconos SVG Lucide + logos), tema oscuro/morado, sliders de volumen
//! con lectura en dB, vúmetros degradados estilo `meters.rs`, selector de calidad
//! y motor real de captura/grabación H.264/AAC zero-copy.
//!
//! 100% Rust seguro (`#![forbid(unsafe_code)]`). Modo por defecto en Windows (`cargo run`).

use crate::config::Config;
use crate::engine::flv::{self, StreamInfo};
use crate::engine::output::{Headers, OutputWorkers};
use crate::engine::recorder::Recorder;
use crate::engine::voice::{ClipDetector, LIMITER_LOOKAHEAD, Limiter, VoiceChain};
use crate::i18n::{self, tr};
use crate::ui_windows::MIN_START_FREE_BYTES;
use arrayvec::ArrayVec;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _, Theme,
    ThemeMode, TitleBar, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use ::platform::windows::aac::{AUDIO_SAMPLE_RATE, WindowsAacEncoder};
use ::platform::windows::audio_capture::WasapiCapture;
use ::platform::windows::capture::{CaptureScaleMode, CaptureTransform, DesktopCapture};
use ::platform::windows::devices::{
    AudioDeviceInfo, AudioFlow, DisplayInfo, enumerate_audio_devices, enumerate_displays,
    free_space_bytes,
};
use ::platform::windows::gpu::GpuDevice;
use ::platform::windows::h264_encoder::{EncodedFrame, H264EncoderConfig, WindowsH264Encoder};
use ::platform::windows::mixer::{self, MixerConfig, MixerPeaks, WindowsAudioMixer};
use ::platform::windows::preview::PreviewFrameSlot;
use smallvec::smallvec;
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PREVIEW_WIDTH: u32 = 1920;
const PREVIEW_HEIGHT: u32 = 1080;
const PREVIEW_POLL_INTERVAL: Duration = Duration::from_millis(33);
const UI_POLL_INTERVAL: Duration = Duration::from_millis(33);
const IDLE_CAPTURE_PERIOD: Duration = Duration::from_millis(33);
const CAPTURE_RECOVERY_BACKOFF: Duration = Duration::from_millis(500);
const DEFAULT_AUDIO_KBPS: u32 = 160;
const TOP_HEIGHT: f32 = 40.;
const DOCK_HEIGHT: f32 = 268.;
const STATUS_HEIGHT: f32 = 28.;

/// Iconos propios (SVG estilo Lucide) que complementan el set incluido en gpui-kit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum AppIcon {
    Monitor,
    Window,
    Camera,
    Image,
    Type,
    Lock,
    Unlock,
    Volume,
    VolumeOff,
    MicOff,
    Radio,
    Record,
    Pencil,
    Layers,
    Timer,
    Play,
    Pause,
    RotateCcw,
    Film,
    MessageSquare,
    MessagesSquare,
    Send,
    LogIn,
    Wrench,
    BadgeCheck,
    MonitorUp,
    Blend,
    Smartphone,
    Megaphone,
    Gift,
    Users,
    Flame,
    Sparkles,
    Star,
}

impl AppIcon {
    pub fn path(self) -> &'static str {
        match self {
            AppIcon::Monitor => "midulive/monitor.svg",
            AppIcon::Window => "midulive/window.svg",
            AppIcon::Camera => "midulive/camera.svg",
            AppIcon::Image => "midulive/image.svg",
            AppIcon::Type => "midulive/type.svg",
            AppIcon::Lock => "midulive/lock.svg",
            AppIcon::Unlock => "midulive/unlock.svg",
            AppIcon::Volume => "midulive/volume.svg",
            AppIcon::VolumeOff => "midulive/volume-off.svg",
            AppIcon::MicOff => "midulive/mic-off.svg",
            AppIcon::Radio => "midulive/radio.svg",
            AppIcon::Record => "midulive/record.svg",
            AppIcon::Pencil => "midulive/pencil.svg",
            AppIcon::Layers => "midulive/layers.svg",
            AppIcon::Timer => "midulive/timer.svg",
            AppIcon::Play => "midulive/play.svg",
            AppIcon::Pause => "midulive/pause.svg",
            AppIcon::RotateCcw => "midulive/rotate-ccw.svg",
            AppIcon::Film => "midulive/film.svg",
            AppIcon::MessageSquare => "midulive/message-square.svg",
            AppIcon::MessagesSquare => "midulive/messages-square.svg",
            AppIcon::Send => "midulive/send.svg",
            AppIcon::LogIn => "midulive/log-in.svg",
            AppIcon::Wrench => "midulive/wrench.svg",
            AppIcon::BadgeCheck => "midulive/badge-check.svg",
            AppIcon::MonitorUp => "midulive/monitor-up.svg",
            AppIcon::Blend => "midulive/blend.svg",
            AppIcon::Smartphone => "midulive/smartphone.svg",
            AppIcon::Megaphone => "midulive/megaphone.svg",
            AppIcon::Gift => "midulive/gift.svg",
            AppIcon::Users => "midulive/users.svg",
            AppIcon::Flame => "midulive/flame.svg",
            AppIcon::Sparkles => "midulive/sparkles.svg",
            AppIcon::Star => "midulive/star.svg",
        }
    }

    pub fn icon(self) -> Icon {
        Icon::default().path(self.path())
    }
}

macro_rules! embedded_icons {
    ($($name:literal),* $(,)?) => {
        &[$((concat!("midulive/", $name, ".svg"),
            include_bytes!(concat!("../resources/icons/", $name, ".svg")) as &[u8])),*]
    };
}

const ICONS: &[(&str, &[u8])] = embedded_icons![
    "monitor", "window", "camera", "image", "type", "lock", "unlock", "volume", "volume-off",
    "mic-off", "radio", "record", "pencil", "layers", "timer", "play", "pause", "rotate-ccw",
    "film", "message-square", "messages-square", "send", "log-in", "wrench", "badge-check",
    "monitor-up", "blend", "smartphone", "megaphone", "gift", "users", "flame", "sparkles",
    "star", "twitch",
];

const PLATFORM_LOGOS: &[(&str, &[u8])] = &[
    ("midulive/platforms/youtube.svg", include_bytes!("../resources/platforms/youtube.svg")),
    ("midulive/platforms/twitch.svg", include_bytes!("../resources/platforms/twitch.svg")),
    ("midulive/platforms/kick.svg", include_bytes!("../resources/platforms/kick.svg")),
    ("midulive/platforms/instagram.svg", include_bytes!("../resources/platforms/instagram.svg")),
    ("midulive/platforms/tiktok.svg", include_bytes!("../resources/platforms/tiktok.svg")),
    ("midulive/platforms/x.svg", include_bytes!("../resources/platforms/x.svg")),
    ("midulive/platforms/facebook.svg", include_bytes!("../resources/platforms/facebook.svg")),
];

/// Recursos de `gpui-kit` más los iconos SVG Lucide y logos de plataformas incrustados.
pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some((_, bytes)) = ICONS
            .iter()
            .chain(PLATFORM_LOGOS)
            .find(|(name, _)| *name == path)
        {
            return Ok(Some(Cow::Borrowed(*bytes)));
        }
        gpui_kit::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        gpui_kit::assets::Assets.list(path)
    }
}

/// Paleta exacta de Midulive (`src/ui/mod.rs`).
pub mod palette {
    use gpui_kit::{Hsla, rgb};

    pub fn live() -> Hsla {
        rgb(0xFF3B4E).into()
    }
    pub fn ok() -> Hsla {
        rgb(0x34D399).into()
    }
    pub fn warn() -> Hsla {
        rgb(0xFBBF24).into()
    }
    pub fn panel() -> Hsla {
        rgb(0x15171C).into()
    }
    pub fn row_hover() -> Hsla {
        rgb(0x1F232B).into()
    }
    pub fn row_selected() -> Hsla {
        rgb(0x2A2550).into()
    }
    pub fn stage() -> Hsla {
        rgb(0x08090B).into()
    }
    pub fn accent() -> Hsla {
        rgb(0x7C6CFF).into()
    }
}

/// Cifras de ancho fijo (OpenType `tnum`) para evitar saltos en contadores.
pub fn tabular_figures() -> FontFeatures {
    FontFeatures(Arc::new(vec![("tnum".into(), 1)]))
}

/// Texto que reserva al menos el ancho de `template` para estabilizar la barra de estado.
fn steady(text: impl Into<SharedString>, template: &'static str) -> Div {
    div()
        .flex()
        .flex_col()
        .whitespace_nowrap()
        .child(div().h_0().overflow_hidden().child(template))
        .child(text.into())
}

// =====================================================================
// Vúmetros degradados (idénticos a `src/ui/meters.rs`)
// =====================================================================

pub const FLOOR_DB: f32 = -60.;
const RELEASE_DB_PER_SEC: f32 = 22.;
const SMOOTH_SECS: f32 = 0.03;
const SNAP_DB: f32 = 0.05;

pub fn to_db(peak: f32) -> f32 {
    if !peak.is_finite() || peak <= 0.0 {
        return FLOOR_DB;
    }
    (20. * peak.max(1e-6).log10()).max(FLOOR_DB)
}

pub fn hold_db(held: f32, peak_db: f32, dt: f32) -> f32 {
    if peak_db >= held {
        peak_db
    } else {
        (held - RELEASE_DB_PER_SEC * dt).max(peak_db)
    }
}

pub fn follow_db(shown: f32, held: f32, dt: f32) -> f32 {
    let k = 1. - (-dt / SMOOTH_SECS).exp();
    let db = shown + (held - shown) * k;
    if db - FLOOR_DB < SNAP_DB { FLOOR_DB } else { db }
}

pub fn meter_fraction(db: f32) -> f32 {
    ((db - FLOOR_DB) / -FLOOR_DB).clamp(0., 1.)
}

fn meter_color_stops() -> [(f32, Hsla); 5] {
    [
        (FLOOR_DB, palette::ok()),
        (-18., palette::ok()),
        (-9., palette::warn()),
        (-3., palette::live()),
        (0., palette::live()),
    ]
}

fn mix_hsla(a: Hsla, b: Hsla, t: f32) -> Hsla {
    let (a, b) = (a.to_rgb(), b.to_rgb());
    let l = |x: f32, y: f32| x + (y - x) * t;
    Rgba {
        r: l(a.r, b.r),
        g: l(a.g, b.g),
        b: l(a.b, b.b),
        a: l(a.a, b.a),
    }
    .into()
}

pub fn meter_segments(db: f32) -> ArrayVec<(f32, Hsla, Hsla), 4> {
    let stops = meter_color_stops();
    let mut out = ArrayVec::new();
    for pair in stops.windows(2) {
        let ((a, from), (b, to)) = (pair[0], pair[1]);
        if db <= a {
            break;
        }
        let end = db.min(b);
        let to = if end < b {
            mix_hsla(from, to, (end - a) / (b - a))
        } else {
            to
        };
        out.push((meter_fraction(end) - meter_fraction(a), from, to));
    }
    out
}

fn meter_segment_fill(from: Hsla, to: Hsla) -> Background {
    if from == to {
        from.into()
    } else {
        linear_gradient(90., linear_color_stop(from, 0.), linear_color_stop(to, 1.))
    }
}

pub fn format_gain_db(gain: f32) -> String {
    if !gain.is_finite() || gain <= 0.001 {
        "-∞ dB".to_string()
    } else {
        format!("{:+.1} dB", 20.0 * gain.log10())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CanvasPreviewMode {
    Horizontal,
    Vertical,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QualityPreset {
    P1080_60,
    P1080_30,
    P720_60,
    P720_30,
}

#[allow(dead_code)]
impl QualityPreset {
    pub const ALL: [Self; 4] = [Self::P1080_60, Self::P1080_30, Self::P720_60, Self::P720_30];

    pub const fn width(self) -> u32 {
        match self {
            Self::P1080_60 | Self::P1080_30 => 1920,
            Self::P720_60 | Self::P720_30 => 1280,
        }
    }

    pub const fn height(self) -> u32 {
        match self {
            Self::P1080_60 | Self::P1080_30 => 1080,
            Self::P720_60 | Self::P720_30 => 720,
        }
    }

    pub const fn fps(self) -> u32 {
        match self {
            Self::P1080_60 | Self::P720_60 => 60,
            Self::P1080_30 | Self::P720_30 => 30,
        }
    }

    pub const fn video_bitrate_kbps(self) -> u32 {
        match self {
            Self::P1080_60 => 8000,
            Self::P1080_30 => 6000,
            Self::P720_60 => 5000,
            Self::P720_30 => 4000,
        }
    }

    pub const fn video_bitrate_bps(self) -> u32 {
        self.video_bitrate_kbps() * 1000
    }

    pub const fn audio_bitrate_kbps(self) -> u32 {
        DEFAULT_AUDIO_KBPS
    }

    pub fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|&q| q == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::P1080_60 => "1080p · 60 fps · 8000 kbps",
            Self::P1080_30 => "1080p · 30 fps · 6000 kbps",
            Self::P720_60 => "720p · 60 fps · 5000 kbps",
            Self::P720_30 => "720p · 30 fps · 4000 kbps",
        }
    }

    pub const fn short_name(self) -> &'static str {
        match self {
            Self::P1080_60 => "1080p60",
            Self::P1080_30 => "1080p30",
            Self::P720_60 => "720p60",
            Self::P720_30 => "720p30",
        }
    }

    pub const fn short_tag(self) -> &'static str {
        match self {
            Self::P1080_60 => "1080p60 · 16:9",
            Self::P1080_30 => "1080p30 · 16:9",
            Self::P720_60 => "720p60 · 16:9",
            Self::P720_30 => "720p30 · 16:9",
        }
    }

    pub const fn summary(self) -> &'static str {
        match self {
            Self::P1080_60 => "H.264 HW · 8000 kbps · AAC 160 kbps",
            Self::P1080_30 => "H.264 HW · 6000 kbps · AAC 160 kbps",
            Self::P720_60 => "H.264 HW · 5000 kbps · AAC 160 kbps",
            Self::P720_30 => "H.264 HW · 4000 kbps · AAC 160 kbps",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordingPhase {
    Idle,
    Recording,
    Stopping,
}

#[derive(Clone, Debug)]
pub struct GpuiRecorderState {
    pub gpu_name: String,
    pub displays: Vec<DisplayInfo>,
    pub selected_display: usize,
    pub system_devices: Vec<AudioDeviceInfo>,
    pub mic_devices: Vec<AudioDeviceInfo>,
    pub selected_system_device_id: Option<String>,
    pub selected_mic_device_id: Option<String>,
    pub quality: QualityPreset,
    pub capture_transform: CaptureTransform,
    pub phase: RecordingPhase,
    pub system_audio_enabled: bool,
    pub mic_enabled: bool,
    pub system_gain: f32,
    pub mic_gain: f32,
    pub mic_clipping: bool,
    pub voice_processing: bool,
    pub output_dir: String,
    pub free_space_bytes: Option<u64>,
    pub peaks: MixerPeaks,
    pub elapsed_secs: u64,
    pub bytes_written: u64,
    pub fps: f32,
    pub last_mp4_path: Option<PathBuf>,
    pub last_error: Option<String>,
}

impl GpuiRecorderState {
    pub fn new(
        gpu_name: String,
        displays: Vec<DisplayInfo>,
        output_dir: String,
        free_space_bytes: Option<u64>,
        system_audio_enabled: bool,
        mic_enabled: bool,
    ) -> Self {
        let selected_display = displays
            .iter()
            .position(|d| d.attached_to_desktop && d.primary)
            .or_else(|| displays.iter().position(|d| d.attached_to_desktop))
            .unwrap_or(0);

        Self {
            gpu_name,
            displays,
            selected_display,
            system_devices: Vec::new(),
            mic_devices: Vec::new(),
            selected_system_device_id: None,
            selected_mic_device_id: None,
            quality: QualityPreset::P1080_60,
            capture_transform: CaptureTransform::default(),
            phase: RecordingPhase::Idle,
            system_audio_enabled,
            mic_enabled,
            system_gain: 1.0,
            mic_gain: 1.0,
            mic_clipping: false,
            voice_processing: true,
            output_dir,
            free_space_bytes,
            peaks: MixerPeaks::default(),
            elapsed_secs: 0,
            bytes_written: 0,
            fps: 0.0,
            last_mp4_path: None,
            last_error: None,
        }
    }

    pub fn selected_system_device_label(&self) -> String {
        if let Some(id) = self.selected_system_device_id.as_deref()
            && let Some(dev) = self.system_devices.iter().find(|d| d.id == id)
        {
            return dev.name.clone();
        }
        self.system_devices
            .iter()
            .find(|d| d.is_default)
            .map(|d| format!("{} ({})", tr("Predeterminado", "Default"), d.name))
            .unwrap_or_else(|| tr("Predeterminado del sistema", "System default").to_string())
    }

    pub fn selected_mic_device_label(&self) -> String {
        if let Some(id) = self.selected_mic_device_id.as_deref()
            && let Some(dev) = self.mic_devices.iter().find(|d| d.id == id)
        {
            return dev.name.clone();
        }
        self.mic_devices
            .iter()
            .find(|d| d.is_default)
            .map(|d| format!("{} ({})", tr("Predeterminado", "Default"), d.name))
            .unwrap_or_else(|| tr("Predeterminado del sistema", "System default").to_string())
    }

    pub fn set_output_dir(&mut self, dir: String, free_space_bytes: Option<u64>) -> bool {
        let trimmed = dir.trim();
        if trimmed.is_empty() || !self.can_change_capture_settings() {
            return false;
        }
        self.output_dir = trimmed.to_string();
        self.free_space_bytes = free_space_bytes;
        self.last_error = None;
        true
    }

    pub fn can_change_capture_settings(&self) -> bool {
        self.phase == RecordingPhase::Idle
    }

    pub fn selected_display_index(&self) -> u32 {
        self.displays
            .get(self.selected_display)
            .map(|d| d.index)
            .unwrap_or(0)
    }

    pub fn selected_display_label(&self) -> String {
        self.displays
            .get(self.selected_display)
            .map(|d| format!("{} ({}×{})", d.name, d.width, d.height))
            .unwrap_or_else(|| "Monitor 1".to_string())
    }

    #[allow(dead_code)]
    pub fn cycle_quality(&mut self) -> Option<QualityPreset> {
        if !self.can_change_capture_settings() {
            return None;
        }
        self.quality = self.quality.next();
        self.last_error = None;
        Some(self.quality)
    }

    pub fn set_quality(&mut self, preset: QualityPreset) -> Option<QualityPreset> {
        if !self.can_change_capture_settings() || self.quality == preset {
            return None;
        }
        self.quality = preset;
        self.last_error = None;
        Some(self.quality)
    }

    pub fn cycle_display(&mut self) -> Option<u32> {
        if !self.can_change_capture_settings() || self.displays.len() <= 1 {
            return None;
        }
        self.selected_display = (self.selected_display + 1) % self.displays.len();
        self.last_error = None;
        Some(self.selected_display_index())
    }

    pub fn set_system_audio_enabled(&mut self, enabled: bool) {
        self.system_audio_enabled = enabled;
    }

    pub fn set_mic_enabled(&mut self, enabled: bool) {
        self.mic_enabled = enabled;
    }

    pub fn set_system_gain(&mut self, gain: f32) {
        self.system_gain = if gain.is_finite() {
            gain.clamp(0.0, 1.5)
        } else {
            1.0
        };
    }

    pub fn set_mic_gain(&mut self, gain: f32) {
        self.mic_gain = if gain.is_finite() {
            gain.clamp(0.0, 1.5)
        } else {
            1.0
        };
    }

    pub fn set_capture_scale_mode(&mut self, mode: CaptureScaleMode) {
        self.capture_transform.mode = mode;
    }

    pub fn set_capture_scale(&mut self, scale: f32) {
        self.capture_transform.scale = scale;
        self.capture_transform = self.capture_transform.sanitized();
    }

    pub fn set_capture_offset_x(&mut self, offset_x: f32) {
        self.capture_transform.offset_x = offset_x;
        self.capture_transform = self.capture_transform.sanitized();
    }

    pub fn set_capture_offset_y(&mut self, offset_y: f32) {
        self.capture_transform.offset_y = offset_y;
        self.capture_transform = self.capture_transform.sanitized();
    }

    pub fn reset_capture_transform(&mut self) {
        self.capture_transform = CaptureTransform::default();
    }

    pub fn begin_recording(&mut self) -> Result<(), String> {
        if self.phase != RecordingPhase::Idle {
            return Err(tr(
                "Ya hay una grabación en curso o deteniéndose",
                "A recording is already active or stopping",
            )
            .to_string());
        }
        if self.output_dir.trim().is_empty() {
            return Err(tr(
                "Selecciona una carpeta de salida válida",
                "Select a valid output folder",
            )
            .to_string());
        }
        if let Some(free) = self.free_space_bytes
            && free < MIN_START_FREE_BYTES
        {
            let gb = free as f64 / (1024.0 * 1024.0 * 1024.0);
            return Err(trf!(
                "Espacio insuficiente en disco ({gb:.1} GB libres; mínimo 2.0 GB)",
                "Insufficient disk space ({gb:.1} GB free; minimum 2.0 GB)"
            ));
        }
        self.phase = RecordingPhase::Recording;
        self.elapsed_secs = 0;
        self.bytes_written = 0;
        self.fps = 0.0;
        self.peaks = MixerPeaks::default();
        self.last_error = None;
        Ok(())
    }

    pub fn begin_stopping(&mut self) -> Result<(), String> {
        if self.phase != RecordingPhase::Recording {
            return Err(tr(
                "No hay ninguna grabación activa para detener",
                "No active recording to stop",
            )
            .to_string());
        }
        self.phase = RecordingPhase::Stopping;
        Ok(())
    }

    pub fn finish_recording(&mut self, mp4_path: PathBuf, free_space_bytes: Option<u64>) {
        self.phase = RecordingPhase::Idle;
        self.peaks = MixerPeaks::default();
        self.fps = 0.0;
        self.free_space_bytes = free_space_bytes;
        self.last_mp4_path = Some(mp4_path);
        self.last_error = None;
    }

    pub fn fail_to_idle(&mut self, err: String) {
        self.phase = RecordingPhase::Idle;
        self.peaks = MixerPeaks::default();
        self.fps = 0.0;
        self.last_error = Some(err);
    }
}

pub fn format_duration_hms(total_secs: u64) -> String {
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    format!("{hours:02}:{mins:02}:{secs:02}")
}

pub fn format_megabytes(bytes: u64) -> String {
    let mb = bytes as f64 / (1024.0 * 1024.0);
    format!("{mb:.1} MB")
}

#[allow(dead_code)]
pub fn peak_ratio(peak: f32) -> f32 {
    if peak.is_finite() {
        peak.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Calcula los 6 picos de vúmetro (`[mic L, mic R, sys L, sys R, master L, master R]`)
/// respetando el estado de silencio y los sliders de ganancia tanto en reposo como al grabar.
pub fn compute_meter_peaks(state: &GpuiRecorderState) -> [f32; 6] {
    let mic_scale = if state.mic_enabled { state.mic_gain } else { 0.0 };
    let sys_scale = if state.system_audio_enabled { state.system_gain } else { 0.0 };
    [
        state.peaks.mic[0] * mic_scale,
        state.peaks.mic[1] * mic_scale,
        state.peaks.system[0] * sys_scale,
        state.peaks.system[1] * sys_scale,
        state.peaks.master[0],
        state.peaks.master[1],
    ]
}

#[derive(Clone, Debug)]
struct EngineSnapshot {
    revision: u64,
    state: GpuiRecorderState,
}

enum EngineCommand {
    SelectDisplay(u32),
    SetQuality(QualityPreset),
    SetCaptureTransform(CaptureTransform),
    SetOutputDir(String),
    SelectSystemDevice(Option<String>),
    SelectMicDevice(Option<String>),
    RefreshAudioDevices,
    SetSystemAudioEnabled(bool),
    SetMicEnabled(bool),
    SetSystemGain(f32),
    SetMicGain(f32),
    SetVoiceProcessing(bool),
    StartRecording,
    StopRecording,
    Shutdown,
}

struct PreviewBgraFrame {
    seq: u64,
    width: u32,
    height: u32,
    bytes: Vec<u8>,
}

/// Captura y monitoreo WASAPI siempre activos (sistema + micrófono) para que los vúmetros
/// reaccionen en tiempo real desde que se abre la app y sin cortes al iniciar/detener grabación.
struct AudioMonitor {
    wasapi_sys: Option<WasapiCapture>,
    wasapi_mic: Option<WasapiCapture>,
    mixer: WindowsAudioMixer,
    voice_chain: VoiceChain,
    voice_processing: bool,
    clip_detector: ClipDetector,
    clip_warned: bool,
    sys_f32: Vec<[f32; 2]>,
    mic_f32: Vec<[f32; 2]>,
    mix_f32: Vec<[f32; 2]>,
}

impl AudioMonitor {
    fn open(
        system_devices: &[AudioDeviceInfo],
        selected_sys_id: Option<&str>,
        selected_mic_id: Option<&str>,
        system_enabled: bool,
        mic_enabled: bool,
        system_gain: f32,
        mic_gain: f32,
        voice_processing: bool,
    ) -> Self {
        let wasapi_sys = open_system_loopback_selected(system_devices, selected_sys_id);
        let wasapi_mic = open_mic_selected(selected_mic_id);
        let mixer = WindowsAudioMixer::new(MixerConfig {
            system_gain,
            mic_gain,
            system_muted: !system_enabled,
            mic_muted: !mic_enabled,
            ..MixerConfig::default()
        });
        Self {
            wasapi_sys,
            wasapi_mic,
            mixer,
            voice_chain: VoiceChain::default(),
            voice_processing,
            clip_detector: ClipDetector::default(),
            clip_warned: false,
            sys_f32: Vec::with_capacity(4096),
            mic_f32: Vec::with_capacity(4096),
            mix_f32: Vec::with_capacity(4096),
        }
    }

    fn has_any_source(&self) -> bool {
        self.wasapi_sys.is_some() || self.wasapi_mic.is_some()
    }

    fn reopen_system(&mut self, system_devices: &[AudioDeviceInfo], device_id: Option<&str>) {
        self.wasapi_sys = None;
        self.wasapi_sys = open_system_loopback_selected(system_devices, device_id);
    }

    fn reopen_mic(&mut self, device_id: Option<&str>) {
        self.wasapi_mic = None;
        self.wasapi_mic = open_mic_selected(device_id);
        self.clip_warned = false;
    }

    fn pump_inputs(&mut self, state: &mut GpuiRecorderState) {
        if let Some(sys) = self.wasapi_sys.as_mut() {
            self.sys_f32.clear();
            match sys.drain_f32_into(&mut self.sys_f32) {
                Ok(_) => self.mixer.push_system(&self.sys_f32),
                Err(err) => {
                    log::warn!("WASAPI loopback capture error ({err}); disabling loopback");
                    self.wasapi_sys = None;
                }
            }
        }
        let mut mic_clipped = false;
        if let Some(mic) = self.wasapi_mic.as_mut() {
            self.mic_f32.clear();
            match mic.drain_f32_into(&mut self.mic_f32) {
                Ok(_) => {
                    if !self.mic_f32.is_empty() {
                        let clipped = self.clip_detector.scan(&self.mic_f32) > 0;
                        mic_clipped = clipped;
                        if clipped && !self.clip_warned {
                            log::warn!("Microphone input clipping detected");
                            self.clip_warned = true;
                        }
                        if self.voice_processing {
                            self.voice_chain.process(&mut self.mic_f32);
                        }
                        self.mixer.push_mic(&self.mic_f32);
                    }
                }
                Err(err) => {
                    log::warn!("WASAPI microphone capture error ({err}); disabling mic");
                    self.wasapi_mic = None;
                }
            }
        }
        state.mic_clipping = mic_clipped;
    }

    fn drain_idle_peaks(&mut self, state: &mut GpuiRecorderState) {
        self.mix_f32.clear();
        self.mixer.mix_available_f32(None, &mut self.mix_f32);
        state.peaks = self.mixer.take_peaks();
    }

    fn flush_for_recording(
        &mut self,
        system_devices: &[AudioDeviceInfo],
        selected_sys_id: Option<&str>,
        selected_mic_id: Option<&str>,
    ) {
        if self.wasapi_sys.is_none() {
            self.reopen_system(system_devices, selected_sys_id);
        }
        if self.wasapi_mic.is_none() {
            self.reopen_mic(selected_mic_id);
        }
        if let Some(sys) = self.wasapi_sys.as_mut() {
            self.sys_f32.clear();
            let _ = sys.drain_f32_into(&mut self.sys_f32);
        }
        if let Some(mic) = self.wasapi_mic.as_mut() {
            self.mic_f32.clear();
            let _ = mic.drain_f32_into(&mut self.mic_f32);
        }
        self.mix_f32.clear();
        self.mixer.mix_available_f32(None, &mut self.mix_f32);
        let _ = self.mixer.take_peaks();
        self.voice_chain = VoiceChain::default();
        self.clip_detector = ClipDetector::default();
        self.clip_warned = false;
    }
}

struct ActiveRecording {
    preset: QualityPreset,
    encoder: WindowsH264Encoder,
    aac_encoder: Option<WindowsAacEncoder>,
    limiter: Limiter,
    workers: OutputWorkers,
    recorder: Option<Recorder>,
    mp4_path: PathBuf,
    recorder_error: Arc<parking_lot::Mutex<Option<String>>>,
    recorder_bytes: Arc<AtomicU64>,
    started: Instant,
    frame_idx: u32,
    encoded_video_frames: u32,
    encoded_audio_packets: u32,
    emitted_audio_frames: usize,
    limiter_discarded: usize,
    pcm_buf: Vec<i16>,
}

struct EngineRuntime {
    cmd_tx: Sender<EngineCommand>,
    snapshot: Arc<Mutex<EngineSnapshot>>,
    preview_frame: Arc<Mutex<Option<PreviewBgraFrame>>>,
    preview_stop: Arc<AtomicBool>,
    engine_thread: Option<std::thread::JoinHandle<()>>,
    preview_thread: Option<std::thread::JoinHandle<()>>,
}

impl EngineRuntime {
    fn start(
        output_dir: String,
        system_audio_enabled: bool,
        mic_enabled: bool,
        system_gain: f32,
        mic_gain: f32,
        voice_processing: bool,
        initial_mic_device: Option<String>,
    ) -> Result<(Self, GpuiRecorderState), String> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<EngineCommand>();
        let (init_tx, init_rx) =
            mpsc::sync_channel::<Result<(GpuiRecorderState, PreviewFrameSlot), String>>(1);

        let initial_state = GpuiRecorderState::new(
            "Direct3D 11 GPU".to_string(),
            Vec::new(),
            output_dir.clone(),
            free_space_bytes(Path::new(&output_dir)),
            system_audio_enabled,
            mic_enabled,
        );
        let snapshot = Arc::new(Mutex::new(EngineSnapshot {
            revision: 0,
            state: initial_state,
        }));
        let snapshot_engine = Arc::clone(&snapshot);

        let engine_thread = std::thread::Builder::new()
            .name("midulive-gpui-engine".to_string())
            .spawn(move || {
                gpui_engine_loop(
                    output_dir,
                    system_audio_enabled,
                    mic_enabled,
                    system_gain,
                    mic_gain,
                    voice_processing,
                    initial_mic_device,
                    cmd_rx,
                    init_tx,
                    snapshot_engine,
                );
            })
            .map_err(|e| format!("Failed to spawn midulive-gpui-engine: {e}"))?;

        let (ready_state, preview_slot) = match init_rx.recv() {
            Ok(Ok(bundle)) => bundle,
            Ok(Err(err)) => {
                let _ = cmd_tx.send(EngineCommand::Shutdown);
                let _ = engine_thread.join();
                return Err(err);
            }
            Err(_) => {
                let _ = cmd_tx.send(EngineCommand::Shutdown);
                let _ = engine_thread.join();
                return Err("midulive-gpui-engine exited before initialization".to_string());
            }
        };

        let preview_frame: Arc<Mutex<Option<PreviewBgraFrame>>> = Arc::new(Mutex::new(None));
        let preview_stop = Arc::new(AtomicBool::new(false));
        let preview_frame_worker = Arc::clone(&preview_frame);
        let preview_stop_worker = Arc::clone(&preview_stop);

        let preview_thread = std::thread::Builder::new()
            .name("midulive-gpui-preview".to_string())
            .spawn(move || {
                preview_readback_loop(preview_slot, preview_frame_worker, preview_stop_worker);
            })
            .ok();

        Ok((
            Self {
                cmd_tx,
                snapshot,
                preview_frame,
                preview_stop,
                engine_thread: Some(engine_thread),
                preview_thread,
            },
            ready_state,
        ))
    }

    fn shutdown(&mut self) {
        self.preview_stop.store(true, Ordering::Release);
        let _ = self.cmd_tx.send(EngineCommand::Shutdown);
        if let Some(handle) = self.preview_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.engine_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for EngineRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn preview_readback_loop(
    preview: PreviewFrameSlot,
    out_frame: Arc<Mutex<Option<PreviewBgraFrame>>>,
    stop: Arc<AtomicBool>,
) {
    let mut renderer = match preview.create_offscreen_renderer(PREVIEW_WIDTH, PREVIEW_HEIGHT) {
        Ok(r) => r,
        Err(err) => {
            log::warn!("GPUI preview offscreen renderer failed to initialize: {err}");
            return;
        }
    };

    let mut last_seq = 0u64;
    while !stop.load(Ordering::Acquire) {
        let seq = preview.frame_seq();
        if seq != 0 && seq != last_seq {
            match preview.read_bgra(&mut renderer) {
                Ok(Some((width, height, bytes))) => {
                    last_seq = seq;
                    let mut guard = out_frame.lock().unwrap_or_else(|e| e.into_inner());
                    *guard = Some(PreviewBgraFrame {
                        seq,
                        width,
                        height,
                        bytes,
                    });
                }
                Ok(None) => {}
                Err(err) => {
                    log::debug!("GPUI preview read_bgra failed: {err}");
                }
            }
        }
        std::thread::sleep(PREVIEW_POLL_INTERVAL);
    }
}

fn publish_snapshot(shared: &Arc<Mutex<EngineSnapshot>>, state: &GpuiRecorderState) {
    let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
    guard.revision = guard.revision.wrapping_add(1);
    guard.state = state.clone();
}

#[allow(clippy::too_many_arguments)]
fn gpui_engine_loop(
    output_dir: String,
    system_audio_enabled: bool,
    mic_enabled: bool,
    system_gain: f32,
    mic_gain: f32,
    voice_processing: bool,
    initial_mic_device: Option<String>,
    cmd_rx: Receiver<EngineCommand>,
    init_tx: mpsc::SyncSender<Result<(GpuiRecorderState, PreviewFrameSlot), String>>,
    snapshot: Arc<Mutex<EngineSnapshot>>,
) {
    let gpu = match GpuDevice::new() {
        Ok(g) => g,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };
    let preview = PreviewFrameSlot::new(&gpu);
    let displays = enumerate_displays(&gpu).unwrap_or_else(|err| {
        log::warn!("GPUI display enumeration failed: {err}");
        Vec::new()
    });
    let system_devices = enumerate_audio_devices(AudioFlow::Output).unwrap_or_else(|err| {
        log::warn!("GPUI WASAPI output enumeration failed: {err}");
        Vec::new()
    });
    let mic_devices = enumerate_audio_devices(AudioFlow::Input).unwrap_or_else(|err| {
        log::warn!("GPUI WASAPI input enumeration failed: {err}");
        Vec::new()
    });

    let free_bytes = free_space_bytes(Path::new(&output_dir));
    let mut state = GpuiRecorderState::new(
        gpu.info().name.clone(),
        displays,
        output_dir,
        free_bytes,
        system_audio_enabled,
        mic_enabled,
    );
    state.system_devices = system_devices;
    state.mic_devices = mic_devices;
    if let Some(id) = initial_mic_device
        && state.mic_devices.iter().any(|d| d.id == id)
    {
        state.selected_mic_device_id = Some(id);
    }
    state.set_system_gain(system_gain);
    state.set_mic_gain(mic_gain);
    state.voice_processing = voice_processing;

    // Abre WASAPI (loopback del sistema + micrófono seleccionado) al arrancar el motor
    // para que los vúmetros se muevan en tiempo real desde que se abre la app.
    let mut audio_monitor = AudioMonitor::open(
        &state.system_devices,
        state.selected_system_device_id.as_deref(),
        state.selected_mic_device_id.as_deref(),
        state.system_audio_enabled,
        state.mic_enabled,
        state.system_gain,
        state.mic_gain,
        state.voice_processing,
    );

    let mut desktop = open_desktop_capture(
        &gpu,
        &preview,
        state.selected_display_index(),
        state.quality,
        state.capture_transform,
    );
    publish_snapshot(&snapshot, &state);
    if init_tx.send(Ok((state.clone(), preview.clone()))).is_err() {
        return;
    }

    let mut active: Option<ActiveRecording> = None;
    let mut next_capture_retry = if desktop.is_none() {
        Instant::now() + CAPTURE_RECOVERY_BACKOFF
    } else {
        Instant::now()
    };
    let mut next_tick = Instant::now();
    let mut last_snapshot_push = Instant::now();
    let mut shutdown = false;

    while !shutdown {
        let mut cmd_dirty = false;
        let mut peak_dirty = false;
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                EngineCommand::SelectDisplay(output_idx) => {
                    if state.can_change_capture_settings()
                        && let Some(pos) = state.displays.iter().position(|d| d.index == output_idx)
                    {
                        state.selected_display = pos;
                        state.last_error = None;
                        preview.clear();
                        drop(desktop.take());
                        desktop = open_desktop_capture(
                            &gpu,
                            &preview,
                            output_idx,
                            state.quality,
                            state.capture_transform,
                        );
                        if desktop.is_none() {
                            next_capture_retry = Instant::now() + CAPTURE_RECOVERY_BACKOFF;
                        }
                        cmd_dirty = true;
                    }
                }
                EngineCommand::SetQuality(preset) => {
                    if state.can_change_capture_settings() && state.quality != preset {
                        state.quality = preset;
                        state.last_error = None;
                        preview.clear();
                        drop(desktop.take());
                        desktop = open_desktop_capture(
                            &gpu,
                            &preview,
                            state.selected_display_index(),
                            state.quality,
                            state.capture_transform,
                        );
                        if desktop.is_none() {
                            next_capture_retry = Instant::now() + CAPTURE_RECOVERY_BACKOFF;
                        }
                        cmd_dirty = true;
                    }
                }
                EngineCommand::SetCaptureTransform(transform) => {
                    state.capture_transform = transform.sanitized();
                    if let Some(cap) = desktop.as_mut() {
                        cap.set_transform(state.capture_transform);
                    }
                    cmd_dirty = true;
                }
                EngineCommand::SetOutputDir(dir) => {
                    if state.can_change_capture_settings() {
                        let _ = std::fs::create_dir_all(&dir);
                        let free = free_space_bytes(Path::new(&dir));
                        if state.set_output_dir(dir, free) {
                            cmd_dirty = true;
                        }
                    }
                }
                EngineCommand::SelectSystemDevice(device_id) => {
                    state.selected_system_device_id = device_id;
                    audio_monitor.reopen_system(
                        &state.system_devices,
                        state.selected_system_device_id.as_deref(),
                    );
                    cmd_dirty = true;
                }
                EngineCommand::SelectMicDevice(device_id) => {
                    state.selected_mic_device_id = device_id;
                    audio_monitor.reopen_mic(state.selected_mic_device_id.as_deref());
                    cmd_dirty = true;
                }
                EngineCommand::RefreshAudioDevices => {
                    if let Ok(outputs) = enumerate_audio_devices(AudioFlow::Output) {
                        state.system_devices = outputs;
                        if let Some(id) = state.selected_system_device_id.as_deref()
                            && !state.system_devices.iter().any(|d| d.id == id)
                        {
                            state.selected_system_device_id = None;
                            audio_monitor.reopen_system(&state.system_devices, None);
                        }
                    }
                    if let Ok(inputs) = enumerate_audio_devices(AudioFlow::Input) {
                        state.mic_devices = inputs;
                        if let Some(id) = state.selected_mic_device_id.as_deref()
                            && !state.mic_devices.iter().any(|d| d.id == id)
                        {
                            state.selected_mic_device_id = None;
                            audio_monitor.reopen_mic(None);
                        }
                    }
                    state.free_space_bytes = free_space_bytes(Path::new(&state.output_dir));
                    cmd_dirty = true;
                }
                EngineCommand::SetSystemAudioEnabled(enabled) => {
                    state.set_system_audio_enabled(enabled);
                    audio_monitor.mixer.set_system_muted(!enabled);
                    cmd_dirty = true;
                }
                EngineCommand::SetMicEnabled(enabled) => {
                    state.set_mic_enabled(enabled);
                    audio_monitor.mixer.set_mic_muted(!enabled);
                    cmd_dirty = true;
                }
                EngineCommand::SetSystemGain(gain) => {
                    state.set_system_gain(gain);
                    audio_monitor.mixer.set_system_gain(state.system_gain);
                    cmd_dirty = true;
                }
                EngineCommand::SetMicGain(gain) => {
                    state.set_mic_gain(gain);
                    audio_monitor.mixer.set_mic_gain(state.mic_gain);
                    cmd_dirty = true;
                }
                EngineCommand::SetVoiceProcessing(enabled) => {
                    state.voice_processing = enabled;
                    audio_monitor.voice_processing = enabled;
                    cmd_dirty = true;
                }
                EngineCommand::StartRecording => {
                    if active.is_none() {
                        state.free_space_bytes = free_space_bytes(Path::new(&state.output_dir));
                        match start_recording_session(
                            &gpu,
                            &mut state,
                            desktop.as_mut(),
                            &mut audio_monitor,
                        ) {
                            Ok(rec) => {
                                active = Some(rec);
                                next_tick = Instant::now();
                                cmd_dirty = true;
                            }
                            Err(err) => {
                                log::error!("GPUI failed to start recording: {err}");
                                state.fail_to_idle(err);
                                cmd_dirty = true;
                            }
                        }
                    }
                }
                EngineCommand::StopRecording => {
                    if let Some(rec) = active.take() {
                        stop_recording_session(rec, &mut state, &snapshot);
                        cmd_dirty = true;
                    }
                }
                EngineCommand::Shutdown => {
                    shutdown = true;
                }
            }
        }

        if shutdown {
            if let Some(rec) = active.take() {
                stop_recording_session(rec, &mut state, &snapshot);
            }
            break;
        }

        if desktop.is_none() && Instant::now() >= next_capture_retry {
            desktop = open_desktop_capture(
                &gpu,
                &preview,
                state.selected_display_index(),
                state.quality,
                state.capture_transform,
            );
            if desktop.is_none() {
                next_capture_retry = Instant::now() + CAPTURE_RECOVERY_BACKOFF;
            }
        }

        let mut capture_lost = false;
        if let Some(cap) = desktop.as_mut() {
            let timeout_ms = if active.is_some() { 4 } else { 8 };
            match cap.capture_nv12(timeout_ms) {
                Ok(_) => {
                    if let Err(err) = cap.copy_preview_to(&preview) {
                        log::warn!("GPUI copy_preview_to failed: {err}");
                    }
                }
                Err(err) => {
                    log::warn!("GPUI DesktopCapture::capture_nv12 error ({err}); resetting");
                    capture_lost = true;
                }
            }
        }
        if capture_lost {
            desktop = None;
            next_capture_retry = Instant::now() + CAPTURE_RECOVERY_BACKOFF;
        }

        // Drena siempre WASAPI (sistema + micrófono) para vúmetros en vivo y grabación.
        audio_monitor.pump_inputs(&mut state);

        if let Some(rec) = active.as_mut() {
            let step_res = if let Some(cap) = desktop.as_ref() {
                step_recording_frame(rec, cap, &mut audio_monitor, &mut state)
            } else {
                Err("Desktop capture lost during recording".to_string())
            };

            let async_rec_err = rec.recorder_error.lock().clone();
            if let Err(err) = step_res {
                log::error!("GPUI recording frame step failed: {err}");
                if let Some(rec_owned) = active.take() {
                    let _ = finalize_recording_pipeline(rec_owned);
                }
                state.fail_to_idle(err);
                cmd_dirty = true;
            } else if let Some(err) = async_rec_err {
                log::error!("GPUI recorder background writer error: {err}");
                if let Some(rec_owned) = active.take() {
                    let _ = finalize_recording_pipeline(rec_owned);
                }
                state.fail_to_idle(err);
                cmd_dirty = true;
            } else {
                peak_dirty = true;
            }
        } else {
            audio_monitor.drain_idle_peaks(&mut state);
            peak_dirty = true;
        }

        if cmd_dirty || (peak_dirty && last_snapshot_push.elapsed() >= Duration::from_millis(40)) {
            publish_snapshot(&snapshot, &state);
            last_snapshot_push = Instant::now();
        }

        let period = match active.as_ref() {
            Some(rec) => Duration::from_nanos(1_000_000_000 / u64::from(rec.preset.fps().max(1))),
            None => IDLE_CAPTURE_PERIOD,
        };
        next_tick += period;
        let now = Instant::now();
        if next_tick > now {
            std::thread::sleep(next_tick - now);
        } else if now.duration_since(next_tick) > period * 4 {
            next_tick = now;
        }
    }
}

fn open_desktop_capture(
    gpu: &GpuDevice,
    preview: &PreviewFrameSlot,
    output_index: u32,
    preset: QualityPreset,
    transform: CaptureTransform,
) -> Option<DesktopCapture> {
    match DesktopCapture::new_for_output(gpu, output_index, preset.width(), preset.height()) {
        Ok(mut cap) => {
            cap.set_transform(transform);
            for _ in 0..5 {
                if cap.capture_nv12(10).is_err() || cap.has_captured_frame() {
                    break;
                }
            }
            let _ = cap.copy_preview_to(preview);
            Some(cap)
        }
        Err(err) => {
            log::warn!(
                "DesktopCapture failed on output {output_index} ({}x{}): {err}",
                preset.width(),
                preset.height()
            );
            None
        }
    }
}

fn open_system_loopback_selected(
    system_devices: &[AudioDeviceInfo],
    selected_id: Option<&str>,
) -> Option<WasapiCapture> {
    if let Some(id) = selected_id {
        match WasapiCapture::system_loopback_device(Some(id)) {
            Ok(cap) => return Some(cap),
            Err(err) => {
                log::warn!("WASAPI loopback failed on selected device '{id}' ({err}); trying default");
            }
        }
    }
    match WasapiCapture::system_loopback_device(None) {
        Ok(cap) => return Some(cap),
        Err(err) => {
            log::warn!("WASAPI default loopback failed ({err})");
        }
    }
    for dev in system_devices {
        match WasapiCapture::system_loopback_device(Some(&dev.id)) {
            Ok(cap) => {
                log::info!("WASAPI loopback fallback succeeded on '{}'", dev.name);
                return Some(cap);
            }
            Err(err) => {
                log::warn!("WASAPI loopback fallback failed on '{}' ({err})", dev.name);
            }
        }
    }
    None
}

fn open_mic_selected(selected_id: Option<&str>) -> Option<WasapiCapture> {
    if let Some(id) = selected_id {
        match WasapiCapture::microphone_device(Some(id)) {
            Ok(cap) => return Some(cap),
            Err(err) => {
                log::warn!("WASAPI microphone failed on selected device '{id}' ({err}); trying default");
            }
        }
    }
    match WasapiCapture::microphone_device(None) {
        Ok(cap) => Some(cap),
        Err(err) => {
            log::warn!("WASAPI default microphone unavailable ({err})");
            None
        }
    }
}

fn start_recording_session(
    gpu: &GpuDevice,
    state: &mut GpuiRecorderState,
    desktop: Option<&mut DesktopCapture>,
    audio_monitor: &mut AudioMonitor,
) -> Result<ActiveRecording, String> {
    state.begin_recording()?;

    let cap = match desktop {
        Some(c) => c,
        None => {
            return Err(tr(
                "No hay captura de pantalla disponible en este monitor",
                "Screen capture is unavailable on the selected display",
            )
            .to_string());
        }
    };

    if !cap.has_captured_frame() {
        for _ in 0..10 {
            let _ = cap.capture_nv12(20);
            if cap.has_captured_frame() {
                break;
            }
        }
    }

    let preset = state.quality;
    audio_monitor.flush_for_recording(
        &state.system_devices,
        state.selected_system_device_id.as_deref(),
        state.selected_mic_device_id.as_deref(),
    );

    let aac_encoder = if audio_monitor.has_any_source() {
        Some(WindowsAacEncoder::new(preset.audio_bitrate_kbps() * 1000)?)
    } else {
        log::warn!("No WASAPI audio devices opened; recording video only");
        None
    };

    let encoder = WindowsH264Encoder::new(
        gpu,
        H264EncoderConfig {
            width: preset.width(),
            height: preset.height(),
            fps: preset.fps(),
            bitrate_bps: preset.video_bitrate_bps(),
        },
    )?;

    let info = StreamInfo {
        width: preset.width(),
        height: preset.height(),
        fps: preset.fps(),
        video_kbps: preset.video_bitrate_kbps(),
        audio_kbps: if aac_encoder.is_some() {
            preset.audio_bitrate_kbps()
        } else {
            0
        },
        hevc: false,
    };
    let mut headers = Headers::default();
    if aac_encoder.is_some() {
        headers.update(&flv::audio_sequence_header());
    }
    let workers = OutputWorkers::default();
    let noop_kf = Arc::new(|_, _| {});
    let recorder = Recorder::start(&state.output_dir, info, headers, noop_kf, &workers)
        .map_err(|e| format!("Recorder::start failed: {e}"))?;
    let mp4_path = recorder.path.clone();
    let recorder_error = Arc::clone(&recorder.error);
    let recorder_bytes = Arc::clone(&recorder.bytes);

    Ok(ActiveRecording {
        preset,
        encoder,
        aac_encoder,
        limiter: Limiter::default(),
        workers,
        recorder: Some(recorder),
        mp4_path,
        recorder_error,
        recorder_bytes,
        started: Instant::now(),
        frame_idx: 0,
        encoded_video_frames: 0,
        encoded_audio_packets: 0,
        emitted_audio_frames: 0,
        limiter_discarded: 0,
        pcm_buf: Vec::with_capacity(AUDIO_SAMPLE_RATE as usize / 10),
    })
}

fn push_encoded_frames(
    recorder: &Recorder,
    frames: Vec<EncodedFrame>,
    encoded_count: &mut u32,
) {
    for f in frames {
        if let Some(avcc) = f.avcc_header {
            let hdr = flv::video_sequence_header_track(&avcc, false, 0);
            recorder.push(&hdr);
        }
        if let Some(pkt) = flv::video_frame_track(
            f.avcc_data.len(),
            f.keyframe,
            f.pts_ms,
            0,
            false,
            0,
            |dst| {
                dst.extend_from_slice(&f.avcc_data);
                true
            },
        ) {
            recorder.push(&pkt);
            *encoded_count += 1;
        }
    }
}

fn step_recording_frame(
    rec: &mut ActiveRecording,
    cap: &DesktopCapture,
    audio_monitor: &mut AudioMonitor,
    state: &mut GpuiRecorderState,
) -> Result<(), String> {
    let fps = u64::from(rec.preset.fps().max(1));
    let pts_ms = (u64::from(rec.frame_idx) * 1000 / fps) as u32;
    // Encode 100% zero-copy en GPU directamente desde la textura NV12 en VRAM.
    let frames = rec.encoder.encode_texture(cap.nv12_texture(), pts_ms)?;
    if let Some(recorder) = rec.recorder.as_ref() {
        push_encoded_frames(recorder, frames, &mut rec.encoded_video_frames);
    }

    if let Some(aac) = rec.aac_encoder.as_mut() {
        let target_total =
            ((u64::from(rec.frame_idx) + 1) * u64::from(AUDIO_SAMPLE_RATE) / fps) as usize;
        let needed = target_total.saturating_sub(rec.emitted_audio_frames);
        let lookahead_rem = LIMITER_LOOKAHEAD.saturating_sub(rec.limiter_discarded);
        let pull = needed + lookahead_rem;

        audio_monitor.mix_f32.clear();
        audio_monitor.mixer.mix_exact_f32(pull, &mut audio_monitor.mix_f32);
        rec.limiter.process(&mut audio_monitor.mix_f32);

        let skip = lookahead_rem.min(audio_monitor.mix_f32.len());
        rec.limiter_discarded += skip;
        let emit_slice = &audio_monitor.mix_f32[skip..];
        rec.pcm_buf.clear();
        mixer::f32_stereo_to_i16(emit_slice, &mut rec.pcm_buf);
        rec.emitted_audio_frames += emit_slice.len();

        for pkt in aac.encode_pcm_i16(&rec.pcm_buf)? {
            if let Some(recorder) = rec.recorder.as_ref() {
                recorder.push(&flv::audio_frame_track(&pkt.data, pkt.pts_ms, 0));
                rec.encoded_audio_packets += 1;
            }
        }
    }

    rec.frame_idx += 1;
    let elapsed = rec.started.elapsed();
    state.elapsed_secs = elapsed.as_secs();
    state.bytes_written = rec.recorder_bytes.load(Ordering::Relaxed);
    let secs_f = elapsed.as_secs_f32();
    state.fps = if secs_f > 0.05 {
        (rec.frame_idx as f32) / secs_f
    } else {
        rec.preset.fps() as f32
    };
    state.peaks = audio_monitor.mixer.take_peaks();
    Ok(())
}

fn finalize_recording_pipeline(mut rec: ActiveRecording) -> Result<PathBuf, String> {
    let mut first_err: Option<String> = None;

    match rec.encoder.finish() {
        Ok(tail) => {
            if let Some(recorder) = rec.recorder.as_ref() {
                push_encoded_frames(recorder, tail, &mut rec.encoded_video_frames);
            }
        }
        Err(err) => {
            first_err = Some(format!("H.264 finish failed: {err}"));
        }
    }

    if let Some(aac) = rec.aac_encoder.as_mut() {
        if rec.limiter_discarded > 0 {
            let mut flush_buf = vec![[0.0f32; 2]; rec.limiter_discarded];
            rec.limiter.process(&mut flush_buf);
            rec.pcm_buf.clear();
            mixer::f32_stereo_to_i16(&flush_buf, &mut rec.pcm_buf);
            match aac.encode_pcm_i16(&rec.pcm_buf) {
                Ok(pkts) => {
                    if let Some(recorder) = rec.recorder.as_ref() {
                        for pkt in pkts {
                            recorder.push(&flv::audio_frame_track(&pkt.data, pkt.pts_ms, 0));
                            rec.encoded_audio_packets += 1;
                        }
                    }
                }
                Err(err) => {
                    first_err.get_or_insert_with(|| format!("AAC flush failed: {err}"));
                }
            }
        }
        match aac.finish() {
            Ok(pkts) => {
                if let Some(recorder) = rec.recorder.as_ref() {
                    for pkt in pkts {
                        recorder.push(&flv::audio_frame_track(&pkt.data, pkt.pts_ms, 0));
                        rec.encoded_audio_packets += 1;
                    }
                }
            }
            Err(err) => {
                first_err.get_or_insert_with(|| format!("AAC finish failed: {err}"));
            }
        }
    }

    drop(rec.recorder.take());
    rec.workers.wait();

    if let Some(err) = rec.recorder_error.lock().clone() {
        first_err.get_or_insert(err);
    }

    log::info!(
        "GPUI recording finalized: {} video frames, {} AAC packets -> {}",
        rec.encoded_video_frames,
        rec.encoded_audio_packets,
        rec.mp4_path.display()
    );

    match first_err {
        Some(err) => Err(err),
        None => Ok(rec.mp4_path),
    }
}

fn stop_recording_session(
    rec: ActiveRecording,
    state: &mut GpuiRecorderState,
    snapshot: &Arc<Mutex<EngineSnapshot>>,
) {
    if state.begin_stopping().is_ok() {
        publish_snapshot(snapshot, state);
    }
    match finalize_recording_pipeline(rec) {
        Ok(mp4_path) => {
            let free = free_space_bytes(Path::new(&state.output_dir));
            state.finish_recording(mp4_path, free);
        }
        Err(err) => {
            state.fail_to_idle(err);
        }
    }
    publish_snapshot(snapshot, state);
}

/// Envuelve los bytes `DXGI_FORMAT_B8G8R8A8_UNORM` producidos por `PreviewRenderer`
/// (BT.709 limited-range 16..235 / 16..240) en un `RenderImage` de GPUI.
/// Nota: GPUI (`vendor/gpui-pre/src/platform.rs`) espera orden BGRA en el buffer de
/// `image::RgbaImage` sin intercambiar canales R/B.
fn bgra_frame_to_render_image(width: u32, height: u32, bytes: Vec<u8>) -> Option<Arc<RenderImage>> {
    let img_buf = image::RgbaImage::from_raw(width, height, bytes)?;
    let frame = image::Frame::new(img_buf);
    Some(Arc::new(RenderImage::new(smallvec![frame])))
}

fn persist_shell_config(state: &GpuiRecorderState) {
    let mut cfg = Config::load();
    cfg.output.record_dir = state.output_dir.clone();
    cfg.audio.system_muted = !state.system_audio_enabled;
    cfg.audio.mic_muted = !state.mic_enabled;
    cfg.audio.system_volume = state.system_gain;
    cfg.audio.mic_volume = state.mic_gain;
    cfg.audio.voice_processing = state.voice_processing;
    cfg.audio.mic_device = state.selected_mic_device_id.clone();
    if let Err(err) = cfg.save() {
        log::warn!("Could not save Midulive config: {err}");
    }
}

fn open_folder_in_explorer(path: &str) {
    if path.trim().is_empty() {
        return;
    }
    let _ = std::fs::create_dir_all(path);
    if let Err(err) = std::process::Command::new("explorer.exe").arg(path).spawn() {
        log::warn!("Could not open folder '{path}' in Explorer: {err}");
    }
}

struct MiduliveWindowsShell {
    state: GpuiRecorderState,
    engine: Option<EngineRuntime>,
    last_revision: u64,
    last_preview_seq: u64,
    preview_image: Option<Arc<RenderImage>>,
    mic_slider: Entity<SliderState>,
    system_slider: Entity<SliderState>,
    scale_slider: Entity<SliderState>,
    offset_x_slider: Entity<SliderState>,
    offset_y_slider: Entity<SliderState>,
    meter_db: [f32; 6],
    meter_held: [f32; 6],
    last_meter_tick: Instant,
    canvas_mode: CanvasPreviewMode,
    show_settings: bool,
    _subs: Vec<Subscription>,
    _poll_task: Task<()>,
}

impl MiduliveWindowsShell {
    fn new(force_mic: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let cfg = Config::load();
        i18n::apply(cfg.ui.language);
        let output_dir = cfg.output.record_dir.clone();
        if let Err(err) = std::fs::create_dir_all(&output_dir) {
            log::warn!("Could not ensure GPUI output directory '{output_dir}': {err}");
        }
        let system_audio_enabled = !cfg.audio.system_muted;
        let mic_enabled = force_mic || !cfg.audio.mic_muted;
        let initial_sys_gain = cfg.audio.system_volume.clamp(0.0, 1.5);
        let initial_mic_gain = cfg.audio.mic_volume.clamp(0.0, 1.5);
        let initial_mic_device = cfg.audio.mic_device.clone();

        let (engine, state) = match EngineRuntime::start(
            output_dir.clone(),
            system_audio_enabled,
            mic_enabled,
            initial_sys_gain,
            initial_mic_gain,
            cfg.audio.voice_processing,
            initial_mic_device,
        ) {
            Ok((rt, st)) => (Some(rt), st),
            Err(err) => {
                log::error!("Could not start Windows GPUI engine: {err}");
                let mut fallback = GpuiRecorderState::new(
                    "Direct3D 11 GPU".to_string(),
                    Vec::new(),
                    output_dir,
                    None,
                    system_audio_enabled,
                    mic_enabled,
                );
                fallback.set_system_gain(initial_sys_gain);
                fallback.set_mic_gain(initial_mic_gain);
                fallback.voice_processing = cfg.audio.voice_processing;
                fallback.last_error = Some(err);
                (None, fallback)
            }
        };

        let mic_slider = cx.new(|_| {
            SliderState::new()
                .min(0.)
                .max(1.5)
                .step(0.01)
                .default_value(state.mic_gain)
        });
        let system_slider = cx.new(|_| {
            SliderState::new()
                .min(0.)
                .max(1.5)
                .step(0.01)
                .default_value(state.system_gain)
        });
        let scale_slider = cx.new(|_| {
            SliderState::new()
                .min(CaptureTransform::MIN_SCALE)
                .max(CaptureTransform::MAX_SCALE)
                .step(0.01)
                .default_value(state.capture_transform.scale)
        });
        let offset_x_slider = cx.new(|_| {
            SliderState::new()
                .min(CaptureTransform::MIN_OFFSET)
                .max(CaptureTransform::MAX_OFFSET)
                .step(0.01)
                .default_value(state.capture_transform.offset_x)
        });
        let offset_y_slider = cx.new(|_| {
            SliderState::new()
                .min(CaptureTransform::MIN_OFFSET)
                .max(CaptureTransform::MAX_OFFSET)
                .step(0.01)
                .default_value(state.capture_transform.offset_y)
        });

        let subs = vec![
            cx.subscribe(&mic_slider, |this: &mut Self, _, ev: &SliderEvent, cx| {
                let gain = match ev {
                    SliderEvent::Change(v) | SliderEvent::Release(v) => v.start(),
                };
                this.set_mic_gain(gain, cx);
            }),
            cx.subscribe(&system_slider, |this: &mut Self, _, ev: &SliderEvent, cx| {
                let gain = match ev {
                    SliderEvent::Change(v) | SliderEvent::Release(v) => v.start(),
                };
                this.set_system_gain(gain, cx);
            }),
            cx.subscribe(&scale_slider, |this: &mut Self, _, ev: &SliderEvent, cx| {
                let scale = match ev {
                    SliderEvent::Change(v) | SliderEvent::Release(v) => v.start(),
                };
                this.set_capture_scale(scale, cx);
            }),
            cx.subscribe(&offset_x_slider, |this: &mut Self, _, ev: &SliderEvent, cx| {
                let offset_x = match ev {
                    SliderEvent::Change(v) | SliderEvent::Release(v) => v.start(),
                };
                this.set_capture_offset_x(offset_x, cx);
            }),
            cx.subscribe(&offset_y_slider, |this: &mut Self, _, ev: &SliderEvent, cx| {
                let offset_y = match ev {
                    SliderEvent::Change(v) | SliderEvent::Release(v) => v.start(),
                };
                this.set_capture_offset_y(offset_y, cx);
            }),
        ];

        let poll_task = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(UI_POLL_INTERVAL).await;
                let res = this.update_in(cx, |shell, window, cx| {
                    shell.poll_engine(window, cx);
                });
                if res.is_err() {
                    break;
                }
            }
        });

        Self {
            state,
            engine,
            last_revision: 0,
            last_preview_seq: 0,
            preview_image: None,
            mic_slider,
            system_slider,
            scale_slider,
            offset_x_slider,
            offset_y_slider,
            meter_db: [FLOOR_DB; 6],
            meter_held: [FLOOR_DB; 6],
            last_meter_tick: Instant::now(),
            canvas_mode: CanvasPreviewMode::Horizontal,
            show_settings: false,
            _subs: subs,
            _poll_task: poll_task,
        }
    }

    fn poll_engine(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(engine) = self.engine.as_ref() else {
            return;
        };

        let mut changed = false;

        if let Ok(guard) = engine.snapshot.try_lock()
            && guard.revision != self.last_revision
        {
            self.last_revision = guard.revision;
            self.state = guard.state.clone();
            changed = true;
        }

        let now = Instant::now();
        let dt = now
            .saturating_duration_since(self.last_meter_tick)
            .as_secs_f32()
            .min(0.1);
        self.last_meter_tick = now;

        let raw_peaks = compute_meter_peaks(&self.state);

        for i in 0..6 {
            let prev = self.meter_db[i];
            let peak_db = to_db(raw_peaks[i]);
            self.meter_held[i] = hold_db(self.meter_held[i], peak_db, dt);
            self.meter_db[i] = follow_db(self.meter_db[i], self.meter_held[i], dt);
            if (self.meter_db[i] - prev).abs() >= 0.12
                || (self.meter_db[i] == FLOOR_DB) != (prev == FLOOR_DB)
            {
                changed = true;
            }
        }

        let next_frame = engine
            .preview_frame
            .try_lock()
            .ok()
            .and_then(|mut guard| guard.take());
        if let Some(frame) = next_frame
            && frame.seq != self.last_preview_seq
            && let Some(render_img) =
                bgra_frame_to_render_image(frame.width, frame.height, frame.bytes)
        {
            self.last_preview_seq = frame.seq;
            if let Some(old_img) = self.preview_image.replace(render_img) {
                let _ = window.drop_image(old_img);
            }
            changed = true;
        }

        if changed {
            cx.notify();
        }
    }

    fn send_cmd(&self, cmd: EngineCommand) {
        if let Some(engine) = self.engine.as_ref() {
            let _ = engine.cmd_tx.send(cmd);
        }
    }

    fn select_quality(&mut self, preset: QualityPreset, cx: &mut Context<Self>) {
        if let Some(next_q) = self.state.set_quality(preset) {
            self.send_cmd(EngineCommand::SetQuality(next_q));
            cx.notify();
        }
    }

    fn cycle_display(&mut self, cx: &mut Context<Self>) {
        if let Some(output_idx) = self.state.cycle_display() {
            self.send_cmd(EngineCommand::SelectDisplay(output_idx));
            cx.notify();
        }
    }

    fn toggle_system_audio(&mut self, cx: &mut Context<Self>) {
        let next = !self.state.system_audio_enabled;
        self.state.set_system_audio_enabled(next);
        self.send_cmd(EngineCommand::SetSystemAudioEnabled(next));
        persist_shell_config(&self.state);
        cx.notify();
    }

    fn toggle_mic(&mut self, cx: &mut Context<Self>) {
        let next = !self.state.mic_enabled;
        self.state.set_mic_enabled(next);
        self.send_cmd(EngineCommand::SetMicEnabled(next));
        persist_shell_config(&self.state);
        cx.notify();
    }

    fn set_system_gain(&mut self, gain: f32, cx: &mut Context<Self>) {
        self.state.set_system_gain(gain);
        self.send_cmd(EngineCommand::SetSystemGain(self.state.system_gain));
        persist_shell_config(&self.state);
        cx.notify();
    }

    fn set_mic_gain(&mut self, gain: f32, cx: &mut Context<Self>) {
        self.state.set_mic_gain(gain);
        self.send_cmd(EngineCommand::SetMicGain(self.state.mic_gain));
        persist_shell_config(&self.state);
        cx.notify();
    }

    fn set_capture_scale_mode(&mut self, mode: CaptureScaleMode, cx: &mut Context<Self>) {
        if self.state.capture_transform.mode != mode {
            self.state.set_capture_scale_mode(mode);
            self.send_cmd(EngineCommand::SetCaptureTransform(self.state.capture_transform));
            cx.notify();
        }
    }

    fn set_capture_scale(&mut self, scale: f32, cx: &mut Context<Self>) {
        self.state.set_capture_scale(scale);
        self.send_cmd(EngineCommand::SetCaptureTransform(self.state.capture_transform));
        cx.notify();
    }

    fn set_capture_offset_x(&mut self, offset_x: f32, cx: &mut Context<Self>) {
        self.state.set_capture_offset_x(offset_x);
        self.send_cmd(EngineCommand::SetCaptureTransform(self.state.capture_transform));
        cx.notify();
    }

    fn set_capture_offset_y(&mut self, offset_y: f32, cx: &mut Context<Self>) {
        self.state.set_capture_offset_y(offset_y);
        self.send_cmd(EngineCommand::SetCaptureTransform(self.state.capture_transform));
        cx.notify();
    }

    fn reset_capture_transform(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.reset_capture_transform();
        let t = self.state.capture_transform;
        self.scale_slider.update(cx, |s, cx| s.set_value(t.scale, window, cx));
        self.offset_x_slider.update(cx, |s, cx| s.set_value(t.offset_x, window, cx));
        self.offset_y_slider.update(cx, |s, cx| s.set_value(t.offset_y, window, cx));
        self.send_cmd(EngineCommand::SetCaptureTransform(t));
        cx.notify();
    }

    fn toggle_voice_processing(&mut self, cx: &mut Context<Self>) {
        let next = !self.state.voice_processing;
        self.state.voice_processing = next;
        self.send_cmd(EngineCommand::SetVoiceProcessing(next));
        persist_shell_config(&self.state);
        cx.notify();
    }

    fn select_system_device(&mut self, device_id: Option<String>, cx: &mut Context<Self>) {
        if self.state.selected_system_device_id != device_id {
            self.state.selected_system_device_id = device_id.clone();
            self.send_cmd(EngineCommand::SelectSystemDevice(device_id));
            cx.notify();
        }
    }

    fn select_mic_device(&mut self, device_id: Option<String>, cx: &mut Context<Self>) {
        if self.state.selected_mic_device_id != device_id {
            self.state.selected_mic_device_id = device_id.clone();
            self.send_cmd(EngineCommand::SelectMicDevice(device_id));
            persist_shell_config(&self.state);
            cx.notify();
        }
    }

    fn refresh_audio_devices(&mut self, cx: &mut Context<Self>) {
        self.send_cmd(EngineCommand::RefreshAudioDevices);
        cx.notify();
    }

    fn browse_output_dir(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.state.can_change_capture_settings() {
            return;
        }
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr("Seleccionar carpeta de grabaciones", "Select recording folder").into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(path) = paths.into_iter().next()
            {
                let dir = path.to_string_lossy().to_string();
                let _ = this.update(cx, |shell, cx| {
                    let free = free_space_bytes(Path::new(&dir));
                    if shell.state.set_output_dir(dir.clone(), free) {
                        shell.send_cmd(EngineCommand::SetOutputDir(dir));
                        persist_shell_config(&shell.state);
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn set_canvas_mode(&mut self, mode: CanvasPreviewMode, cx: &mut Context<Self>) {
        if self.canvas_mode != mode {
            self.canvas_mode = mode;
            cx.notify();
        }
    }

    fn toggle_settings(&mut self, cx: &mut Context<Self>) {
        self.show_settings = !self.show_settings;
        if self.show_settings {
            self.send_cmd(EngineCommand::RefreshAudioDevices);
        }
        cx.notify();
    }

    fn toggle_recording(&mut self, cx: &mut Context<Self>) {
        match self.state.phase {
            RecordingPhase::Idle => {
                self.send_cmd(EngineCommand::StartRecording);
                cx.notify();
            }
            RecordingPhase::Recording => {
                self.send_cmd(EngineCommand::StopRecording);
                cx.notify();
            }
            RecordingPhase::Stopping => {}
        }
    }
}

/// Tramos de la escala de color de `meter_segments` hasta `db`, con opacidad `alpha`.
fn meter_scale(db: f32, alpha: f32) -> Div {
    let segs = meter_segments(db);
    let last = segs.len().saturating_sub(1);
    h_flex()
        .size_full()
        .children(segs.into_iter().enumerate().map(|(i, (width, from, to))| {
            div()
                .h_full()
                .w(relative(width))
                .flex_none()
                .when(i == 0, |d| d.rounded_l_full())
                .when(i == last, |d| d.rounded_r_full())
                .bg(meter_segment_fill(from.opacity(alpha), to.opacity(alpha)))
        }))
}

/// Par de barras estéreo L/R degradadas (verde → amarillo → rojo), estilo `src/ui/meters.rs`.
fn stereo_vu_meter(db_lr: [f32; 2], active: bool, theme: &Theme) -> Div {
    let bar = |db: f32| {
        let frac = meter_fraction(db);
        div()
            .relative()
            .h(px(4.))
            .w_full()
            .rounded_full()
            .bg(theme.muted)
            .overflow_hidden()
            .when(active, |track| track.child(meter_scale(0., 0.20)))
            .when(active && frac > 0., |track| {
                track.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                        .child(meter_scale(db, 1.0)),
                )
            })
            .when(!active && frac > 0., |track| {
                track.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .h_full()
                        .w(relative(frac))
                        .rounded_full()
                        .bg(theme.muted_foreground.opacity(0.45)),
                )
            })
    };
    v_flex().gap(px(3.)).child(bar(db_lr[0])).child(bar(db_lr[1]))
}

/// Contenedor de columna del dock con cabecera tipográfica fina en mayúsculas.
fn dock_panel(
    title: &'static str,
    title_en: &'static str,
    actions: impl IntoElement,
    body: impl IntoElement,
    theme: &Theme,
) -> Div {
    v_flex()
        .h_full()
        .min_w_0()
        .overflow_hidden()
        .child(
            h_flex()
                .flex_none()
                .h(px(28.))
                .pl_3()
                .pr_2()
                .justify_between()
                .items_center()
                .child(
                    div()
                        .text_size(px(11.))
                        .font_semibold()
                        .text_color(theme.muted_foreground)
                        .child(tr(title, title_en).to_uppercase()),
                )
                .child(actions),
        )
        .child(div().flex_1().min_h_0().child(body))
}

fn format_free_gb(bytes: Option<u64>) -> String {
    match bytes {
        Some(b) => format!("{:.1} GB", b as f64 / (1024.0 * 1024.0 * 1024.0)),
        None => "—".to_string(),
    }
}

impl Render for MiduliveWindowsShell {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let is_recording = self.state.phase == RecordingPhase::Recording;
        let is_stopping = self.state.phase == RecordingPhase::Stopping;
        let locked = !self.state.can_change_capture_settings();
        let active_display = self.state.selected_display_label();
        let duration_text = format_duration_hms(self.state.elapsed_secs);
        let size_text = format_megabytes(self.state.bytes_written);
        let fps_text = format!("{:.1} fps", self.state.fps);
        let scene_name = tr("Escritorio", "Desktop");

        // --- Barra superior ---
        let canvas_pill = |mode: CanvasPreviewMode, id: &'static str, icon: AppIcon, label: &'static str| {
            let active = self.canvas_mode == mode;
            h_flex()
                .id(id)
                .h(px(22.))
                .px_2p5()
                .gap_1p5()
                .rounded(px(5.))
                .text_xs()
                .font_medium()
                .cursor_pointer()
                .map(|el| {
                    if active {
                        el.bg(theme.secondary_active)
                            .text_color(theme.foreground)
                            .shadow(vec![BoxShadow {
                                color: hsla(0., 0., 0., 0.35),
                                offset: point(px(0.), px(1.)),
                                blur_radius: px(2.),
                                spread_radius: px(0.),
                                inset: false,
                            }])
                    } else {
                        el.text_color(theme.muted_foreground)
                            .hover(|s| s.bg(theme.secondary_hover).text_color(theme.foreground))
                    }
                })
                .child(icon.icon().small())
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| this.set_canvas_mode(mode, cx)))
        };

        let top_bar = TitleBar::new()
            .h(px(TOP_HEIGHT))
            .bg(theme.title_bar)
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .w_full()
                    .px_3()
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .size(px(20.))
                                    .rounded(px(5.))
                                    .bg(palette::accent().opacity(0.18))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(AppIcon::Radio.icon().xsmall().text_color(palette::accent())),
                            )
                            .child(div().font_bold().text_sm().text_color(theme.foreground).child("Midulive"))
                            .child(div().text_xs().text_color(theme.muted_foreground).child("/"))
                            .child(div().text_sm().text_color(theme.muted_foreground).child(scene_name)),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .when(is_recording, |el| {
                                el.child(
                                    h_flex()
                                        .gap_1p5()
                                        .px_2()
                                        .h(px(22.))
                                        .rounded(px(11.))
                                        .bg(palette::live().opacity(0.16))
                                        .text_color(palette::live())
                                        .text_xs()
                                        .font_semibold()
                                        .font_features(tabular_figures())
                                        .child(div().size(px(7.)).rounded_full().bg(palette::live()))
                                        .child(format!("REC  {duration_text}")),
                                )
                            })
                            .child(
                                h_flex()
                                    .flex_none()
                                    .p(px(2.))
                                    .gap(px(2.))
                                    .rounded(px(7.))
                                    .bg(theme.muted)
                                    .border_1()
                                    .border_color(theme.border)
                                    .child(canvas_pill(
                                        CanvasPreviewMode::Horizontal,
                                        "canvas-horizontal",
                                        AppIcon::Monitor,
                                        tr("Horizontal", "Horizontal"),
                                    ))
                                    .child(canvas_pill(
                                        CanvasPreviewMode::Vertical,
                                        "canvas-vertical",
                                        AppIcon::Smartphone,
                                        tr("Vertical", "Vertical"),
                                    )),
                            )
                            .child(
                                Button::new("top-settings")
                                    .ghost()
                                    .small()
                                    .icon(IconName::Settings)
                                    .tooltip(tr("Ajustes", "Settings"))
                                    .on_click(cx.listener(|this, _, _, cx| this.toggle_settings(cx))),
                            ),
                    ),
            );

        // --- Preview / Stage ---
        let preview_badge = h_flex()
            .absolute()
            .top(px(12.))
            .left(px(12.))
            .gap_1p5()
            .px_2p5()
            .py_1()
            .rounded(px(6.))
            .bg(rgba(0x0E0F13CC))
            .border_1()
            .border_color(if is_recording { palette::live() } else { theme.border })
            .text_xs()
            .font_features(tabular_figures())
            .text_color(if is_recording { palette::live() } else { theme.foreground })
            .child(
                if is_recording {
                    AppIcon::Record.icon().xsmall().text_color(palette::live())
                } else {
                    AppIcon::Monitor.icon().xsmall().text_color(theme.muted_foreground)
                },
            )
            .child(if is_recording {
                format!("REC {duration_text} · {size_text} · {fps_text}")
            } else {
                format!("{active_display} · {}", self.state.quality.short_name())
            });

        let preview_content = if let Some(preview_img) = self.preview_image.as_ref() {
            let img_el = img(preview_img.clone()).size_full().object_fit(ObjectFit::Contain);
            div()
                .relative()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(palette::stage())
                .child(match self.canvas_mode {
                    CanvasPreviewMode::Horizontal => div().size_full().child(img_el),
                    CanvasPreviewMode::Vertical => div()
                        .h_full()
                        .w(px(300.))
                        .my_2()
                        .rounded(px(8.))
                        .border_1()
                        .border_color(palette::accent().opacity(0.65))
                        .bg(rgb(0x050608))
                        .overflow_hidden()
                        .child(img_el),
                })
                .child(preview_badge)
        } else {
            v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .bg(palette::stage())
                .child(AppIcon::Monitor.icon().size(px(28.)).text_color(theme.muted_foreground))
                .child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .text_color(theme.foreground)
                        .child(format!("Preview GPU · {active_display}")),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(tr(
                            "Esperando primer frame DXGI del escritorio...",
                            "Waiting for first DXGI desktop frame...",
                        )),
                )
        };

        let settings_modal = self.show_settings.then(|| {
            let quality_option = |preset: QualityPreset, id: &'static str| {
                let selected = self.state.quality == preset;
                h_flex()
                    .id(id)
                    .w_full()
                    .px_3()
                    .py_2()
                    .justify_between()
                    .items_center()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(if selected { palette::accent() } else { theme.border })
                    .bg(if selected { palette::row_selected() } else { theme.muted })
                    .when(!locked && !selected, |el| {
                        el.cursor_pointer().hover(|s| s.bg(palette::row_hover()))
                    })
                    .when(locked, |el| el.opacity(0.6))
                    .child(
                        v_flex()
                            .child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(theme.foreground)
                                    .child(preset.short_name()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .font_features(tabular_figures())
                                    .child(preset.label()),
                            ),
                    )
                    .when(selected, |el| {
                        el.child(Icon::new(IconName::Check).small().text_color(palette::accent()))
                    })
                    .when(!locked, |el| {
                        el.on_click(cx.listener(move |this, _, _, cx| this.select_quality(preset, cx)))
                    })
            };

            let sys_device_rows = std::iter::once((
                "sys-dev-default".to_string(),
                None,
                tr("Predeterminado del sistema", "System default").to_string(),
                self.state.selected_system_device_id.is_none(),
            ))
            .chain(self.state.system_devices.iter().enumerate().map(|(i, dev)| {
                let label = if dev.is_default {
                    format!("{} ({})", dev.name, tr("predeterminado", "default"))
                } else {
                    dev.name.clone()
                };
                let selected = self.state.selected_system_device_id.as_deref() == Some(dev.id.as_str());
                (format!("sys-dev-{i}"), Some(dev.id.clone()), label, selected)
            }))
            .map(|(id, dev_id, label, selected)| {
                h_flex()
                    .id(SharedString::from(id))
                    .w_full()
                    .px_2p5()
                    .py_1p5()
                    .gap_2()
                    .justify_between()
                    .items_center()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(if selected { palette::accent() } else { theme.border })
                    .bg(if selected { palette::row_selected() } else { theme.muted })
                    .cursor_pointer()
                    .when(!selected, |el| el.hover(|s| s.bg(palette::row_hover())))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(if selected { theme.foreground } else { theme.muted_foreground })
                            .child(label),
                    )
                    .when(selected, |el| {
                        el.child(Icon::new(IconName::Check).xsmall().text_color(palette::accent()))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_system_device(dev_id.clone(), cx);
                    }))
            });

            let mic_device_rows = std::iter::once((
                "mic-dev-default".to_string(),
                None,
                tr("Predeterminado del sistema", "System default").to_string(),
                self.state.selected_mic_device_id.is_none(),
            ))
            .chain(self.state.mic_devices.iter().enumerate().map(|(i, dev)| {
                let label = if dev.is_default {
                    format!("{} ({})", dev.name, tr("predeterminado", "default"))
                } else {
                    dev.name.clone()
                };
                let selected = self.state.selected_mic_device_id.as_deref() == Some(dev.id.as_str());
                (format!("mic-dev-{i}"), Some(dev.id.clone()), label, selected)
            }))
            .map(|(id, dev_id, label, selected)| {
                h_flex()
                    .id(SharedString::from(id))
                    .w_full()
                    .px_2p5()
                    .py_1p5()
                    .gap_2()
                    .justify_between()
                    .items_center()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(if selected { palette::accent() } else { theme.border })
                    .bg(if selected { palette::row_selected() } else { theme.muted })
                    .cursor_pointer()
                    .when(!selected, |el| el.hover(|s| s.bg(palette::row_hover())))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(if selected { theme.foreground } else { theme.muted_foreground })
                            .child(label),
                    )
                    .when(selected, |el| {
                        el.child(Icon::new(IconName::Check).xsmall().text_color(palette::accent()))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_mic_device(dev_id.clone(), cx);
                    }))
            });

            let output_dir_for_open = self.state.output_dir.clone();

            div()
                .id("settings-backdrop")
                .absolute()
                .inset_0()
                .bg(rgba(0x050609B8))
                .flex()
                .items_center()
                .justify_center()
                .p_6()
                .on_click(cx.listener(|this, _, _, cx| this.toggle_settings(cx)))
                .child(
                    v_flex()
                        .id("settings-modal-card")
                        .w(px(540.))
                        .max_h(px(640.))
                        .rounded(theme.radius_lg)
                        .bg(theme.popover)
                        .border_1()
                        .border_color(theme.border)
                        .shadow_lg()
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(
                            h_flex()
                                .flex_none()
                                .px_4()
                                .py_3()
                                .justify_between()
                                .items_center()
                                .border_b_1()
                                .border_color(theme.border)
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(Icon::new(IconName::Settings).small().text_color(palette::accent()))
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_semibold()
                                                .text_color(theme.foreground)
                                                .child(tr("Ajustes de Midulive", "Midulive settings")),
                                        ),
                                )
                                .child(
                                    Button::new("close-settings")
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Close)
                                        .tooltip(tr("Cerrar ajustes", "Close settings"))
                                        .on_click(cx.listener(|this, _, _, cx| this.toggle_settings(cx))),
                                ),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_h_0()
                                .overflow_y_scrollbar()
                                .p_4()
                                .gap_4()
                                // 1. Preset de calidad
                                .child(
                                    v_flex()
                                        .gap_2()
                                        .child(
                                            h_flex()
                                                .justify_between()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_semibold()
                                                        .text_color(theme.muted_foreground)
                                                        .child(tr("CALIDAD DE VÍDEO", "VIDEO QUALITY")),
                                                )
                                                .when(locked, |el| {
                                                    el.child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(palette::warn())
                                                            .child(tr(
                                                                "Bloqueado al grabar",
                                                                "Locked while recording",
                                                            )),
                                                    )
                                                }),
                                        )
                                        .child(
                                            h_flex()
                                                .gap_2()
                                                .child(div().flex_1().child(quality_option(
                                                    QualityPreset::P1080_60,
                                                    "settings-q-1080-60",
                                                )))
                                                .child(div().flex_1().child(quality_option(
                                                    QualityPreset::P1080_30,
                                                    "settings-q-1080-30",
                                                ))),
                                        )
                                        .child(
                                            h_flex()
                                                .gap_2()
                                                .child(div().flex_1().child(quality_option(
                                                    QualityPreset::P720_60,
                                                    "settings-q-720-60",
                                                )))
                                                .child(div().flex_1().child(quality_option(
                                                    QualityPreset::P720_30,
                                                    "settings-q-720-30",
                                                ))),
                                        ),
                                )
                                .child(div().h(px(1.)).bg(theme.border))
                                // 2. Carpeta de salida
                                .child(
                                    v_flex()
                                        .gap_2()
                                        .child(
                                            h_flex()
                                                .justify_between()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_semibold()
                                                        .text_color(theme.muted_foreground)
                                                        .child(tr("CARPETA DE SALIDA", "OUTPUT FOLDER")),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.muted_foreground)
                                                        .font_features(tabular_figures())
                                                        .child(format!(
                                                            "{}: {}",
                                                            tr("Libre", "Free"),
                                                            format_free_gb(self.state.free_space_bytes)
                                                        )),
                                                ),
                                        )
                                        .child(
                                            h_flex()
                                                .gap_2()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .px_2p5()
                                                        .py_1p5()
                                                        .rounded(theme.radius)
                                                        .bg(theme.muted)
                                                        .border_1()
                                                        .border_color(theme.border)
                                                        .text_xs()
                                                        .text_color(theme.foreground)
                                                        .truncate()
                                                        .child(self.state.output_dir.clone()),
                                                )
                                                .child(
                                                    Button::new("settings-browse-dir")
                                                        .outline()
                                                        .xsmall()
                                                        .disabled(locked)
                                                        .label(tr("Cambiar...", "Browse..."))
                                                        .on_click(cx.listener(|this, _, window, cx| {
                                                            this.browse_output_dir(window, cx);
                                                        })),
                                                )
                                                .child(
                                                    Button::new("settings-open-dir")
                                                        .ghost()
                                                        .xsmall()
                                                        .label(tr("Abrir", "Open"))
                                                        .on_click(move |_, _, _| {
                                                            open_folder_in_explorer(&output_dir_for_open);
                                                        }),
                                                ),
                                        ),
                                )
                                .child(div().h(px(1.)).bg(theme.border))
                                // 3. Dispositivos de audio (WASAPI)
                                .child(
                                    v_flex()
                                        .gap_2()
                                        .child(
                                            h_flex()
                                                .justify_between()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_semibold()
                                                        .text_color(theme.muted_foreground)
                                                        .child(tr(
                                                            "DISPOSITIVOS DE AUDIO (WASAPI)",
                                                            "AUDIO DEVICES (WASAPI)",
                                                        )),
                                                )
                                                .child(
                                                    Button::new("settings-refresh-audio")
                                                        .ghost()
                                                        .xsmall()
                                                        .icon(AppIcon::RotateCcw.icon())
                                                        .label(tr("Actualizar", "Refresh"))
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.refresh_audio_devices(cx);
                                                        })),
                                                ),
                                        )
                                        .child(
                                            v_flex()
                                                .gap_1()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.foreground)
                                                        .child(tr("Audio del sistema (loopback)", "System audio (loopback)")),
                                                )
                                                .children(sys_device_rows),
                                        )
                                        .child(
                                            v_flex()
                                                .gap_1()
                                                .pt_1()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.foreground)
                                                        .child(tr("Micrófono", "Microphone")),
                                                )
                                                .children(mic_device_rows),
                                        ),
                                )
                                .child(div().h(px(1.)).bg(theme.border))
                                // 4. Filtro de voz (VoiceChain)
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .gap_3()
                                        .child(
                                            v_flex()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_semibold()
                                                        .text_color(theme.foreground)
                                                        .child(tr(
                                                            "Filtro de voz (VoiceChain)",
                                                            "Voice filter (VoiceChain)",
                                                        )),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.muted_foreground)
                                                        .child(tr(
                                                            "Filtro paso alto + compresor + puerta de ruido en el micrófono",
                                                            "High-pass filter + compressor + noise gate on microphone",
                                                        )),
                                                ),
                                        )
                                        .child(
                                            Button::new("toggle-voice-proc")
                                                .small()
                                                .map(|b| {
                                                    if self.state.voice_processing {
                                                        b.primary()
                                                    } else {
                                                        b.outline()
                                                    }
                                                })
                                                .label(if self.state.voice_processing {
                                                    tr("Activo", "On")
                                                } else {
                                                    tr("Desactivado", "Off")
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.toggle_voice_processing(cx);
                                                })),
                                        ),
                                ),
                        )
                        .child(
                            h_flex()
                                .flex_none()
                                .px_4()
                                .py_2p5()
                                .justify_end()
                                .border_t_1()
                                .border_color(theme.border)
                                .child(
                                    Button::new("settings-done")
                                        .primary()
                                        .small()
                                        .label(tr("Listo", "Done"))
                                        .on_click(cx.listener(|this, _, _, cx| this.toggle_settings(cx))),
                                ),
                        ),
                )
        });

        // --- Columna 1: ESCENAS ---
        let scenes_panel = dock_panel(
            "Escenas",
            "Scenes",
            h_flex()
                .gap_0p5()
                .child(
                    Button::new("scene-add")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Plus)
                        .disabled(true)
                        .tooltip(tr(
                            "Próximamente: múltiples escenas (Fase 4)",
                            "Coming soon: multiple scenes (Phase 4)",
                        )),
                ),
            v_flex()
                .size_full()
                .p_1p5()
                .gap_1()
                .child(
                    h_flex()
                        .h(px(30.))
                        .px_2()
                        .gap_2()
                        .items_center()
                        .rounded(theme.radius)
                        .bg(palette::row_selected())
                        .child(div().size(px(6.)).rounded_full().bg(palette::accent()))
                        .child(div().flex_1().min_w_0().truncate().text_sm().text_color(theme.foreground).child(scene_name))
                        .child(AppIcon::Layers.icon().xsmall().text_color(theme.muted_foreground)),
                ),
            &theme,
        );

        // --- Columna 2: FUENTES ---
        let transform = self.state.capture_transform;
        let scale_pct = (transform.scale * 100.0).round() as i32;
        let offset_x_pct = (transform.offset_x * 100.0).round() as i32;
        let offset_y_pct = (transform.offset_y * 100.0).round() as i32;
        let transform_is_default = transform.is_default();

        let scale_mode_pill = |mode: CaptureScaleMode, id: &'static str, label: &'static str| {
            let selected = transform.mode == mode;
            div()
                .id(id)
                .flex_1()
                .h(px(24.))
                .px_2()
                .rounded(theme.radius)
                .border_1()
                .border_color(if selected { palette::accent() } else { theme.border })
                .bg(if selected { palette::row_selected() } else { theme.muted })
                .cursor_pointer()
                .when(!selected, |el| el.hover(|s| s.bg(palette::row_hover())))
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .font_medium()
                .text_color(if selected { theme.foreground } else { theme.muted_foreground })
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| this.set_capture_scale_mode(mode, cx)))
        };

        let sources_panel = dock_panel(
            "Fuentes",
            "Sources",
            h_flex().gap_0p5().child(
                Button::new("cycle-display-top")
                    .ghost()
                    .xsmall()
                    .icon(AppIcon::Monitor.icon())
                    .disabled(locked || self.state.displays.len() <= 1)
                    .tooltip(tr("Cambiar monitor", "Switch display"))
                    .on_click(cx.listener(|this, _, _, cx| this.cycle_display(cx))),
            ),
            v_flex()
                .size_full()
                .overflow_y_scrollbar()
                .p_1p5()
                .gap_1p5()
                .child(
                    h_flex()
                        .h(px(30.))
                        .px_2()
                        .gap_2()
                        .items_center()
                        .rounded(theme.radius)
                        .bg(palette::row_selected())
                        .child(AppIcon::Monitor.icon().small().text_color(palette::accent()))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_sm()
                                .text_color(theme.foreground)
                                .child(active_display.clone()),
                        )
                        .child(Icon::new(IconName::Eye).xsmall().text_color(theme.muted_foreground)),
                )
                .when(self.state.displays.len() > 1, |el| {
                    el.child(
                        Button::new("cycle-display")
                            .outline()
                            .xsmall()
                            .w_full()
                            .icon(AppIcon::MonitorUp.icon())
                            .disabled(locked)
                            .label(tr("Cambiar monitor", "Switch display"))
                            .on_click(cx.listener(|this, _, _, cx| this.cycle_display(cx))),
                    )
                })
                .child(div().h(px(1.)).mx_1().bg(theme.border))
                .child(
                    v_flex()
                        .px_1()
                        .gap_1p5()
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(theme.muted_foreground)
                                        .child(tr("Encuadre", "Framing")),
                                )
                                .child(
                                    Button::new("reset-capture-transform")
                                        .ghost()
                                        .xsmall()
                                        .disabled(transform_is_default)
                                        .icon(AppIcon::RotateCcw.icon())
                                        .label(tr("Reset", "Reset"))
                                        .tooltip(tr(
                                            "Restablecer encuadre (Fit · 100% · 0,0)",
                                            "Reset framing (Fit · 100% · 0,0)",
                                        ))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.reset_capture_transform(window, cx);
                                        })),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_1p5()
                                .child(scale_mode_pill(
                                    CaptureScaleMode::Fit,
                                    "capture-mode-fit",
                                    tr("Fit (Ajustar)", "Fit"),
                                ))
                                .child(scale_mode_pill(
                                    CaptureScaleMode::Fill,
                                    "capture-mode-fill",
                                    tr("Fill (Rellenar)", "Fill"),
                                )),
                        )
                        .child(
                            v_flex()
                                .gap_0p5()
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .text_xs()
                                        .child(div().text_color(theme.muted_foreground).child(tr("Escala", "Scale")))
                                        .child(
                                            div()
                                                .text_color(theme.foreground)
                                                .font_features(tabular_figures())
                                                .child(format!("{scale_pct}%")),
                                        ),
                                )
                                .child(Slider::new(&self.scale_slider)),
                        )
                        .child(
                            v_flex()
                                .gap_0p5()
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .text_xs()
                                        .child(div().text_color(theme.muted_foreground).child(tr("Posición X", "Position X")))
                                        .child(
                                            div()
                                                .text_color(theme.foreground)
                                                .font_features(tabular_figures())
                                                .child(format!("{offset_x_pct:+}%")),
                                        ),
                                )
                                .child(Slider::new(&self.offset_x_slider)),
                        )
                        .child(
                            v_flex()
                                .gap_0p5()
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .text_xs()
                                        .child(div().text_color(theme.muted_foreground).child(tr("Posición Y", "Position Y")))
                                        .child(
                                            div()
                                                .text_color(theme.foreground)
                                                .font_features(tabular_figures())
                                                .child(format!("{offset_y_pct:+}%")),
                                        ),
                                )
                                .child(Slider::new(&self.offset_y_slider)),
                        ),
                )
                .child(
                    h_flex()
                        .px_2()
                        .gap_1p5()
                        .items_center()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(div().size(px(5.)).rounded_full().bg(palette::ok()))
                        .child(format!(
                            "{}: {} (DXGI)",
                            tr("Monitores", "Displays"),
                            self.state.displays.len().max(1)
                        )),
                ),
            &theme,
        );

        // --- Columna 3: MEZCLADOR DE AUDIO ---
        let mic_muted = !self.state.mic_enabled;
        let sys_muted = !self.state.system_audio_enabled;
        let mic_db_text = format_gain_db(self.state.mic_gain);
        let sys_db_text = format_gain_db(self.state.system_gain);

        let mic_device_name = self.state.selected_mic_device_label();
        let sys_device_name = self.state.selected_system_device_label();

        let mixer_body = v_flex()
            .size_full()
            .overflow_y_scrollbar()
            // Micrófono
            .child(
                v_flex()
                    .gap_1p5()
                    .px_3()
                    .py_2()
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .min_w_0()
                                    .child(div().text_sm().text_color(theme.foreground).child(tr("Micrófono", "Microphone")))
                                    .when(mic_muted, |el| {
                                        el.child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(tr("silenciado", "muted")),
                                        )
                                    })
                                    .when(!mic_muted && self.state.mic_clipping, |el| {
                                        el.child(
                                            div()
                                                .text_xs()
                                                .text_color(palette::live())
                                                .child(tr("satura", "clipping")),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .font_features(tabular_figures())
                                    .child(mic_db_text),
                            ),
                    )
                    .child(
                        div()
                            .id("mixer-mic-device")
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .truncate()
                            .cursor_pointer()
                            .hover(|s| s.text_color(theme.foreground))
                            .child(mic_device_name)
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_settings(cx))),
                    )
                    .child(stereo_vu_meter([self.meter_db[0], self.meter_db[1]], !mic_muted, &theme))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Button::new("mute-mic")
                                    .ghost()
                                    .xsmall()
                                    .icon(if mic_muted {
                                        AppIcon::MicOff.icon()
                                    } else {
                                        Icon::new(IconName::Mic)
                                    })
                                    .when(mic_muted, |b| b.text_color(palette::live()))
                                    .tooltip(if mic_muted {
                                        tr("Activar micrófono", "Unmute microphone")
                                    } else {
                                        tr("Silenciar micrófono", "Mute microphone")
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| this.toggle_mic(cx))),
                            )
                            .child(div().flex_1().child(Slider::new(&self.mic_slider))),
                    ),
            )
            .child(div().h(px(1.)).mx_3().bg(theme.border))
            // Audio del sistema
            .child(
                v_flex()
                    .gap_1p5()
                    .px_3()
                    .py_2()
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(theme.foreground)
                                            .child(tr("Audio del sistema", "System audio")),
                                    )
                                    .when(sys_muted, |el| {
                                        el.child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(tr("silenciado", "muted")),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .font_features(tabular_figures())
                                    .child(sys_db_text),
                            ),
                    )
                    .child(
                        div()
                            .id("mixer-sys-device")
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .truncate()
                            .cursor_pointer()
                            .hover(|s| s.text_color(theme.foreground))
                            .child(sys_device_name)
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_settings(cx))),
                    )
                    .child(stereo_vu_meter([self.meter_db[2], self.meter_db[3]], !sys_muted, &theme))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Button::new("mute-system")
                                    .ghost()
                                    .xsmall()
                                    .icon(if sys_muted {
                                        AppIcon::VolumeOff.icon()
                                    } else {
                                        AppIcon::Volume.icon()
                                    })
                                    .when(sys_muted, |b| b.text_color(palette::live()))
                                    .tooltip(if sys_muted {
                                        tr("Activar audio del sistema", "Unmute system audio")
                                    } else {
                                        tr("Silenciar audio del sistema", "Mute system audio")
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| this.toggle_system_audio(cx))),
                            )
                            .child(div().flex_1().child(Slider::new(&self.system_slider))),
                    ),
            )
            .child(div().h(px(1.)).mx_3().bg(theme.border))
            // Salida (máster)
            .child(
                v_flex()
                    .gap_1p5()
                    .px_3()
                    .py_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(tr("Salida (máster)", "Output (master)")),
                    )
                    .child(stereo_vu_meter([self.meter_db[4], self.meter_db[5]], true, &theme)),
            );

        let mixer_panel = dock_panel("Mezclador de audio", "Audio mixer", div(), mixer_body, &theme);

        // --- Columna 4: DESTINOS / CALIDAD ---
        let quality_pill = |preset: QualityPreset, id: &'static str| {
            let selected = self.state.quality == preset;
            div()
                .id(id)
                .flex_1()
                .h(px(26.))
                .px_2()
                .rounded(theme.radius)
                .border_1()
                .border_color(if selected { palette::accent() } else { theme.border })
                .bg(if selected { palette::row_selected() } else { theme.muted })
                .when(!locked && !selected, |el| {
                    el.cursor_pointer().hover(|s| s.bg(palette::row_hover()))
                })
                .when(locked, |el| el.opacity(0.6))
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .font_medium()
                .font_features(tabular_figures())
                .text_color(if selected { theme.foreground } else { theme.muted_foreground })
                .child(preset.short_name())
                .when(!locked, |el| {
                    el.on_click(cx.listener(move |this, _, _, cx| this.select_quality(preset, cx)))
                })
        };

        let dest_quality_body = v_flex()
            .size_full()
            .px_3()
            .py_1p5()
            .gap_2()
            .overflow_y_scrollbar()
            .child(
                v_flex()
                    .gap_1p5()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(quality_pill(QualityPreset::P1080_60, "q-1080-60"))
                            .child(quality_pill(QualityPreset::P1080_30, "q-1080-30")),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(quality_pill(QualityPreset::P720_60, "q-720-60"))
                            .child(quality_pill(QualityPreset::P720_30, "q-720-30")),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .font_features(tabular_figures())
                    .child(self.state.quality.summary()),
            )
            .child(div().h(px(1.)).bg(theme.border))
            .child({
                let dir_to_open = self.state.output_dir.clone();
                h_flex()
                    .id("open-record-folder")
                    .gap_2()
                    .items_center()
                    .px_2()
                    .py_1p5()
                    .rounded(theme.radius)
                    .bg(theme.muted)
                    .border_1()
                    .border_color(theme.border)
                    .cursor_pointer()
                    .hover(|s| s.bg(palette::row_hover()))
                    .on_click(move |_, _, _| open_folder_in_explorer(&dir_to_open))
                    .child(AppIcon::Film.icon().small().text_color(palette::accent()))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_xs()
                                    .font_medium()
                                    .text_color(theme.foreground)
                                    .child(tr("Grabación local MP4", "Local MP4 recording")),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .truncate()
                                    .child(self.state.output_dir.clone()),
                            ),
                    )
            })
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .opacity(0.65)
                    .child(img("midulive/platforms/youtube.svg").size(px(14.)))
                    .child(img("midulive/platforms/twitch.svg").size(px(14.)))
                    .child(img("midulive/platforms/kick.svg").size(px(14.)))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(tr("Multistream (próximamente)", "Multistream (coming soon)")),
                    ),
            );

        let dest_quality_panel =
            dock_panel("Destinos / Calidad", "Destinations / Quality", div(), dest_quality_body, &theme);

        // --- Columna 5: CONTROLES ---
        let stream_btn = Button::new("toggle-stream")
            .w_full()
            .outline()
            .disabled(true)
            .icon(AppIcon::Radio.icon())
            .label(tr("Transmisión (próximamente)", "Streaming (coming soon)"))
            .tooltip(tr(
                "Próximamente: multistream RTMP en Fase 4 (Hito 5.1)",
                "Coming soon: RTMP multistream in Phase 4 (Milestone 5.1)",
            ));

        let record_btn = if is_recording {
            Button::new("toggle-record")
                .w_full()
                .danger()
                .icon(Icon::new(IconName::Square))
                .label(tr("Detener grabación", "Stop recording"))
        } else if is_stopping {
            Button::new("toggle-record")
                .w_full()
                .outline()
                .disabled(true)
                .icon(AppIcon::Record.icon())
                .label(tr("Deteniendo...", "Stopping..."))
        } else {
            Button::new("toggle-record")
                .w_full()
                .primary()
                .icon(AppIcon::Record.icon())
                .label(tr("Iniciar grabación", "Start recording"))
        }
        .on_click(cx.listener(|this, _, _, cx| this.toggle_recording(cx)));

        let controls_body = v_flex()
            .size_full()
            .p_3()
            .gap_2()
            .child(record_btn)
            .child(stream_btn)
            .child(div().flex_1())
            .child(
                div()
                    .w_full()
                    .text_center()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .font_features(tabular_figures())
                    .child(self.state.quality.summary()),
            )
            .child(
                Button::new("controls-settings")
                    .ghost()
                    .small()
                    .w_full()
                    .icon(IconName::Settings)
                    .label(tr("Ajustes", "Settings"))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_settings(cx))),
            );

        let controls_panel = dock_panel("Controles", "Controls", div(), controls_body, &theme);

        // --- Barra de estado inferior ---
        let status_item = |icon: Icon, text: AnyElement, color: Hsla| {
            h_flex()
                .gap_1p5()
                .items_center()
                .text_color(color)
                .child(icon.xsmall())
                .child(text)
        };

        let status_left = if let Some(err) = self.state.last_error.as_ref() {
            status_item(
                Icon::new(IconName::TriangleAlert),
                div().child(format!("Error: {err}")).into_any_element(),
                palette::live(),
            )
        } else if is_recording {
            status_item(
                AppIcon::Record.icon(),
                steady(
                    format!("REC {duration_text} · {size_text}"),
                    "REC 00:00:00 · 000.0 MB",
                )
                .into_any_element(),
                palette::live(),
            )
        } else if is_stopping {
            status_item(
                AppIcon::Film.icon(),
                div()
                    .child(tr("Finalizando archivo MP4...", "Finalizing MP4 file..."))
                    .into_any_element(),
                palette::accent(),
            )
        } else if let Some(mp4) = self.state.last_mp4_path.as_ref() {
            let name = mp4
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("Midulive.mp4");
            status_item(
                AppIcon::BadgeCheck.icon(),
                div()
                    .child(format!("{}: {name}", tr("Guardado", "Saved")))
                    .into_any_element(),
                palette::ok(),
            )
        } else {
            status_item(
                AppIcon::Radio.icon(),
                div().child(tr("Listo", "Ready")).into_any_element(),
                theme.muted_foreground,
            )
        };

        let status_bar = h_flex()
            .flex_none()
            .h(px(STATUS_HEIGHT))
            .w_full()
            .px_3()
            .gap_4()
            .items_center()
            .bg(theme.title_bar)
            .border_t_1()
            .border_color(theme.border)
            .text_xs()
            .font_features(tabular_figures())
            .child(status_left)
            .child(div().flex_1())
            .child(status_item(
                AppIcon::Film.icon(),
                steady(fps_text, "00.0 fps").into_any_element(),
                theme.muted_foreground,
            ))
            .child(status_item(
                Icon::new(IconName::Cpu),
                div().child(self.state.gpu_name.clone()).into_any_element(),
                theme.muted_foreground,
            ))
            .child(status_item(
                Icon::new(IconName::MemoryStick),
                steady(format_free_gb(self.state.free_space_bytes), "000.0 GB").into_any_element(),
                theme.muted_foreground,
            ));

        // --- Composición raíz ---
        v_flex()
            .relative()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .text_size(px(13.))
            .child(top_bar)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .p_4()
                    .flex()
                    .items_center()
                    .justify_center()
                    .overflow_hidden()
                    .child(
                        div()
                            .size_full()
                            .rounded(theme.radius_lg)
                            .bg(palette::stage())
                            .border_1()
                            .border_color(if is_recording { palette::live() } else { theme.border })
                            .overflow_hidden()
                            .child(preview_content),
                    ),
            )
            .child(
                h_flex()
                    .flex_none()
                    .h(px(DOCK_HEIGHT))
                    .w_full()
                    .bg(palette::panel())
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .w(px(176.))
                            .h_full()
                            .border_r_1()
                            .border_color(theme.border)
                            .child(scenes_panel),
                    )
                    .child(
                        div()
                            .w(px(268.))
                            .h_full()
                            .border_r_1()
                            .border_color(theme.border)
                            .child(sources_panel),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(240.))
                            .h_full()
                            .border_r_1()
                            .border_color(theme.border)
                            .child(mixer_panel),
                    )
                    .child(
                        div()
                            .w(px(252.))
                            .h_full()
                            .border_r_1()
                            .border_color(theme.border)
                            .child(dest_quality_panel),
                    )
                    .child(div().w(px(232.)).h_full().child(controls_panel)),
            )
            .child(status_bar)
            .children(settings_modal)
    }
}

fn apply_midulive_theme(cx: &mut App) {
    Theme::change(ThemeMode::Dark, None, cx);
    Theme::update(cx, |t| {
        t.background = rgb(0x0E0F13).into();
        t.foreground = rgb(0xE6E8EE).into();
        t.border = rgb(0x24272F).into();
        t.input = rgb(0x2C303A).into();
        t.muted = rgb(0x1C1F26).into();
        t.muted_foreground = rgb(0x8B93A7).into();
        t.primary = palette::accent();
        t.primary_hover = rgb(0x8F81FF).into();
        t.primary_active = rgb(0x6A5AF0).into();
        t.primary_foreground = rgb(0xFFFFFF).into();
        t.ring = palette::accent();
        t.button_primary = palette::accent();
        t.button_primary_hover = rgb(0x8F81FF).into();
        t.button_primary_active = rgb(0x6A5AF0).into();
        t.button_primary_foreground = rgb(0xFFFFFF).into();
        t.button_danger = palette::live();
        t.button_danger_hover = rgb(0xFF5A6A).into();
        t.button_danger_active = rgb(0xE5303F).into();
        t.button_danger_foreground = rgb(0xFFFFFF).into();
        t.secondary = rgb(0x1F232B).into();
        t.secondary_hover = rgb(0x272C36).into();
        t.secondary_active = rgb(0x2E3440).into();
        t.popover = rgb(0x181B21).into();
        t.title_bar = rgb(0x111318).into();
        t.title_bar_border = rgb(0x24272F).into();
        t.danger = palette::live();
        t.danger_hover = rgb(0xFF5A6A).into();
        t.danger_active = rgb(0xE5303F).into();
        t.slider_bar = palette::accent();
        t.radius = px(6.);
        t.radius_lg = px(10.);
        t.font_size = px(13.);
    });
}

#[allow(dead_code)]
pub fn run() {
    run_with_options(false);
}

pub fn run_with_options(force_mic: bool) {
    gpui_kit::application()
        .with_assets(AppAssets)
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            apply_midulive_theme(cx);
            let bounds = Bounds::centered(None, size(px(1320.), px(860.)), cx);
            let opened = gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(1040.), px(640.))),
                    titlebar: Some(TitleBar::title_bar_options()),
                    ..TitleBar::window_options()
                },
                cx,
                |window, cx| cx.new(|cx| MiduliveWindowsShell::new(force_mic, window, cx)),
            );
            if let Err(error) = opened {
                eprintln!("Could not open GPUI window: {error:#}");
                cx.quit();
                return;
            }
            cx.activate(true);
        });
}

#[cfg(test)]
mod tests {
    use super::{
        AppAssets, AppIcon, AssetSource, AudioDeviceInfo, AudioFlow, CaptureScaleMode,
        CaptureTransform, DisplayInfo, FLOOR_DB, GpuiRecorderState, MIN_START_FREE_BYTES,
        MixerPeaks, PREVIEW_HEIGHT, PREVIEW_WIDTH, PathBuf, QualityPreset, RecordingPhase,
        compute_meter_peaks, follow_db, format_duration_hms, format_gain_db, format_megabytes,
        hold_db, meter_fraction, meter_segments, palette, peak_ratio, to_db,
    };

    fn sample_displays() -> Vec<DisplayInfo> {
        vec![
            DisplayInfo {
                index: 0,
                name: r"\\.\DISPLAY1".to_string(),
                width: 1920,
                height: 1080,
                x: 0,
                y: 0,
                primary: true,
                attached_to_desktop: true,
            },
            DisplayInfo {
                index: 1,
                name: r"\\.\DISPLAY2".to_string(),
                width: 2560,
                height: 1440,
                x: 1920,
                y: 0,
                primary: false,
                attached_to_desktop: true,
            },
        ]
    }

    #[test]
    fn quality_presets_have_expected_dimensions_fps_and_bitrates() {
        assert_eq!(
            (
                QualityPreset::P1080_60.width(),
                QualityPreset::P1080_60.height(),
                QualityPreset::P1080_60.fps(),
                QualityPreset::P1080_60.video_bitrate_kbps(),
                QualityPreset::P1080_60.video_bitrate_bps(),
                QualityPreset::P1080_60.audio_bitrate_kbps(),
            ),
            (1920, 1080, 60, 8000, 8_000_000, 160)
        );
        assert_eq!(
            (
                QualityPreset::P1080_30.width(),
                QualityPreset::P1080_30.height(),
                QualityPreset::P1080_30.fps(),
                QualityPreset::P1080_30.video_bitrate_kbps(),
            ),
            (1920, 1080, 30, 6000)
        );
        assert_eq!(
            (
                QualityPreset::P720_60.width(),
                QualityPreset::P720_60.height(),
                QualityPreset::P720_60.fps(),
                QualityPreset::P720_60.video_bitrate_kbps(),
            ),
            (1280, 720, 60, 5000)
        );
        assert_eq!(
            (
                QualityPreset::P720_30.width(),
                QualityPreset::P720_30.height(),
                QualityPreset::P720_30.fps(),
                QualityPreset::P720_30.video_bitrate_kbps(),
            ),
            (1280, 720, 30, 4000)
        );
    }

    #[test]
    fn quality_preset_cycles_through_all_four_variants() {
        let mut q = QualityPreset::P1080_60;
        q = q.next();
        assert_eq!(q, QualityPreset::P1080_30);
        q = q.next();
        assert_eq!(q, QualityPreset::P720_60);
        q = q.next();
        assert_eq!(q, QualityPreset::P720_30);
        q = q.next();
        assert_eq!(q, QualityPreset::P1080_60);
    }

    #[test]
    fn recording_state_machine_enforces_transitions_and_locks_capture_settings() {
        let mut st = GpuiRecorderState::new(
            "Test GPU".to_string(),
            sample_displays(),
            "C:\\Videos".to_string(),
            Some(MIN_START_FREE_BYTES * 2),
            true,
            true,
        );
        assert_eq!(st.phase, RecordingPhase::Idle);
        assert!(st.can_change_capture_settings());
        assert_eq!(st.selected_display_index(), 0);

        // Idle allows cycling quality and display.
        assert_eq!(st.cycle_quality(), Some(QualityPreset::P1080_30));
        assert_eq!(st.cycle_display(), Some(1));
        assert_eq!(st.selected_display_index(), 1);

        // Stopping while idle must fail.
        assert!(st.begin_stopping().is_err());

        // Start recording locks quality and display changes.
        st.begin_recording().expect("should start recording");
        assert_eq!(st.phase, RecordingPhase::Recording);
        assert!(!st.can_change_capture_settings());
        assert_eq!(st.cycle_quality(), None);
        assert_eq!(st.cycle_display(), None);
        assert!(st.begin_recording().is_err());

        // Audio toggles remain allowed during recording.
        st.set_system_audio_enabled(false);
        st.set_mic_enabled(false);
        assert!(!st.system_audio_enabled);
        assert!(!st.mic_enabled);

        // Stop -> Stopping -> Idle with saved MP4 path.
        st.begin_stopping().expect("should enter stopping");
        assert_eq!(st.phase, RecordingPhase::Stopping);
        let saved = PathBuf::from(r"C:\Videos\Midulive 2026.mp4");
        st.finish_recording(saved.clone(), Some(MIN_START_FREE_BYTES));
        assert_eq!(st.phase, RecordingPhase::Idle);
        assert_eq!(st.last_mp4_path, Some(saved));
        assert_eq!(st.last_error, None);
        assert!(st.can_change_capture_settings());
    }

    #[test]
    fn begin_recording_rejects_low_disk_space_and_empty_dir() {
        let mut low_disk = GpuiRecorderState::new(
            "Test GPU".to_string(),
            sample_displays(),
            "C:\\Videos".to_string(),
            Some(MIN_START_FREE_BYTES - 1),
            true,
            false,
        );
        assert!(low_disk.begin_recording().is_err());
        assert_eq!(low_disk.phase, RecordingPhase::Idle);

        let mut empty_dir = GpuiRecorderState::new(
            "Test GPU".to_string(),
            sample_displays(),
            "   ".to_string(),
            Some(MIN_START_FREE_BYTES * 4),
            true,
            false,
        );
        assert!(empty_dir.begin_recording().is_err());
        assert_eq!(empty_dir.phase, RecordingPhase::Idle);

        empty_dir.fail_to_idle("simulated encoder error".to_string());
        assert_eq!(empty_dir.phase, RecordingPhase::Idle);
        assert_eq!(
            empty_dir.last_error.as_deref(),
            Some("simulated encoder error")
        );
    }

    #[test]
    fn formatting_and_peak_helpers_handle_edge_cases() {
        assert_eq!(format_duration_hms(0), "00:00:00");
        assert_eq!(format_duration_hms(65), "00:01:05");
        assert_eq!(format_duration_hms(3661), "01:01:01");

        assert_eq!(format_megabytes(0), "0.0 MB");
        assert_eq!(format_megabytes(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(format_megabytes(1_572_864), "1.5 MB");

        assert_eq!(peak_ratio(-0.5), 0.0);
        assert_eq!(peak_ratio(0.42), 0.42);
        assert_eq!(peak_ratio(1.8), 1.0);
        assert_eq!(peak_ratio(f32::NAN), 0.0);
        assert_eq!(peak_ratio(f32::INFINITY), 0.0);
    }

    #[test]
    fn app_assets_loads_embedded_midulive_svg_icons_and_platform_logos() {
        let assets = AppAssets;
        for icon in [
            AppIcon::Monitor,
            AppIcon::Smartphone,
            AppIcon::Volume,
            AppIcon::VolumeOff,
            AppIcon::MicOff,
            AppIcon::Record,
            AppIcon::Radio,
            AppIcon::Layers,
            AppIcon::Film,
            AppIcon::BadgeCheck,
        ] {
            let bytes = assets
                .load(icon.path())
                .expect("asset load should not error")
                .expect("embedded icon should exist");
            let svg = std::str::from_utf8(&bytes).expect("icon should be valid utf-8 svg");
            assert!(svg.contains("<svg"), "{} must contain <svg", icon.path());
        }

        for logo in [
            "midulive/platforms/youtube.svg",
            "midulive/platforms/twitch.svg",
            "midulive/platforms/kick.svg",
        ] {
            let bytes = assets
                .load(logo)
                .expect("logo load should not error")
                .expect("embedded platform logo should exist");
            let svg = std::str::from_utf8(&bytes).expect("logo should be valid utf-8 svg");
            assert!(svg.contains("<svg"), "{logo} must contain <svg");
        }
    }

    #[test]
    fn gain_db_formatting_and_state_clamping_work() {
        assert_eq!(format_gain_db(0.0), "-∞ dB");
        assert_eq!(format_gain_db(0.0005), "-∞ dB");
        assert_eq!(format_gain_db(f32::NAN), "-∞ dB");
        assert_eq!(format_gain_db(1.0), "+0.0 dB");
        assert_eq!(format_gain_db(0.5), "-6.0 dB");
        assert_eq!(format_gain_db(1.5), "+3.5 dB");

        let mut st = GpuiRecorderState::new(
            "Test GPU".to_string(),
            sample_displays(),
            "C:\\Videos".to_string(),
            Some(MIN_START_FREE_BYTES * 2),
            true,
            true,
        );
        st.set_system_gain(2.5);
        st.set_mic_gain(-0.2);
        assert_eq!(st.system_gain, 1.5);
        assert_eq!(st.mic_gain, 0.0);
        st.set_mic_gain(f32::NAN);
        assert_eq!(st.mic_gain, 1.0);

        assert_eq!(st.set_quality(QualityPreset::P720_60), Some(QualityPreset::P720_60));
        assert_eq!(st.set_quality(QualityPreset::P720_60), None);
        assert_eq!(st.quality.short_name(), "720p60");
    }

    #[test]
    fn gradient_vu_meter_segments_and_smoothing_match_midulive_scale() {
        assert_eq!(to_db(0.0), FLOOR_DB);
        assert!((to_db(1.0) - 0.0).abs() < 1e-4);
        assert_eq!(meter_fraction(FLOOR_DB), 0.0);
        assert_eq!(meter_fraction(0.0), 1.0);
        assert!((meter_fraction(-30.0) - 0.5).abs() < 1e-6);

        assert!(meter_segments(FLOOR_DB).is_empty());
        let low = meter_segments(-30.0);
        assert_eq!(low.len(), 1);
        assert_eq!((low[0].1, low[0].2), (palette::ok(), palette::ok()));

        let full = meter_segments(0.0);
        assert_eq!(full.len(), 4);
        assert_eq!(full[3].2, palette::live());
        let total_w: f32 = full.iter().map(|s| s.0).sum();
        assert!((total_w - 1.0).abs() < 1e-5);

        // Hold rises immediately and decays smoothly.
        let dt = 1.0 / 60.0;
        let held = hold_db(FLOOR_DB, -3.0, dt);
        assert_eq!(held, -3.0);
        let decayed = hold_db(held, FLOOR_DB, dt);
        assert!(decayed < held && decayed > -4.0);
        let shown = follow_db(FLOOR_DB, held, dt);
        assert!(shown > FLOOR_DB && shown < held);
    }

    #[test]
    fn live_idle_meter_peaks_and_audio_device_selection_work() {
        assert_eq!((PREVIEW_WIDTH, PREVIEW_HEIGHT), (1920, 1080));

        let mut st = GpuiRecorderState::new(
            "Test GPU".to_string(),
            sample_displays(),
            "C:\\Videos".to_string(),
            Some(MIN_START_FREE_BYTES * 2),
            true,
            true,
        );
        st.system_devices = vec![
            AudioDeviceInfo {
                id: "out-1".to_string(),
                name: "Speakers".to_string(),
                flow: AudioFlow::Output,
                is_default: true,
            },
            AudioDeviceInfo {
                id: "out-2".to_string(),
                name: "Headphones".to_string(),
                flow: AudioFlow::Output,
                is_default: false,
            },
        ];
        st.mic_devices = vec![AudioDeviceInfo {
            id: "in-1".to_string(),
            name: "USB Mic".to_string(),
            flow: AudioFlow::Input,
            is_default: true,
        }];

        // En reposo (Idle), los picos deben reflejar el audio en vivo y escalarse por ganancia.
        assert_eq!(st.phase, RecordingPhase::Idle);
        st.peaks = MixerPeaks {
            mic: [0.4, 0.2],
            system: [0.5, 0.3],
            master: [0.6, 0.4],
        };
        st.set_mic_gain(0.5);
        st.set_system_gain(1.2);
        let peaks = compute_meter_peaks(&st);
        assert!((peaks[0] - 0.2).abs() < 1e-6);
        assert!((peaks[1] - 0.1).abs() < 1e-6);
        assert!((peaks[2] - 0.6).abs() < 1e-6);
        assert!((peaks[3] - 0.36).abs() < 1e-6);
        assert!((peaks[4] - 0.6).abs() < 1e-6);

        // Silenciar debe poner a 0 el canal correspondiente incluso en Idle.
        st.set_mic_enabled(false);
        st.set_system_audio_enabled(false);
        let muted_peaks = compute_meter_peaks(&st);
        assert_eq!(&muted_peaks[0..4], &[0.0, 0.0, 0.0, 0.0]);

        // Selección de dispositivos y carpeta de salida.
        assert!(st.selected_system_device_label().contains("Speakers"));
        st.selected_system_device_id = Some("out-2".to_string());
        assert_eq!(st.selected_system_device_label(), "Headphones");
        assert!(st.selected_mic_device_label().contains("USB Mic"));

        assert!(st.set_output_dir("D:\\Recordings".to_string(), Some(MIN_START_FREE_BYTES * 3)));
        assert_eq!(st.output_dir, "D:\\Recordings");
        assert!(!st.set_output_dir("   ".to_string(), None));
    }

    #[test]
    fn capture_transform_controls_clamp_and_reset_in_real_time() {
        let mut st = GpuiRecorderState::new(
            "Test GPU".to_string(),
            sample_displays(),
            "C:\\Videos".to_string(),
            Some(MIN_START_FREE_BYTES * 2),
            true,
            true,
        );
        assert_eq!(st.capture_transform, CaptureTransform::default());
        assert!(st.capture_transform.is_default());

        // Los ajustes de encuadre funcionan tanto en reposo como durante una grabación activa.
        st.begin_recording().expect("recording should start");
        st.set_capture_scale_mode(CaptureScaleMode::Fill);
        st.set_capture_scale(3.5);
        st.set_capture_offset_x(-2.0);
        st.set_capture_offset_y(0.45);
        assert_eq!(st.capture_transform.mode, CaptureScaleMode::Fill);
        assert_eq!(st.capture_transform.scale, CaptureTransform::MAX_SCALE);
        assert_eq!(st.capture_transform.offset_x, CaptureTransform::MIN_OFFSET);
        assert!((st.capture_transform.offset_y - 0.45).abs() < 1e-6);
        assert!(!st.capture_transform.is_default());

        st.set_capture_scale(0.05);
        assert_eq!(st.capture_transform.scale, CaptureTransform::MIN_SCALE);

        st.reset_capture_transform();
        assert_eq!(st.capture_transform, CaptureTransform::default());
        assert!(st.capture_transform.is_default());
    }
}
