// SPDX-License-Identifier: GPL-3.0-only
//! Paso UI-3 (Paridad visual Midulive): Interfaz GPUI nativa en Windows con
//! `AppAssets` (iconos SVG Lucide + logos), tema oscuro/morado, sliders de volumen
//! con lectura en dB, vúmetros degradados estilo `meters.rs`, selector de calidad
//! y motor real de captura/grabación H.264/AAC zero-copy.
//!
//! 100% Rust seguro (`#![forbid(unsafe_code)]`). Modo por defecto en Windows (`cargo run`).

use crate::config::{
    Canvas, Config, Destination, HotkeySettings, Platform, RecordCodec, next_save_seq,
};
use crate::engine::flv::{self, StreamInfo};
use crate::engine::output::{BroadcastOptions, Broadcaster, DestState, Headers, OutputWorkers};
use crate::engine::recorder::{Recorder, RecordingFilenameMeta};
use crate::engine::replay_buffer::{
    DEFAULT_REPLAY_BUFFER_SECS, REPLAY_BUFFER_DURATIONS, ReplayBuffer, estimated_ram_mb,
    sanitize_duration_secs, save_snapshot_to_dir_with_meta,
};
use crate::engine::voice::{
    ClipDetector, LIMITER_LOOKAHEAD, Limiter, NOISE_GATE_DEFAULT_THRESHOLD_DB,
    NOISE_GATE_MAX_THRESHOLD_DB, NOISE_GATE_MIN_THRESHOLD_DB, VoiceChain,
};
use crate::i18n::{self, Language, tr};
use crate::overlay_raster::{
    BACKGROUND_PRESETS, CanvasId, ChatMessage, ChecklistItem, LayerLayout, PersistedWindowsScenes,
    Scene, SceneManager, SourceItem, SourceKind, SourcePreset, rasterize_val_live_icon_rgba,
};
use crate::ui_windows::MIN_START_FREE_BYTES;
use arrayvec::ArrayVec;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _, Theme,
    ThemeMode, TitleBar, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use ::platform::windows::aac::{AUDIO_SAMPLE_RATE, WindowsAacEncoder};
use ::platform::windows::audio_capture::WasapiCapture;
use ::platform::windows::capture::{
    CaptureRect, CaptureScaleMode, CaptureTransform, DesktopCapture, DisplayRotation,
};
#[cfg(test)]
use ::platform::windows::capture::compute_dst_rect;
use ::platform::windows::compositor::{
    ImageLayerData, LayerKind, LayerSpec, apply_crop_to_rect, compute_layer_rect,
};
use ::platform::windows::webview::{
    is_webview2_available, normalize_web_url, sanitize_web_dimensions,
};
use ::platform::windows::devices::{
    AudioDeviceInfo, AudioFlow, CameraDeviceInfo, DisplayInfo, WindowInfo,
    capture_window_thumbnail, enumerate_audio_devices, enumerate_cameras, enumerate_displays,
    enumerate_windows, free_space_bytes,
};
use ::platform::windows::gpu::GpuDevice;
use ::platform::windows::h264_encoder::{EncodedFrame, H264EncoderConfig, WindowsH264Encoder};
use ::platform::windows::hotkeys::{
    FeedbackTone, GlobalHotkeyManager, HotkeyAction, HotkeyCombo, HotkeyRegistrationStatus,
    format_keystroke_combo, play_feedback_tone,
};
use ::platform::windows::mixer::{self, MixerConfig, MixerPeaks, WindowsAudioMixer};
use ::platform::windows::tray::{SystemTrayManager, TrayAction, TrayLabels, TrayStatus};
use ::platform::windows::preview::PreviewFrameSlot;
use smallvec::smallvec;
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const PREVIEW_WIDTH: u32 = 1920;
const PREVIEW_HEIGHT: u32 = 1080;
const VERTICAL_PREVIEW_WIDTH: u32 = 1080;
const VERTICAL_PREVIEW_HEIGHT: u32 = 1920;
const PREVIEW_POLL_INTERVAL: Duration = Duration::from_millis(16);
const UI_POLL_INTERVAL: Duration = Duration::from_millis(8);
const IDLE_CAPTURE_PERIOD: Duration = Duration::from_millis(33);
const DEFAULT_AUDIO_KBPS: u32 = 160;
const VIDEO_BITRATE_MIN_KBPS: u32 = 2_000;
const VIDEO_BITRATE_MAX_KBPS: u32 = 50_000;
const VIDEO_BITRATE_STEP_KBPS: u32 = 500;
/// Ganancia máxima del micrófono: +20 dB (`10.0x`), siempre protegida por `Limiter`.
const MIC_GAIN_MAX: f32 = 10.0;
const SYSTEM_GAIN_MAX: f32 = 1.5;

/// Mapea posición del slider del micrófono (`0.0..=1.0`) a ganancia lineal (`0.0..=10.0`):
/// `0.0..=0.5` lineal `0.0..=1.0` (hasta 0 dB) y `0.5..=1.0` logarítmico `0 dB..=+20 dB`.
fn slider_to_mic_gain(pos: f32) -> f32 {
    let t = pos.clamp(0.0, 1.0);
    if t <= 0.5 {
        t * 2.0
    } else {
        let db = (t - 0.5) * 40.0; // 0..=20 dB
        10f32.powf(db / 20.0).min(MIC_GAIN_MAX)
    }
}

/// Inversa de `slider_to_mic_gain`: ganancia lineal (`0.0..=10.0`) a posición (`0.0..=1.0`).
fn mic_gain_to_slider(gain: f32) -> f32 {
    let g = if gain.is_finite() {
        gain.clamp(0.0, MIC_GAIN_MAX)
    } else {
        1.0
    };
    if g <= 1.0 {
        g * 0.5
    } else {
        let db = (20.0 * g.log10()).clamp(0.0, 20.0);
        0.5 + db / 40.0
    }
}
const VIDEO_RESOLUTIONS: [(u32, u32, &str); 4] = [
    (1280, 720, "1280×720 (720p)"),
    (1920, 1080, "1920×1080 (1080p)"),
    (2560, 1440, "2560×1440 (1440p)"),
    (3840, 2160, "3840×2160 (4K)"),
];
const VIDEO_FPS_OPTIONS: [u32; 4] = [24, 30, 50, 60];
const AUDIO_BITRATE_OPTIONS: [u32; 3] = [128, 160, 192];
const BITRATE_PRESETS: [(u32, &str); 6] = [
    (4_000, "4,000 kbps"),
    (8_000, "8,000 kbps"),
    (14_000, "14,000 kbps"),
    (25_000, "25,000 kbps"),
    (40_000, "40,000 kbps"),
    (50_000, "50,000 kbps"),
];

const STREAM_BITRATE_PRESETS: &[(Option<u32>, &str)] = &[
    (None, "Auto"),
    (Some(4_500), "4,500"),
    (Some(6_000), "6,000"),
    (Some(8_000), "8,000"),
    (Some(10_000), "10,000"),
    (Some(14_000), "14,000"),
];
const TOP_HEIGHT: f32 = 42.;
const DOCK_HEIGHT: f32 = 276.;
const STATUS_HEIGHT: f32 = 28.;

/// Selecciona la familia tipográfica más limpia y moderna disponible en Windows.
/// `Geist` va incrustada en el binario (OFL) y registrada al iniciar GPUI.
#[allow(dead_code)]
pub fn select_windows_ui_font(available: &[String]) -> &'static str {
    const PREFERRED: [&str; 5] = [
        "Geist",
        "Inter",
        "Segoe UI Variable Text",
        "Segoe UI Variable",
        "Segoe UI",
    ];
    for candidate in PREFERRED {
        if available.iter().any(|f| f.eq_ignore_ascii_case(candidate)) {
            return candidate;
        }
    }
    "Segoe UI"
}

fn select_windows_mono_font(available: &[String]) -> &'static str {
    const PREFERRED: [&str; 4] = ["JetBrains Mono", "Cascadia Mono", "Cascadia Code", "Consolas"];
    for candidate in PREFERRED {
        if available.iter().any(|f| f.eq_ignore_ascii_case(candidate)) {
            return candidate;
        }
    }
    "Consolas"
}

/// Iconos propios (SVG estilo Lucide) que complementan el set incluido en gpui-kit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum AppIcon {
    Monitor,
    Window,
    Camera,
    Globe,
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
            AppIcon::Globe => "midulive/globe.svg",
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
    "monitor", "window", "camera", "globe", "image", "type", "lock", "unlock", "volume", "volume-off",
    "mic-off", "radio", "record", "pencil", "layers", "timer", "play", "pause", "rotate-ccw",
    "film", "message-square", "messages-square", "send", "log-in", "wrench", "badge-check",
    "monitor-up", "blend", "smartphone", "megaphone", "gift", "users", "flame", "sparkles",
    "star", "twitch",
];

const VANTALIVE_ICON_PATH: &str = "vantalive/vantalive.svg";
const ATTRIBUTION_NOTICE: &str =
    "Based on Midulive by midudev (https://github.com/midudev/midulive)";

const BRAND_ASSETS: &[(&str, &[u8])] = &[(
    VANTALIVE_ICON_PATH,
    include_bytes!("../resources/icons/vantalive.svg"),
)];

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
        if let Some((_, bytes)) = BRAND_ASSETS
            .iter()
            .chain(ICONS)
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

// Dual Horizontal / Vertical toggles use `CanvasId` from `crate::overlay_raster`.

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
pub struct VideoOutputConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub video_bitrate_kbps: u32,
    pub audio_bitrate_kbps: u32,
    pub use_native_resolution: bool,
    /// `true` para grabar con HEVC (H.265) hardware (con fallback automático a H.264).
    pub hevc: bool,
}

impl Default for VideoOutputConfig {
    fn default() -> Self {
        Self::from_preset(QualityPreset::P1080_60)
    }
}

impl VideoOutputConfig {
    pub const fn from_preset(preset: QualityPreset) -> Self {
        Self {
            width: preset.width(),
            height: preset.height(),
            fps: preset.fps(),
            video_bitrate_kbps: preset.video_bitrate_kbps(),
            audio_bitrate_kbps: preset.audio_bitrate_kbps(),
            use_native_resolution: false,
            hevc: false,
        }
    }

    pub fn sanitized(self) -> Self {
        let even = |v: u32, min_v: u32, max_v: u32| (v.clamp(min_v, max_v) & !1).max(min_v);
        let fps = if VIDEO_FPS_OPTIONS.contains(&self.fps) {
            self.fps
        } else {
            self.fps.clamp(24, 60)
        };
        let audio_bitrate_kbps = if AUDIO_BITRATE_OPTIONS.contains(&self.audio_bitrate_kbps) {
            self.audio_bitrate_kbps
        } else {
            DEFAULT_AUDIO_KBPS
        };
        Self {
            width: even(self.width, 640, 3840),
            height: even(self.height, 360, 2160),
            fps,
            video_bitrate_kbps: self
                .video_bitrate_kbps
                .clamp(VIDEO_BITRATE_MIN_KBPS, VIDEO_BITRATE_MAX_KBPS),
            audio_bitrate_kbps,
            use_native_resolution: self.use_native_resolution,
            hevc: self.hevc,
        }
    }

    pub const fn video_bitrate_bps(self) -> u32 {
        self.video_bitrate_kbps.saturating_mul(1000)
    }

    pub const fn audio_bitrate_bps(self) -> u32 {
        self.audio_bitrate_kbps.saturating_mul(1000)
    }

    #[allow(dead_code)]
    pub fn short_tag(self) -> String {
        format!("{}×{} · {} fps", self.width, self.height, self.fps)
    }

    pub fn summary(self) -> String {
        let codec = if self.hevc { "HEVC" } else { "H.264" };
        format!(
            "{codec} · {}k · {}fps · AAC {}k",
            self.video_bitrate_kbps, self.fps, self.audio_bitrate_kbps
        )
    }
}

/// Preajustes de salida en 1 clic del modo Simple en Ajustes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SimpleOutputPreset {
    GamingValorant,
    GamingChill,
    GamingUltraLight,
    Balanced,
    HighQuality,
    UltraYouTube,
    MaxEditing,
    Light,
}

impl SimpleOutputPreset {
    pub const ALL: [Self; 8] = [
        Self::GamingValorant,
        Self::GamingChill,
        Self::GamingUltraLight,
        Self::Balanced,
        Self::HighQuality,
        Self::UltraYouTube,
        Self::MaxEditing,
        Self::Light,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::GamingValorant => "Gaming / Valorant",
            Self::GamingChill => tr("Gaming Chill (1080p ligero)", "Gaming Chill (light 1080p)"),
            Self::GamingUltraLight => tr("Gaming Ultra-Light (720p60)", "Gaming Ultra-Light (720p60)"),
            Self::Balanced => tr("Equilibrado", "Balanced"),
            Self::HighQuality => tr("Alta calidad", "High quality"),
            Self::UltraYouTube => "Ultra / YouTube",
            Self::MaxEditing => tr("Máxima / Edición", "Maximum / Editing"),
            Self::Light => tr("Ligero", "Light"),
        }
    }

    pub fn subtitle(self) -> &'static str {
        match self {
            Self::GamingValorant => tr(
                "1920×1080 · 60 fps · 10,000 kbps · HEVC (H.265) HW (~45% menos espacio) · Pausa preview",
                "1920×1080 · 60 fps · 10,000 kbps · HEVC (H.265) HW (~45% smaller) · Pause preview",
            ),
            Self::GamingChill => tr(
                "1920×1080 · 60 fps · 5,500 kbps · HEVC HW (~2.4 GB/h, sesiones largas) · Pausa preview",
                "1920×1080 · 60 fps · 5,500 kbps · HEVC HW (~2.4 GB/h, long sessions) · Pause preview",
            ),
            Self::GamingUltraLight => tr(
                "1280×720 · 60 fps · 4,000 kbps · HEVC HW (~1.8 GB/h, mínimo uso VRAM) · Pausa preview",
                "1280×720 · 60 fps · 4,000 kbps · HEVC HW (~1.8 GB/h, lowest VRAM load) · Pause preview",
            ),
            Self::Balanced => "1920×1080 · 60 fps · 8,000 kbps · H.264 HW",
            Self::HighQuality => "1920×1080 · 60 fps · 20,000 kbps · H.264 HW",
            Self::UltraYouTube => tr(
                "1920×1080 · 60 fps · 25,000 kbps · HEVC (H.265) HW recomendado",
                "1920×1080 · 60 fps · 25,000 kbps · HEVC (H.265) HW recommended",
            ),
            Self::MaxEditing => tr(
                "2560×1440 (1440p) · 60 fps · 40,000 kbps · HEVC (H.265) HW recomendado",
                "2560×1440 (1440p) · 60 fps · 40,000 kbps · HEVC (H.265) HW recommended",
            ),
            Self::Light => "1280×720 · 30 fps · 4,000 kbps · H.264 HW",
        }
    }

    pub fn badge(self) -> Option<&'static str> {
        match self {
            Self::GamingValorant => Some(tr("0% pérdida FPS", "0% FPS loss")),
            Self::GamingChill => Some(tr("Sesiones largas", "Long sessions")),
            Self::GamingUltraLight => Some(tr("Mínimo consumo", "Lowest load")),
            Self::UltraYouTube => Some("HEVC"),
            Self::MaxEditing => Some("1440p60"),
            _ => None,
        }
    }

    pub const fn video_config(self) -> VideoOutputConfig {
        match self {
            Self::GamingValorant => VideoOutputConfig {
                width: 1920,
                height: 1080,
                fps: 60,
                video_bitrate_kbps: 10_000,
                audio_bitrate_kbps: 160,
                use_native_resolution: false,
                hevc: true,
            },
            Self::GamingChill => VideoOutputConfig {
                width: 1920,
                height: 1080,
                fps: 60,
                video_bitrate_kbps: 5_500,
                audio_bitrate_kbps: 160,
                use_native_resolution: false,
                hevc: true,
            },
            Self::GamingUltraLight => VideoOutputConfig {
                width: 1280,
                height: 720,
                fps: 60,
                video_bitrate_kbps: 4_000,
                audio_bitrate_kbps: 128,
                use_native_resolution: false,
                hevc: true,
            },
            Self::Balanced => VideoOutputConfig {
                width: 1920,
                height: 1080,
                fps: 60,
                video_bitrate_kbps: 8_000,
                audio_bitrate_kbps: 160,
                use_native_resolution: false,
                hevc: false,
            },
            Self::HighQuality => VideoOutputConfig {
                width: 1920,
                height: 1080,
                fps: 60,
                video_bitrate_kbps: 20_000,
                audio_bitrate_kbps: 192,
                use_native_resolution: false,
                hevc: false,
            },
            Self::UltraYouTube => VideoOutputConfig {
                width: 1920,
                height: 1080,
                fps: 60,
                video_bitrate_kbps: 25_000,
                audio_bitrate_kbps: 192,
                use_native_resolution: false,
                hevc: true,
            },
            Self::MaxEditing => VideoOutputConfig {
                width: 2560,
                height: 1440,
                fps: 60,
                video_bitrate_kbps: 40_000,
                audio_bitrate_kbps: 192,
                use_native_resolution: false,
                hevc: true,
            },
            Self::Light => VideoOutputConfig {
                width: 1280,
                height: 720,
                fps: 30,
                video_bitrate_kbps: 4_000,
                audio_bitrate_kbps: 128,
                use_native_resolution: false,
                hevc: false,
            },
        }
    }

    pub const fn pause_preview_on_record(self) -> bool {
        matches!(
            self,
            Self::GamingValorant | Self::GamingChill | Self::GamingUltraLight
        )
    }

    pub fn matches(self, video: VideoOutputConfig, pause_preview_on_record: bool) -> bool {
        let cfg = self.video_config();
        !video.use_native_resolution
            && video.width == cfg.width
            && video.height == cfg.height
            && video.fps == cfg.fps
            && video.video_bitrate_kbps == cfg.video_bitrate_kbps
            && video.hevc == cfg.hevc
            && (self != Self::GamingValorant || pause_preview_on_record)
    }

    /// Etiqueta corta para el nombre del archivo `.mp4` grabado.
    pub const fn filename_tag(self) -> &'static str {
        match self {
            Self::GamingValorant => "Gaming",
            Self::GamingChill => "Chill",
            Self::GamingUltraLight => "ULight",
            Self::Balanced => "Balanced",
            Self::HighQuality => "High",
            Self::UltraYouTube => "Ultra",
            Self::MaxEditing => "Max",
            Self::Light => "Light",
        }
    }

    /// Devuelve la etiqueta del preset activo o `"Custom"` si el usuario ajustó valores a mano.
    pub fn tag_for(video: VideoOutputConfig, pause_preview_on_record: bool) -> &'static str {
        Self::ALL
            .into_iter()
            .find(|preset| preset.matches(video, pause_preview_on_record))
            .map(Self::filename_tag)
            .unwrap_or("Custom")
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SettingsMode {
    #[default]
    Simple,
    Advanced,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordingPhase {
    Idle,
    Recording,
    Stopping,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamPhase {
    Idle,
    Live,
    Stopping,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DestLiveStatus {
    pub dest_id: u64,
    pub state: DestState,
    pub kbps: u32,
    pub dropped_frames: u64,
    pub total_frames: u64,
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
    pub video: VideoOutputConfig,
    pub active_desktop_size: (u32, u32),
    pub live_source_sizes: HashMap<u64, (u32, u32)>,
    pub capture_transform: CaptureTransform,
    pub phase: RecordingPhase,
    pub recording_paused: bool,
    pub stream_phase: StreamPhase,
    pub system_audio_enabled: bool,
    pub mic_enabled: bool,
    pub system_gain: f32,
    pub mic_gain: f32,
    pub mic_clipping: bool,
    pub voice_processing: bool,
    pub ai_noise_suppression: bool,
    pub noise_gate_enabled: bool,
    pub noise_gate_threshold_db: f32,
    pub multitrack_audio: bool,
    pub record_vertical: bool,
    pub stream_bitrate_kbps: Option<u32>,
    pub separate_stream_encoder: bool,
    pub pause_preview_on_record: bool,
    pub replay_buffer_enabled: bool,
    pub replay_buffer_secs: u32,
    pub replay_active: bool,
    pub replay_buffered_secs: u32,
    pub replay_saving: bool,
    pub last_replay_clip_name: Option<String>,
    pub last_replay_saved_seq: u64,
    pub last_replay_error: Option<String>,
    pub hotkey_feedback_sound: bool,
    pub hotkeys: HotkeySettings,
    pub settings_size: u8,
    pub ui_scale_percent: u16,
    pub minimize_to_tray: bool,
    pub output_dir: String,
    pub free_space_bytes: Option<u64>,
    pub peaks: MixerPeaks,
    pub elapsed_secs: u64,
    pub bytes_written: u64,
    pub stream_elapsed_secs: u64,
    pub stream_kbps: u32,
    pub stream_dropped_frames: u64,
    pub dest_statuses: Vec<DestLiveStatus>,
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

        let initial_desktop_size = displays
            .get(selected_display)
            .filter(|d| d.width > 0 && d.height > 0)
            .map(|d| (d.width, d.height))
            .unwrap_or((1920, 1080));

        Self {
            gpu_name,
            displays,
            selected_display,
            system_devices: Vec::new(),
            mic_devices: Vec::new(),
            selected_system_device_id: None,
            selected_mic_device_id: None,
            quality: QualityPreset::P1080_60,
            video: VideoOutputConfig::default(),
            active_desktop_size: initial_desktop_size,
            live_source_sizes: HashMap::new(),
            capture_transform: CaptureTransform::default(),
            phase: RecordingPhase::Idle,
            recording_paused: false,
            stream_phase: StreamPhase::Idle,
            system_audio_enabled,
            mic_enabled,
            system_gain: 1.0,
            mic_gain: 1.0,
            mic_clipping: false,
            voice_processing: true,
            ai_noise_suppression: false,
            noise_gate_enabled: false,
            noise_gate_threshold_db: NOISE_GATE_DEFAULT_THRESHOLD_DB,
            multitrack_audio: false,
            record_vertical: false,
            stream_bitrate_kbps: None,
            separate_stream_encoder: false,
            pause_preview_on_record: false,
            replay_buffer_enabled: false,
            replay_buffer_secs: DEFAULT_REPLAY_BUFFER_SECS,
            replay_active: false,
            replay_buffered_secs: 0,
            replay_saving: false,
            last_replay_clip_name: None,
            last_replay_saved_seq: 0,
            last_replay_error: None,
            hotkey_feedback_sound: true,
            hotkeys: HotkeySettings::default(),
            settings_size: 1,
            ui_scale_percent: 100,
            minimize_to_tray: false,
            output_dir,
            free_space_bytes,
            peaks: MixerPeaks::default(),
            elapsed_secs: 0,
            bytes_written: 0,
            stream_elapsed_secs: 0,
            stream_kbps: 0,
            stream_dropped_frames: 0,
            dest_statuses: Vec::new(),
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
        self.phase == RecordingPhase::Idle && self.stream_phase == StreamPhase::Idle
    }

    pub fn is_streaming(&self) -> bool {
        self.stream_phase == StreamPhase::Live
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
        self.video = VideoOutputConfig::from_preset(self.quality);
        self.last_error = None;
        Some(self.quality)
    }

    #[allow(dead_code)]
    pub fn set_quality(&mut self, preset: QualityPreset) -> Option<QualityPreset> {
        if !self.can_change_capture_settings() || self.quality == preset {
            return None;
        }
        self.quality = preset;
        self.video = VideoOutputConfig::from_preset(preset);
        self.last_error = None;
        Some(self.quality)
    }

    pub fn set_video_resolution(&mut self, width: u32, height: u32, use_native: bool) -> bool {
        if !self.can_change_capture_settings() {
            return false;
        }
        let next = VideoOutputConfig {
            width,
            height,
            use_native_resolution: use_native,
            ..self.video
        }
        .sanitized();
        if self.video == next {
            return false;
        }
        self.video = next;
        self.last_error = None;
        true
    }

    pub fn set_video_fps(&mut self, fps: u32) -> bool {
        if !self.can_change_capture_settings() {
            return false;
        }
        let next = VideoOutputConfig { fps, ..self.video }.sanitized();
        if self.video == next {
            return false;
        }
        self.video = next;
        self.last_error = None;
        true
    }

    pub fn set_video_bitrate_kbps(&mut self, kbps: u32) -> bool {
        if !self.can_change_capture_settings() {
            return false;
        }
        let next = VideoOutputConfig {
            video_bitrate_kbps: kbps,
            ..self.video
        }
        .sanitized();
        if self.video == next {
            return false;
        }
        self.video = next;
        self.last_error = None;
        true
    }

    pub fn apply_simple_preset(&mut self, preset: SimpleOutputPreset) -> bool {
        if !self.can_change_capture_settings() {
            return false;
        }
        self.video = preset.video_config().sanitized();
        self.pause_preview_on_record = preset.pause_preview_on_record();
        self.last_error = None;
        true
    }

    pub fn set_video_hevc(&mut self, hevc: bool) -> bool {
        if !self.can_change_capture_settings() {
            return false;
        }
        let next = VideoOutputConfig { hevc, ..self.video }.sanitized();
        if self.video == next {
            return false;
        }
        self.video = next;
        self.last_error = None;
        true
    }

    pub fn set_audio_bitrate_kbps(&mut self, kbps: u32) -> bool {
        if !self.can_change_capture_settings() {
            return false;
        }
        let next = VideoOutputConfig {
            audio_bitrate_kbps: kbps,
            ..self.video
        }
        .sanitized();
        if self.video == next {
            return false;
        }
        self.video = next;
        self.last_error = None;
        true
    }

    pub fn encoding_summary(&self) -> String {
        self.video.summary()
    }

    pub fn cycle_display(&mut self) -> Option<u32> {
        if !self.can_change_capture_settings() || self.displays.len() <= 1 {
            return None;
        }
        self.selected_display = (self.selected_display + 1) % self.displays.len();
        if let Some(d) = self.displays.get(self.selected_display)
            && d.width > 0
            && d.height > 0
        {
            self.active_desktop_size = (d.width, d.height);
        }
        // Auto-encuadre limpio al cambiar de monitor.
        self.capture_transform = CaptureTransform::default();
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
            gain.clamp(0.0, SYSTEM_GAIN_MAX)
        } else {
            1.0
        };
    }

    pub fn set_mic_gain(&mut self, gain: f32) {
        self.mic_gain = if gain.is_finite() {
            gain.clamp(0.0, MIC_GAIN_MAX)
        } else {
            1.0
        };
    }

    pub fn set_noise_gate(&mut self, enabled: bool, threshold_db: f32) {
        self.noise_gate_enabled = enabled;
        self.noise_gate_threshold_db = if threshold_db.is_finite() {
            threshold_db.clamp(NOISE_GATE_MIN_THRESHOLD_DB, NOISE_GATE_MAX_THRESHOLD_DB)
        } else {
            NOISE_GATE_DEFAULT_THRESHOLD_DB
        };
    }

    #[cfg(test)]
    pub fn set_capture_scale_mode(&mut self, mode: CaptureScaleMode) {
        self.capture_transform.mode = mode;
    }

    #[cfg(test)]
    pub fn set_capture_scale(&mut self, scale: f32) {
        self.capture_transform.scale_x = scale;
        self.capture_transform.scale_y = scale;
        self.capture_transform = self.capture_transform.sanitized();
    }

    #[cfg(test)]
    pub fn set_capture_offset_x(&mut self, offset_x: f32) {
        self.capture_transform.offset_x = offset_x;
        self.capture_transform = self.capture_transform.sanitized();
    }

    #[cfg(test)]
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
    SetVideoConfig(VideoOutputConfig),
    #[allow(dead_code)]
    SetCaptureTransform(CaptureTransform),
    SetLayers {
        horizontal: Vec<LayerSpec>,
        vertical_enabled: bool,
        vertical: Vec<LayerSpec>,
    },
    SetOutputDir(String),
    SelectSystemDevice(Option<String>),
    SelectMicDevice(Option<String>),
    RefreshAudioDevices,
    SetSystemAudioEnabled(bool),
    SetMicEnabled(bool),
    SetSystemGain(f32),
    SetMicGain(f32),
    SetVoiceProcessing(bool),
    SetAiNoiseSuppression(bool),
    SetNoiseGate { enabled: bool, threshold_db: f32 },
    SetMultitrackAudio(bool),
    SetRecordVertical(bool),
    SetStreamBitrate(Option<u32>),
    SetSeparateStreamEncoder(bool),
    SetReplayBuffer { enabled: bool, secs: u32 },
    SaveReplayClip,
    StartRecording,
    SetRecordingPaused(bool),
    StopRecording,
    StartStreaming(Vec<Destination>),
    StopStreaming,
    SetStreamDestination { dest: Destination, enabled: bool },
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
    track_sys_f32: Vec<[f32; 2]>,
    track_mic_f32: Vec<[f32; 2]>,
}

impl AudioMonitor {
    #[allow(clippy::too_many_arguments)]
    fn open(
        system_devices: &[AudioDeviceInfo],
        selected_sys_id: Option<&str>,
        selected_mic_id: Option<&str>,
        system_enabled: bool,
        mic_enabled: bool,
        system_gain: f32,
        mic_gain: f32,
        voice_processing: bool,
        ai_noise_suppression: bool,
        noise_gate_enabled: bool,
        noise_gate_threshold_db: f32,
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
        let mut voice_chain = VoiceChain::default();
        voice_chain.set_ai_noise_suppression(ai_noise_suppression);
        voice_chain.set_noise_gate(noise_gate_enabled, noise_gate_threshold_db);
        Self {
            wasapi_sys,
            wasapi_mic,
            mixer,
            voice_chain,
            voice_processing,
            clip_detector: ClipDetector::default(),
            clip_warned: false,
            sys_f32: Vec::with_capacity(4096),
            mic_f32: Vec::with_capacity(4096),
            mix_f32: Vec::with_capacity(4096),
            track_sys_f32: Vec::with_capacity(4096),
            track_mic_f32: Vec::with_capacity(4096),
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
        self.voice_chain.reset();
        self.clip_detector = ClipDetector::default();
        self.clip_warned = false;
    }
}

struct ActiveRecorder {
    recorder: Recorder,
    workers: OutputWorkers,
    mp4_path: PathBuf,
    recorder_error: Arc<parking_lot::Mutex<Option<String>>>,
    recorder_bytes: Arc<AtomicU64>,
    started: Instant,
    paused: bool,
    paused_since: Option<Instant>,
    paused_total: Duration,
    paused_offset_ms: u32,
    paused_start_pts_ms: Option<u32>,
    awaiting_resume_keyframe: bool,
}

impl ActiveRecorder {
    fn new(
        recorder: Recorder,
        workers: OutputWorkers,
        mp4_path: PathBuf,
        recorder_error: Arc<parking_lot::Mutex<Option<String>>>,
        recorder_bytes: Arc<AtomicU64>,
    ) -> Self {
        Self {
            recorder,
            workers,
            mp4_path,
            recorder_error,
            recorder_bytes,
            started: Instant::now(),
            paused: false,
            paused_since: None,
            paused_total: Duration::ZERO,
            paused_offset_ms: 0,
            paused_start_pts_ms: None,
            awaiting_resume_keyframe: false,
        }
    }

    fn set_paused(&mut self, pause: bool) {
        if pause && !self.paused {
            self.paused = true;
            self.paused_since = Some(Instant::now());
            self.paused_start_pts_ms = None;
            self.awaiting_resume_keyframe = false;
        } else if !pause && self.paused {
            self.paused = false;
            if let Some(since) = self.paused_since.take() {
                self.paused_total += since.elapsed();
            }
            self.awaiting_resume_keyframe = true;
        }
    }

    fn push_video(&mut self, pkt: &flv::MediaPacket) {
        if pkt.header {
            self.recorder.push(pkt);
            return;
        }
        if self.paused {
            self.paused_start_pts_ms.get_or_insert(pkt.ts_ms);
            return;
        }
        if self.awaiting_resume_keyframe {
            if !pkt.keyframe {
                self.paused_start_pts_ms.get_or_insert(pkt.ts_ms);
                return;
            }
            if let Some(pause_pts) = self.paused_start_pts_ms.take() {
                self.paused_offset_ms = self
                    .paused_offset_ms
                    .saturating_add(pkt.ts_ms.saturating_sub(pause_pts));
            }
            self.awaiting_resume_keyframe = false;
        }
        if self.paused_offset_ms == 0 {
            self.recorder.push(pkt);
        } else {
            let mut rebased = pkt.clone();
            rebased.ts_ms = pkt.ts_ms.saturating_sub(self.paused_offset_ms);
            self.recorder.push(&rebased);
        }
    }

    fn push_audio(&mut self, pkt: &flv::MediaPacket) {
        if self.paused || self.awaiting_resume_keyframe {
            return;
        }
        if self.paused_offset_ms == 0 {
            self.recorder.push(pkt);
        } else {
            let mut rebased = pkt.clone();
            rebased.ts_ms = pkt.ts_ms.saturating_sub(self.paused_offset_ms);
            self.recorder.push(&rebased);
        }
    }

    fn active_elapsed_secs(&self) -> u64 {
        let cur_pause = self
            .paused_since
            .map(|t| t.elapsed())
            .unwrap_or(Duration::ZERO);
        self.started
            .elapsed()
            .saturating_sub(self.paused_total + cur_pause)
            .as_secs()
    }
}

struct ActiveBroadcaster {
    broadcaster: Broadcaster,
    workers: OutputWorkers,
    started: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SecondaryTarget {
    Recorder,
    Broadcaster,
}

struct SecondaryEncoder {
    target: SecondaryTarget,
    encoder: WindowsH264Encoder,
    actual_hevc: bool,
    video_kbps: u32,
    headers: Headers,
}

struct VerticalBranch {
    encoder: WindowsH264Encoder,
    headers: Headers,
    recorder: Option<ActiveRecorder>,
    broadcaster: Option<ActiveBroadcaster>,
    encoded_frames: u32,
}

struct ActivePipeline {
    video: VideoOutputConfig,
    actual_hevc: bool,
    encoder: WindowsH264Encoder,
    secondary: Option<SecondaryEncoder>,
    vertical: Option<VerticalBranch>,
    aac_encoder: Option<WindowsAacEncoder>,
    aac_sys_encoder: Option<WindowsAacEncoder>,
    aac_mic_encoder: Option<WindowsAacEncoder>,
    multitrack_audio: bool,
    limiter: Limiter,
    limiter_sys: Limiter,
    limiter_mic: Limiter,
    headers: Headers,
    recorder: Option<ActiveRecorder>,
    broadcaster: Option<ActiveBroadcaster>,
    replay_buffer: Option<ReplayBuffer>,
    started: Instant,
    frame_idx: u32,
    last_video_pts_ms: u32,
    encoded_video_frames: u32,
    encoded_audio_packets: u32,
    emitted_audio_frames: usize,
    limiter_discarded: usize,
    pcm_buf: Vec<i16>,
    _timer_guard: Option<::platform::windows::HighResTimerGuard>,
}

impl ActivePipeline {
    fn stream_info(&self) -> StreamInfo {
        StreamInfo {
            width: self.video.width,
            height: self.video.height,
            fps: self.video.fps,
            video_kbps: self.video.video_bitrate_kbps,
            audio_kbps: if self.aac_encoder.is_some() {
                self.video.audio_bitrate_kbps
            } else {
                0
            },
            hevc: self.actual_hevc,
        }
    }
}

struct EngineRuntime {
    cmd_tx: Sender<EngineCommand>,
    snapshot: Arc<Mutex<EngineSnapshot>>,
    preview_slot: PreviewFrameSlot,
    preview_v_slot: PreviewFrameSlot,
    preview_frame: Arc<Mutex<Option<PreviewBgraFrame>>>,
    preview_target_size: Arc<AtomicU64>,
    preview_wake: Arc<(Mutex<u64>, Condvar)>,
    preview_v_frame: Arc<Mutex<Option<PreviewBgraFrame>>>,
    preview_v_target_size: Arc<AtomicU64>,
    preview_v_wake: Arc<(Mutex<u64>, Condvar)>,
    preview_paused: Arc<AtomicBool>,
    preview_stop: Arc<AtomicBool>,
    engine_thread: Option<std::thread::JoinHandle<()>>,
    preview_thread: Option<std::thread::JoinHandle<()>>,
    preview_v_thread: Option<std::thread::JoinHandle<()>>,
}

fn notify_preview_wake(wake: &(Mutex<u64>, Condvar)) {
    let mut seq = wake.0.lock().unwrap_or_else(|e| e.into_inner());
    *seq = seq.wrapping_add(1);
    wake.1.notify_one();
}

/// Backoff progresivo para reintentos de `DesktopCapture` (ej. `E_ACCESSDENIED 0x80070005`
/// transitorio al arrancar o durante transiciones UAC/escritorio): rápido al inicio (50 ms)
/// para minimizar demora sin saturar la GPU.
fn capture_retry_backoff(attempt: u32) -> Duration {
    match attempt {
        0..=4 => Duration::from_millis(50),
        5..=8 => Duration::from_millis(150),
        _ => Duration::from_millis(350),
    }
}

#[inline]
fn pack_preview_size(width: u32, height: u32) -> u64 {
    (u64::from(width) << 32) | u64::from(height)
}

#[inline]
fn unpack_preview_size(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, packed as u32)
}

impl EngineRuntime {
    #[allow(clippy::too_many_arguments)]
    fn start(
        output_dir: String,
        initial_video: VideoOutputConfig,
        system_audio_enabled: bool,
        mic_enabled: bool,
        system_gain: f32,
        mic_gain: f32,
        voice_processing: bool,
        ai_noise_suppression: bool,
        noise_gate_enabled: bool,
        noise_gate_threshold_db: f32,
        multitrack_audio: bool,
        record_vertical: bool,
        stream_bitrate_kbps: Option<u32>,
        separate_stream_encoder: bool,
        initial_mic_device: Option<String>,
    ) -> Result<(Self, GpuiRecorderState), String> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<EngineCommand>();
        let (init_tx, init_rx) = mpsc::sync_channel::<
            Result<(GpuiRecorderState, PreviewFrameSlot, PreviewFrameSlot), String>,
        >(1);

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
        let preview_wake = Arc::new((Mutex::new(0u64), Condvar::new()));
        let preview_wake_engine = Arc::clone(&preview_wake);
        let preview_v_wake = Arc::new((Mutex::new(0u64), Condvar::new()));
        let preview_v_wake_engine = Arc::clone(&preview_v_wake);
        let preview_paused = Arc::new(AtomicBool::new(false));
        let preview_paused_engine = Arc::clone(&preview_paused);

        let engine_thread = std::thread::Builder::new()
            .name("midulive-gpui-engine".to_string())
            .spawn(move || {
                gpui_engine_loop(
                    output_dir,
                    initial_video,
                    system_audio_enabled,
                    mic_enabled,
                    system_gain,
                    mic_gain,
                    voice_processing,
                    ai_noise_suppression,
                    noise_gate_enabled,
                    noise_gate_threshold_db,
                    multitrack_audio,
                    record_vertical,
                    stream_bitrate_kbps,
                    separate_stream_encoder,
                    initial_mic_device,
                    cmd_rx,
                    init_tx,
                    snapshot_engine,
                    preview_wake_engine,
                    preview_v_wake_engine,
                    preview_paused_engine,
                );
            })
            .map_err(|e| format!("Failed to spawn midulive-gpui-engine: {e}"))?;

        let (ready_state, preview_slot, preview_v_slot) = match init_rx.recv() {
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
        let preview_target_size = Arc::new(AtomicU64::new(pack_preview_size(
            PREVIEW_WIDTH,
            PREVIEW_HEIGHT,
        )));
        let preview_v_frame: Arc<Mutex<Option<PreviewBgraFrame>>> = Arc::new(Mutex::new(None));
        let preview_v_target_size = Arc::new(AtomicU64::new(pack_preview_size(
            VERTICAL_PREVIEW_WIDTH,
            VERTICAL_PREVIEW_HEIGHT,
        )));
        let preview_stop = Arc::new(AtomicBool::new(false));
        let preview_frame_worker = Arc::clone(&preview_frame);
        let preview_target_worker = Arc::clone(&preview_target_size);
        let preview_wake_worker = Arc::clone(&preview_wake);
        let preview_paused_worker = Arc::clone(&preview_paused);
        let preview_stop_worker = Arc::clone(&preview_stop);

        let preview_slot_worker = preview_slot.clone();
        let preview_thread = std::thread::Builder::new()
            .name("midulive-gpui-preview".to_string())
            .spawn(move || {
                preview_readback_loop(
                    preview_slot_worker,
                    PREVIEW_WIDTH,
                    PREVIEW_HEIGHT,
                    preview_frame_worker,
                    preview_target_worker,
                    preview_wake_worker,
                    preview_paused_worker,
                    preview_stop_worker,
                );
            })
            .ok();

        let preview_v_frame_worker = Arc::clone(&preview_v_frame);
        let preview_v_target_worker = Arc::clone(&preview_v_target_size);
        let preview_v_wake_worker = Arc::clone(&preview_v_wake);
        let preview_v_paused_worker = Arc::clone(&preview_paused);
        let preview_v_stop_worker = Arc::clone(&preview_stop);
        let preview_v_slot_worker = preview_v_slot.clone();

        let preview_v_thread = std::thread::Builder::new()
            .name("midulive-gpui-preview-v".to_string())
            .spawn(move || {
                preview_readback_loop(
                    preview_v_slot_worker,
                    VERTICAL_PREVIEW_WIDTH,
                    VERTICAL_PREVIEW_HEIGHT,
                    preview_v_frame_worker,
                    preview_v_target_worker,
                    preview_v_wake_worker,
                    preview_v_paused_worker,
                    preview_v_stop_worker,
                );
            })
            .ok();

        Ok((
            Self {
                cmd_tx,
                snapshot,
                preview_slot,
                preview_v_slot,
                preview_frame,
                preview_target_size,
                preview_wake,
                preview_v_frame,
                preview_v_target_size,
                preview_v_wake,
                preview_paused,
                preview_stop,
                engine_thread: Some(engine_thread),
                preview_thread,
                preview_v_thread,
            },
            ready_state,
        ))
    }

    fn shutdown(&mut self) {
        self.preview_stop.store(true, Ordering::Release);
        notify_preview_wake(&self.preview_wake);
        notify_preview_wake(&self.preview_v_wake);
        let _ = self.cmd_tx.send(EngineCommand::Shutdown);
        if let Some(handle) = self.preview_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.preview_v_thread.take() {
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

#[allow(clippy::too_many_arguments)]
fn preview_readback_loop(
    preview: PreviewFrameSlot,
    init_w: u32,
    init_h: u32,
    out_frame: Arc<Mutex<Option<PreviewBgraFrame>>>,
    target_size: Arc<AtomicU64>,
    wake: Arc<(Mutex<u64>, Condvar)>,
    paused: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) {
    // El renderizador offscreen (readback GPU→CPU) sólo se crea bajo demanda si el adaptador
    // no soporta handles DXGI compartidos; en modo zero-copy `PaintSurface` queda en `None`.
    let mut renderer: Option<::platform::windows::preview::PreviewRenderer> = None;

    let mut last_seq = 0u64;
    let mut last_target = 0u64;
    let mut last_wake = 0u64;
    let mut emitted_seq = 0u64;
    while !stop.load(Ordering::Acquire) {
        // Modo Gaming / ventana minimizada / zero-copy DXGI activo: suspende por completo el
        // readback GPU→CPU para mantener 0 % de tráfico PCIe extra y 100 % del vídeo en VRAM.
        if paused.load(Ordering::Acquire) || preview.shared_bgra_preview().is_some() {
            let guard = wake.0.lock().unwrap_or_else(|e| e.into_inner());
            if (paused.load(Ordering::Acquire) || preview.shared_bgra_preview().is_some())
                && !stop.load(Ordering::Acquire)
            {
                let (g, _) = wake
                    .1
                    .wait_timeout(guard, Duration::from_millis(250))
                    .unwrap_or_else(|e| e.into_inner());
                last_wake = *g;
            }
            continue;
        }
        let seq = preview.frame_seq();
        let packed_target = target_size.load(Ordering::Relaxed);
        if seq != 0 && (seq != last_seq || packed_target != last_target) {
            let renderer_ref = match renderer.as_mut() {
                Some(r) => r,
                None => match preview.create_offscreen_renderer(init_w, init_h) {
                    Ok(r) => renderer.insert(r),
                    Err(err) => {
                        log::warn!("GPUI preview offscreen renderer failed to initialize: {err}");
                        return;
                    }
                },
            };
            let (tw, th) = unpack_preview_size(packed_target);
            match preview.read_bgra_for_size(renderer_ref, tw, th) {
                Ok(Some((width, height, bytes))) => {
                    last_seq = seq;
                    last_target = packed_target;
                    emitted_seq = emitted_seq.wrapping_add(1).max(1);
                    let mut guard = out_frame.lock().unwrap_or_else(|e| e.into_inner());
                    *guard = Some(PreviewBgraFrame {
                        seq: emitted_seq,
                        width,
                        height,
                        bytes,
                    });
                }
                Ok(None) => {}
                Err(err) => {
                    log::debug!("GPUI preview read_bgra_for_size failed: {err}");
                }
            }
            continue;
        }
        // Espera reactiva por Condvar: despierta en < 0.1 ms cuando llega un nuevo frame o transform.
        let guard = wake.0.lock().unwrap_or_else(|e| e.into_inner());
        if *guard == last_wake && !stop.load(Ordering::Acquire) {
            let (g, _) = wake
                .1
                .wait_timeout(guard, PREVIEW_POLL_INTERVAL)
                .unwrap_or_else(|e| e.into_inner());
            last_wake = *g;
        } else {
            last_wake = *guard;
        }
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
    initial_video: VideoOutputConfig,
    system_audio_enabled: bool,
    mic_enabled: bool,
    system_gain: f32,
    mic_gain: f32,
    voice_processing: bool,
    ai_noise_suppression: bool,
    noise_gate_enabled: bool,
    noise_gate_threshold_db: f32,
    multitrack_audio: bool,
    record_vertical: bool,
    stream_bitrate_kbps: Option<u32>,
    separate_stream_encoder: bool,
    initial_mic_device: Option<String>,
    cmd_rx: Receiver<EngineCommand>,
    init_tx: mpsc::SyncSender<Result<(GpuiRecorderState, PreviewFrameSlot, PreviewFrameSlot), String>>,
    snapshot: Arc<Mutex<EngineSnapshot>>,
    preview_wake: Arc<(Mutex<u64>, Condvar)>,
    preview_v_wake: Arc<(Mutex<u64>, Condvar)>,
    preview_paused: Arc<AtomicBool>,
) {
    let gpu = match GpuDevice::new() {
        Ok(g) => g,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };
    let preview = PreviewFrameSlot::new(&gpu);
    let preview_v = PreviewFrameSlot::new(&gpu);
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
    state.video = initial_video.sanitized();
    if let Some(id) = initial_mic_device
        && state.mic_devices.iter().any(|d| d.id == id)
    {
        state.selected_mic_device_id = Some(id);
    }
    state.set_system_gain(system_gain);
    state.set_mic_gain(mic_gain);
    state.voice_processing = voice_processing;
    state.ai_noise_suppression = ai_noise_suppression;
    state.set_noise_gate(noise_gate_enabled, noise_gate_threshold_db);
    state.multitrack_audio = multitrack_audio;
    state.record_vertical = record_vertical;
    state.stream_bitrate_kbps = stream_bitrate_kbps
        .map(|k| k.clamp(VIDEO_BITRATE_MIN_KBPS, VIDEO_BITRATE_MAX_KBPS));
    state.separate_stream_encoder = separate_stream_encoder;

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
        state.ai_noise_suppression,
        state.noise_gate_enabled,
        state.noise_gate_threshold_db,
    );

    let mut last_capture_err: Option<String> = None;
    let mut capture_retry_attempts = 0u32;
    let mut capture_lost_since: Option<Instant> = None;
    let mut current_h_layers: Option<Vec<LayerSpec>> = None;
    let mut current_v_enabled = false;
    let mut current_v_layers: Vec<LayerSpec> = Vec::new();
    let mut desktop = open_desktop_capture(
        &gpu,
        &preview,
        &preview_wake,
        &preview_v,
        &preview_v_wake,
        state.selected_display_index(),
        state.video.width,
        state.video.height,
        state.capture_transform,
        current_h_layers.as_deref(),
        current_v_enabled,
        &current_v_layers,
        &mut last_capture_err,
    );
    if let Some(cap) = desktop.as_ref() {
        state.active_desktop_size = cap.desktop_size();
    }
    publish_snapshot(&snapshot, &state);
    if init_tx
        .send(Ok((state.clone(), preview.clone(), preview_v.clone())))
        .is_err()
    {
        return;
    }

    let mut active: Option<ActivePipeline> = None;
    let replay_save_result: Arc<Mutex<Option<Result<PathBuf, String>>>> =
        Arc::new(Mutex::new(None));
    let mut next_capture_retry = if desktop.is_none() {
        let wait = capture_retry_backoff(capture_retry_attempts);
        capture_retry_attempts = capture_retry_attempts.saturating_add(1);
        Instant::now() + wait
    } else {
        Instant::now()
    };
    let mut next_tick = Instant::now();
    let mut last_snapshot_push = Instant::now();
    let mut shutdown = false;

    let mut woke_cmd: Option<EngineCommand> = None;
    while !shutdown {
        let mut cmd_dirty = false;
        let mut peak_dirty = false;
        let mut pending_transform: Option<CaptureTransform> = None;
        if let Some(save_res) = replay_save_result
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            state.replay_saving = false;
            match save_res {
                Ok(path) => {
                    let clip_name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| path.display().to_string());
                    log::info!("Replay Buffer clip saved: {}", path.display());
                    state.last_replay_clip_name = Some(clip_name);
                    state.last_replay_saved_seq = state.last_replay_saved_seq.wrapping_add(1);
                    state.last_replay_error = None;
                    state.free_space_bytes = free_space_bytes(Path::new(&state.output_dir));
                }
                Err(err) => {
                    log::error!("Replay Buffer clip save failed: {err}");
                    state.last_replay_error = Some(err);
                }
            }
            cmd_dirty = true;
        }
        let mut pending_layers: Option<(Vec<LayerSpec>, bool, Vec<LayerSpec>)> = None;
        let woke_from_cmd = woke_cmd.is_some();
        while let Some(cmd) = woke_cmd.take().or_else(|| cmd_rx.try_recv().ok()) {
            // El preview pausado libera DXGI en espera. Una salida debe recuperar
            // la captura antes de crear el pipeline, incluso desde un hotkey.
            if active.is_none()
                && desktop.is_none()
                && matches!(
                    &cmd,
                    EngineCommand::StartRecording
                        | EngineCommand::StartStreaming(_)
                        | EngineCommand::SetReplayBuffer { enabled: true, .. }
                )
            {
                desktop = open_desktop_capture(
                    &gpu,
                    &preview,
                    &preview_wake,
                    &preview_v,
                    &preview_v_wake,
                    state.selected_display_index(),
                    state.video.width,
                    state.video.height,
                    state.capture_transform,
                    current_h_layers.as_deref(),
                    current_v_enabled,
                    &current_v_layers,
                    &mut last_capture_err,
                );
                if let Some(cap) = desktop.as_ref() {
                    state.active_desktop_size = cap.desktop_size();
                    capture_retry_attempts = 0;
                    cmd_dirty = true;
                }
            }
            match cmd {
                EngineCommand::SelectDisplay(output_idx) => {
                    if state.can_change_capture_settings()
                        && let Some(pos) = state.displays.iter().position(|d| d.index == output_idx)
                    {
                        state.selected_display = pos;
                        // Auto-encuadre limpio al cambiar a otro monitor.
                        state.capture_transform = CaptureTransform::default();
                        pending_transform = None;
                        state.last_error = None;
                        last_capture_err = None;
                        capture_retry_attempts = 0;
                        preview.clear();
                        preview_v.clear();
                        drop(desktop.take());
                        if state.video.use_native_resolution
                            && let Some(d) = state.displays.get(pos)
                            && d.width > 0
                            && d.height > 0
                        {
                            state.video = VideoOutputConfig {
                                width: d.width,
                                height: d.height,
                                ..state.video
                            }
                            .sanitized();
                        }
                        desktop = open_desktop_capture(
                            &gpu,
                            &preview,
                            &preview_wake,
                            &preview_v,
                            &preview_v_wake,
                            output_idx,
                            state.video.width,
                            state.video.height,
                            state.capture_transform,
                            current_h_layers.as_deref(),
                            current_v_enabled,
                            &current_v_layers,
                            &mut last_capture_err,
                        );
                        if let Some(cap) = desktop.as_ref() {
                            state.active_desktop_size = cap.desktop_size();
                        } else {
                            if let Some(d) = state.displays.get(pos)
                                && d.width > 0
                                && d.height > 0
                            {
                                state.active_desktop_size = (d.width, d.height);
                            }
                            let wait = capture_retry_backoff(capture_retry_attempts);
                            capture_retry_attempts = capture_retry_attempts.saturating_add(1);
                            next_capture_retry = Instant::now() + wait;
                        }
                        cmd_dirty = true;
                    }
                }
                EngineCommand::SetVideoConfig(next_cfg) => {
                    if state.can_change_capture_settings() {
                        let next = next_cfg.sanitized();
                        let res_changed =
                            next.width != state.video.width || next.height != state.video.height;
                        state.video = next;
                        state.last_error = None;
                        if res_changed {
                            last_capture_err = None;
                            capture_retry_attempts = 0;
                            preview.clear();
                            preview_v.clear();
                            drop(desktop.take());
                            desktop = open_desktop_capture(
                                &gpu,
                                &preview,
                                &preview_wake,
                                &preview_v,
                                &preview_v_wake,
                                state.selected_display_index(),
                                state.video.width,
                                state.video.height,
                                state.capture_transform,
                                current_h_layers.as_deref(),
                                current_v_enabled,
                                &current_v_layers,
                                &mut last_capture_err,
                            );
                            if desktop.is_none() {
                                let wait = capture_retry_backoff(capture_retry_attempts);
                                capture_retry_attempts = capture_retry_attempts.saturating_add(1);
                                next_capture_retry = Instant::now() + wait;
                            }
                        }
                        // Si el Replay Buffer está activo en solitario, lo reiniciamos con la nueva configuración.
                        if state.replay_buffer_enabled
                            && active.as_ref().is_some_and(|p| {
                                p.replay_buffer.is_some()
                                    && p.recorder.is_none()
                                    && p.broadcaster.is_none()
                            })
                        {
                            if let Some(old) = active.take() {
                                let _ = finalize_pipeline(old);
                            }
                            match create_pipeline(
                                &gpu,
                                &state,
                                desktop.as_mut(),
                                &mut audio_monitor,
                                false,
                                None,
                            ) {
                                Ok(mut pipeline) => {
                                    let mut rb = ReplayBuffer::new(state.replay_buffer_secs);
                                    for h in pipeline.headers.video.iter().chain(&pipeline.headers.audio) {
                                        rb.push(h);
                                    }
                                    pipeline.replay_buffer = Some(rb);
                                    active = Some(pipeline);
                                    next_tick = Instant::now();
                                    state.replay_active = true;
                                    state.replay_buffered_secs = 0;
                                }
                                Err(err) => {
                                    log::error!("Replay Buffer restart failed after video change: {err}");
                                    state.replay_active = false;
                                    state.replay_buffered_secs = 0;
                                    state.last_replay_error = Some(err);
                                }
                            }
                        }
                        cmd_dirty = true;
                    }
                }
                EngineCommand::SetCaptureTransform(transform) => {
                    // Coalesce múltiples eventos de ratón al último transform para 0 cola de delay.
                    pending_transform = Some(transform.sanitized());
                }
                EngineCommand::SetLayers {
                    horizontal,
                    vertical_enabled,
                    vertical,
                } => {
                    // Coalesce actualizaciones rápidas de capas (arrastre/redimensionado a 60 fps).
                    pending_layers = Some((horizontal, vertical_enabled, vertical));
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
                EngineCommand::SetAiNoiseSuppression(enabled) => {
                    state.ai_noise_suppression = enabled;
                    audio_monitor.voice_chain.set_ai_noise_suppression(enabled);
                    cmd_dirty = true;
                }
                EngineCommand::SetNoiseGate { enabled, threshold_db } => {
                    state.set_noise_gate(enabled, threshold_db);
                    audio_monitor
                        .voice_chain
                        .set_noise_gate(state.noise_gate_enabled, state.noise_gate_threshold_db);
                    cmd_dirty = true;
                }
                EngineCommand::SetMultitrackAudio(enabled) => {
                    if state.can_change_capture_settings() {
                        state.multitrack_audio = enabled;
                        cmd_dirty = true;
                    }
                }
                EngineCommand::SetRecordVertical(enabled) => {
                    if state.can_change_capture_settings() {
                        state.record_vertical = enabled;
                        cmd_dirty = true;
                    }
                }
                EngineCommand::SetStreamBitrate(kbps) => {
                    if state.stream_phase == StreamPhase::Idle {
                        state.stream_bitrate_kbps =
                            kbps.map(|k| k.clamp(VIDEO_BITRATE_MIN_KBPS, VIDEO_BITRATE_MAX_KBPS));
                        cmd_dirty = true;
                    }
                }
                EngineCommand::SetSeparateStreamEncoder(enabled) => {
                    if state.can_change_capture_settings() {
                        state.separate_stream_encoder = enabled;
                        cmd_dirty = true;
                    }
                }
                EngineCommand::SetReplayBuffer { enabled, secs } => {
                    let secs = sanitize_duration_secs(secs);
                    state.replay_buffer_enabled = enabled;
                    state.replay_buffer_secs = secs;
                    state.last_replay_error = None;
                    if enabled {
                        if let Some(pipeline) = active.as_mut() {
                            if let Some(rb) = pipeline.replay_buffer.as_mut() {
                                rb.set_duration_secs(secs);
                            } else {
                                let mut rb = ReplayBuffer::new(secs);
                                for h in pipeline.headers.video.iter().chain(&pipeline.headers.audio) {
                                    rb.push(h);
                                }
                                pipeline.replay_buffer = Some(rb);
                            }
                            state.replay_active = true;
                        } else {
                            match create_pipeline(
                                &gpu,
                                &state,
                                desktop.as_mut(),
                                &mut audio_monitor,
                                false,
                                None,
                            ) {
                                Ok(mut pipeline) => {
                                    let mut rb = ReplayBuffer::new(secs);
                                    for h in pipeline.headers.video.iter().chain(&pipeline.headers.audio) {
                                        rb.push(h);
                                    }
                                    pipeline.replay_buffer = Some(rb);
                                    active = Some(pipeline);
                                    next_tick = Instant::now();
                                    state.replay_active = true;
                                    state.replay_buffered_secs = 0;
                                }
                                Err(err) => {
                                    log::error!("Failed to start Replay Buffer pipeline: {err}");
                                    state.replay_buffer_enabled = false;
                                    state.replay_active = false;
                                    state.replay_buffered_secs = 0;
                                    state.last_replay_error = Some(err);
                                }
                            }
                        }
                    } else {
                        state.replay_active = false;
                        state.replay_buffered_secs = 0;
                        if let Some(pipeline) = active.as_mut() {
                            pipeline.replay_buffer = None;
                            let has_other = pipeline.recorder.is_some()
                                || pipeline.broadcaster.is_some()
                                || pipeline.vertical.as_ref().is_some_and(|v| {
                                    v.recorder.is_some() || v.broadcaster.is_some()
                                });
                            if !has_other && let Some(pipeline_owned) = active.take() {
                                stop_pipeline_session(pipeline_owned, &mut state, &snapshot);
                            }
                        }
                    }
                    cmd_dirty = true;
                }
                EngineCommand::SaveReplayClip => {
                    if !state.replay_saving {
                        if let Some(pipeline) = active.as_ref()
                            && let Some(rb) = pipeline.replay_buffer.as_ref()
                        {
                            if let Some(snap) = rb.snapshot_for_save(Some(&pipeline.headers)) {
                                state.replay_saving = true;
                                state.last_replay_error = None;
                                let out_dir = PathBuf::from(&state.output_dir);
                                let info = pipeline.stream_info();
                                let duration_secs = state.replay_buffer_secs;
                                let subject = ::platform::windows::devices::detect_active_app_label();
                                let preset_tag = SimpleOutputPreset::tag_for(
                                    state.video,
                                    state.pause_preview_on_record,
                                );
                                let out_cell = Arc::clone(&replay_save_result);
                                ::platform::windows::spawn_detached(
                                    "vantalive-replay-save",
                                    move || {
                                        let res = save_snapshot_to_dir_with_meta(
                                            &snap,
                                            &out_dir,
                                            &info,
                                            duration_secs,
                                            subject.as_deref(),
                                            Some(preset_tag),
                                        )
                                        .map_err(|e| e.to_string());
                                        *out_cell.lock().unwrap_or_else(|e| e.into_inner()) =
                                            Some(res);
                                    },
                                );
                            } else {
                                state.last_replay_error = Some(
                                    tr(
                                        "Aún no hay suficientes fotogramas en el Replay Buffer.",
                                        "Not enough frames in Replay Buffer yet.",
                                    )
                                    .to_string(),
                                );
                            }
                        } else {
                            state.last_replay_error = Some(
                                tr(
                                    "Activa el Replay Buffer en Ajustes → Grabación para guardar clips.",
                                    "Enable Replay Buffer in Settings → Recording to save clips.",
                                )
                                .to_string(),
                            );
                        }
                        cmd_dirty = true;
                    }
                }
                EngineCommand::StartRecording => {
                    if state.phase == RecordingPhase::Idle {
                        state.free_space_bytes = free_space_bytes(Path::new(&state.output_dir));
                        let vertical_ready = desktop.as_ref().is_some_and(|c| c.vertical_enabled());
                        let res = if let Some(pipeline) = active.as_mut() {
                            attach_recorder(&gpu, pipeline, &mut state, vertical_ready)
                        } else {
                            match create_pipeline(
                                &gpu,
                                &state,
                                desktop.as_mut(),
                                &mut audio_monitor,
                                false,
                                None,
                            ) {
                                Ok(mut pipeline) => {
                                    match attach_recorder(
                                        &gpu,
                                        &mut pipeline,
                                        &mut state,
                                        vertical_ready,
                                    ) {
                                        Ok(()) => {
                                            active = Some(pipeline);
                                            next_tick = Instant::now();
                                            Ok(())
                                        }
                                        Err(err) => Err(err),
                                    }
                                }
                                Err(err) => Err(err),
                            }
                        };
                        if let Err(err) = res {
                            log::error!("GPUI failed to start recording: {err}");
                            state.fail_to_idle(err);
                        }
                        cmd_dirty = true;
                    }
                }
                EngineCommand::SetRecordingPaused(paused) => {
                    if let Some(pipeline) = active.as_mut()
                        && let Some(rec) = pipeline.recorder.as_mut()
                    {
                        rec.set_paused(paused);
                        if let Some(vert) = pipeline.vertical.as_mut()
                            && let Some(vrec) = vert.recorder.as_mut()
                        {
                            vrec.set_paused(paused);
                        }
                        state.recording_paused = rec.paused;
                        cmd_dirty = true;
                    }
                }
                EngineCommand::StopRecording => {
                    state.recording_paused = false;
                    if let Some(pipeline) = active.as_mut()
                        && pipeline.recorder.is_some()
                    {
                        let has_other = pipeline.broadcaster.is_some()
                            || pipeline.replay_buffer.is_some()
                            || pipeline
                                .vertical
                                .as_ref()
                                .is_some_and(|v| v.broadcaster.is_some());
                        if has_other {
                            detach_recorder_only(pipeline, &mut state, &snapshot);
                        } else if let Some(pipeline_owned) = active.take() {
                            stop_pipeline_session(pipeline_owned, &mut state, &snapshot);
                        }
                        cmd_dirty = true;
                    }
                }
                EngineCommand::StartStreaming(dests) => {
                    if state.stream_phase == StreamPhase::Idle {
                        let force_h264 = !dests.iter().all(|d| d.platform.supports_hevc());
                        let requested_kbps = state
                            .stream_bitrate_kbps
                            .unwrap_or_else(|| state.video.sanitized().video_bitrate_kbps);
                        let effective_kbps = effective_stream_bitrate_kbps(requested_kbps, &dests);
                        let bitrate_override = Some(effective_kbps);
                        let vertical_ready = desktop.as_ref().is_some_and(|c| c.vertical_enabled());
                        let res = if let Some(pipeline) = active.as_mut() {
                            attach_broadcaster(
                                &gpu,
                                pipeline,
                                &mut state,
                                &dests,
                                force_h264,
                                effective_kbps,
                                vertical_ready,
                            )
                        } else {
                            match create_pipeline(
                                &gpu,
                                &state,
                                desktop.as_mut(),
                                &mut audio_monitor,
                                force_h264,
                                bitrate_override,
                            ) {
                                Ok(mut pipeline) => {
                                    match attach_broadcaster(
                                        &gpu,
                                        &mut pipeline,
                                        &mut state,
                                        &dests,
                                        force_h264,
                                        effective_kbps,
                                        vertical_ready,
                                    ) {
                                        Ok(()) => {
                                            active = Some(pipeline);
                                            next_tick = Instant::now();
                                            Ok(())
                                        }
                                        Err(err) => Err(err),
                                    }
                                }
                                Err(err) => Err(err),
                            }
                        };
                        if let Err(err) = res {
                            log::error!("GPUI failed to start streaming: {err}");
                            state.stream_phase = StreamPhase::Idle;
                            state.dest_statuses.clear();
                            state.last_error = Some(err);
                        }
                        cmd_dirty = true;
                    }
                }
                EngineCommand::StopStreaming => {
                    if let Some(pipeline) = active.as_mut()
                        && (pipeline.broadcaster.is_some()
                            || pipeline
                                .vertical
                                .as_ref()
                                .is_some_and(|v| v.broadcaster.is_some()))
                    {
                        if pipeline.recorder.is_some() || pipeline.replay_buffer.is_some() {
                            detach_broadcaster_only(pipeline, &mut state, &snapshot);
                        } else if let Some(pipeline_owned) = active.take() {
                            stop_pipeline_session(pipeline_owned, &mut state, &snapshot);
                        }
                        cmd_dirty = true;
                    }
                }
                EngineCommand::SetStreamDestination { dest, enabled } => {
                    if let Some(pipeline) = active.as_mut() {
                        if dest.canvas == Canvas::Vertical {
                            if let Some(v) = pipeline.vertical.as_mut()
                                && let Some(vbc) = v.broadcaster.as_mut()
                            {
                                if enabled {
                                    if dest.is_configured() {
                                        vbc.broadcaster.add(&dest.for_stream());
                                    }
                                } else {
                                    vbc.broadcaster.remove(dest.id);
                                }
                            }
                        } else if let Some(bc) = pipeline.broadcaster.as_mut() {
                            if enabled {
                                if dest.is_configured()
                                    && (!pipeline.actual_hevc || dest.platform.supports_hevc())
                                {
                                    bc.broadcaster.add(&dest.for_stream());
                                }
                            } else {
                                bc.broadcaster.remove(dest.id);
                            }
                        }
                        refresh_pipeline_stream_telemetry(pipeline, &mut state);
                        cmd_dirty = true;
                    }
                }
                EngineCommand::Shutdown => {
                    shutdown = true;
                }
            }
        }

        if shutdown {
            if let Some(pipeline) = active.take() {
                stop_pipeline_session(pipeline, &mut state, &snapshot);
            }
            break;
        }

        if let Some((h_layers, v_enabled, v_layers)) = pending_layers {
            current_h_layers = Some(h_layers.clone());
            current_v_enabled = v_enabled;
            current_v_layers = v_layers.clone();
            if !v_enabled {
                preview_v.clear();
            }
            if let Some(cap) = desktop.as_mut() {
                cap.set_layers(h_layers);
                cap.set_vertical_layers(v_enabled, v_layers);
                if cap.recomposite_now().unwrap_or(false) {
                    if cap.copy_preview_to(&preview).is_ok() {
                        notify_preview_wake(&preview_wake);
                    }
                    if v_enabled && cap.copy_vertical_preview_to(&preview_v).is_ok() {
                        notify_preview_wake(&preview_v_wake);
                    }
                }
            }
            cmd_dirty = true;
        }

        if let Some(transform) = pending_transform {
            state.capture_transform = transform;
            if let Some(cap) = desktop.as_mut() {
                cap.set_transform(transform);
                // Re-compone y despierta el hilo de preview al instante (< 1 ms) al arrastrar.
                if cap.recomposite_now().unwrap_or(false) {
                    if cap.copy_preview_to(&preview).is_ok() {
                        notify_preview_wake(&preview_wake);
                    }
                    if cap.vertical_enabled() && cap.copy_vertical_preview_to(&preview_v).is_ok() {
                        notify_preview_wake(&preview_v_wake);
                    }
                }
            }
            cmd_dirty = true;
        }

        let skip_idle_capture =
            active.is_none() && preview_paused.load(Ordering::Acquire);
        if skip_idle_capture && desktop.is_some() {
            // Al pausar el preview o minimizar sin salida activa, soltamos `IDXGIOutputDuplication`
            // para que Windows DWM mantenga libres los planos hardware MPO de vídeo (Chrome/juegos).
            desktop = None;
            capture_retry_attempts = 0;
            capture_lost_since = None;
        }

        if !skip_idle_capture && desktop.is_none() && Instant::now() >= next_capture_retry {
            desktop = open_desktop_capture(
                &gpu,
                &preview,
                &preview_wake,
                &preview_v,
                &preview_v_wake,
                state.selected_display_index(),
                state.video.width,
                state.video.height,
                state.capture_transform,
                current_h_layers.as_deref(),
                current_v_enabled,
                &current_v_layers,
                &mut last_capture_err,
            );
            if let Some(cap) = desktop.as_ref() {
                state.active_desktop_size = cap.desktop_size();
                capture_retry_attempts = 0;
                capture_lost_since = None;
                cmd_dirty = true;
            } else {
                let wait = capture_retry_backoff(capture_retry_attempts);
                capture_retry_attempts = capture_retry_attempts.saturating_add(1);
                next_capture_retry = Instant::now() + wait;
            }
        }

        let mut capture_lost = false;
        let need_nv12 = active.is_some();
        if !skip_idle_capture
            && let Some(cap) = desktop.as_mut()
        {
            let timeout_ms = if need_nv12 {
                4
            } else if woke_from_cmd {
                0
            } else {
                4
            };
            match cap.capture_frame(timeout_ms, need_nv12) {
                Ok(_) => {
                    let cur_size = cap.desktop_size();
                    if cur_size != state.active_desktop_size {
                        state.active_desktop_size = cur_size;
                        cmd_dirty = true;
                    }
                    let live_sizes = cap.live_source_sizes();
                    if live_sizes != state.live_source_sizes {
                        state.live_source_sizes = live_sizes;
                        cmd_dirty = true;
                    }
                    if !preview_paused.load(Ordering::Acquire) {
                        if let Err(err) = cap.copy_preview_to(&preview) {
                            log::warn!("GPUI copy_preview_to failed: {err}");
                        } else {
                            notify_preview_wake(&preview_wake);
                        }
                        if cap.vertical_enabled() {
                            if let Err(err) = cap.copy_vertical_preview_to(&preview_v) {
                                log::warn!("GPUI copy_vertical_preview_to failed: {err}");
                            } else {
                                notify_preview_wake(&preview_v_wake);
                            }
                        }
                    }
                }
                Err(err) => {
                    log::warn!("GPUI DesktopCapture::capture_frame error ({err}); resetting");
                    capture_lost = true;
                }
            }
        }
        if capture_lost {
            capture_retry_attempts = 0;
            capture_lost_since.get_or_insert_with(Instant::now);
            // Al entrar o salir de pantalla completa exclusiva (ej. Valorant), Windows invalida
            // `IDXGIOutputDuplication` (`DXGI_ERROR_ACCESS_LOST`). Intentamos reconectar al instante
            // antes de esperar backoff para no cortar la grabación, directo ni Replay Buffer.
            // Suelta la duplicación anterior antes de solicitar otra sobre el mismo monitor.
            drop(desktop.take());
            desktop = open_desktop_capture(
                &gpu,
                &preview,
                &preview_wake,
                &preview_v,
                &preview_v_wake,
                state.selected_display_index(),
                state.video.width,
                state.video.height,
                state.capture_transform,
                current_h_layers.as_deref(),
                current_v_enabled,
                &current_v_layers,
                &mut last_capture_err,
            );
            if let Some(cap) = desktop.as_ref() {
                state.active_desktop_size = cap.desktop_size();
                capture_lost_since = None;
                cmd_dirty = true;
            } else {
                next_capture_retry = Instant::now() + capture_retry_backoff(0);
            }
        }

        // Drena siempre WASAPI (sistema + micrófono) para vúmetros en vivo y grabación.
        audio_monitor.pump_inputs(&mut state);

        if let Some(pipeline) = active.as_mut() {
            let step_res = if let Some(cap) = desktop.as_mut()
                && cap.prepare_nv12_for_encode()
            {
                capture_lost_since = None;
                step_pipeline_frame(pipeline, cap, &mut audio_monitor, &mut state)
            } else {
                // Transición de pantalla completa / UAC / cambio de modo DXGI: mantenemos vivo
                // el pipeline mientras reconecta (hasta 15 s) sin abortar la grabación ni el stream.
                let lost_for = capture_lost_since
                    .get_or_insert_with(Instant::now)
                    .elapsed();
                if lost_for >= Duration::from_secs(15) {
                    Err("Desktop capture lost during active output".to_string())
                } else {
                    // Seguimos codificando audio al reloj real mientras reconecta DXGI para que
                    // el directo/grabación no pierda sonido ni acumule desfase A/V al volver.
                    let elapsed_ms = pipeline
                        .started
                        .elapsed()
                        .as_millis()
                        .min(u128::from(u32::MAX)) as u32;
                    let res = step_pipeline_audio(pipeline, &mut audio_monitor, elapsed_ms);
                    state.peaks = audio_monitor.mixer.take_peaks();
                    res
                }
            };

            let async_rec_err = pipeline
                .recorder
                .as_ref()
                .and_then(|r| r.recorder_error.lock().clone());
            if let Err(err) = step_res {
                log::error!("GPUI output pipeline frame step failed: {err}");
                if let Some(pipeline_owned) = active.take() {
                    let _ = finalize_pipeline(pipeline_owned);
                }
                state.stream_phase = StreamPhase::Idle;
                state.stream_kbps = 0;
                state.stream_elapsed_secs = 0;
                state.stream_dropped_frames = 0;
                state.dest_statuses.clear();
                state.replay_active = false;
                state.replay_buffered_secs = 0;
                state.fail_to_idle(err);
                cmd_dirty = true;
            } else if let Some(err) = async_rec_err {
                log::error!("GPUI recorder background writer error: {err}");
                if pipeline.broadcaster.is_some() || pipeline.replay_buffer.is_some() {
                    detach_recorder_only(pipeline, &mut state, &snapshot);
                    state.last_error = Some(err);
                } else {
                    if let Some(pipeline_owned) = active.take() {
                        let _ = finalize_pipeline(pipeline_owned);
                    }
                    state.fail_to_idle(err);
                }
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
            Some(rec) => Duration::from_nanos(1_000_000_000 / u64::from(rec.video.fps.max(1))),
            None => IDLE_CAPTURE_PERIOD,
        };
        next_tick += period;
        let now = Instant::now();
        if next_tick > now {
            if active.is_none() {
                if let Ok(cmd) = cmd_rx.recv_timeout(next_tick - now) {
                    woke_cmd = Some(cmd);
                    next_tick = Instant::now();
                }
            } else {
                std::thread::sleep(next_tick - now);
            }
        } else if now.duration_since(next_tick) > period * 4 {
            next_tick = now;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn open_desktop_capture(
    gpu: &GpuDevice,
    preview: &PreviewFrameSlot,
    preview_wake: &(Mutex<u64>, Condvar),
    preview_v: &PreviewFrameSlot,
    preview_v_wake: &(Mutex<u64>, Condvar),
    output_index: u32,
    width: u32,
    height: u32,
    transform: CaptureTransform,
    h_layers: Option<&[LayerSpec]>,
    v_enabled: bool,
    v_layers: &[LayerSpec],
    last_err: &mut Option<String>,
) -> Option<DesktopCapture> {
    match DesktopCapture::new_for_output(gpu, output_index, width, height) {
        Ok(mut cap) => {
            if last_err.take().is_some() {
                log::info!(
                    "DesktopCapture recovered on output {output_index} ({width}x{height})"
                );
            }
            cap.set_transform(transform);
            if let Some(layers) = h_layers {
                cap.set_layers(layers.to_vec());
            }
            cap.set_vertical_layers(v_enabled, v_layers.to_vec());
            for _ in 0..5 {
                if cap.capture_frame(10, false).is_err() || cap.has_captured_frame() {
                    break;
                }
            }
            if !cap.has_captured_frame() && h_layers.is_some() {
                let _ = cap.recomposite_now();
            }
            if cap.copy_preview_to(preview).is_ok() {
                notify_preview_wake(preview_wake);
            }
            if v_enabled && cap.copy_vertical_preview_to(preview_v).is_ok() {
                notify_preview_wake(preview_v_wake);
            }
            Some(cap)
        }
        Err(err) => {
            let key = format!("out={output_index}:{err}");
            if last_err.as_deref() != Some(key.as_str()) {
                log::warn!(
                    "DesktopCapture failed on output {output_index} ({width}x{height}): {err} (retrying quietly)"
                );
                *last_err = Some(key);
            }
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

/// Tope seguro de bitrate de vídeo (kbps) impuesto por los destinos RTMP activos.
///
/// Para Twitch se reserva margen para el audio AAC (8,000 kbps de vídeo + 160 kbps audio
/// queda cómodamente dentro del límite ~8,500 kbps de Twitch ingest para evitar `Unstable`).
fn stream_bitrate_cap_kbps(dests: &[Destination]) -> Option<u32> {
    dests
        .iter()
        .filter(|d| d.enabled && d.is_configured())
        .map(|d| match d.platform {
            Platform::Twitch => 8_000,
            other => other.max_bitrate_kbps(),
        })
        .filter(|&cap| cap < u32::MAX)
        .min()
}

fn effective_stream_bitrate_kbps(requested_kbps: u32, dests: &[Destination]) -> u32 {
    let capped = match stream_bitrate_cap_kbps(dests) {
        Some(cap) => requested_kbps.min(cap),
        None => requested_kbps,
    };
    capped.clamp(VIDEO_BITRATE_MIN_KBPS, VIDEO_BITRATE_MAX_KBPS)
}

fn create_pipeline(
    gpu: &GpuDevice,
    state: &GpuiRecorderState,
    desktop: Option<&mut DesktopCapture>,
    audio_monitor: &mut AudioMonitor,
    force_h264: bool,
    override_video_bitrate_kbps: Option<u32>,
) -> Result<ActivePipeline, String> {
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

    let mut video = state.video.sanitized();
    if let Some(target_kbps) = override_video_bitrate_kbps {
        let clamped = target_kbps.clamp(VIDEO_BITRATE_MIN_KBPS, VIDEO_BITRATE_MAX_KBPS);
        if video.video_bitrate_kbps != clamped {
            log::info!(
                "Using stream video bitrate {} kbps (recording preset: {} kbps)",
                clamped,
                video.video_bitrate_kbps
            );
            video.video_bitrate_kbps = clamped;
        }
    }
    audio_monitor.flush_for_recording(
        &state.system_devices,
        state.selected_system_device_id.as_deref(),
        state.selected_mic_device_id.as_deref(),
    );

    let aac_encoder = if audio_monitor.has_any_source() {
        Some(WindowsAacEncoder::new(video.audio_bitrate_bps())?)
    } else {
        log::warn!("No WASAPI audio devices opened; encoding video only");
        None
    };

    let want_hevc = video.hevc && !force_h264;
    let encoder = WindowsH264Encoder::new(
        gpu,
        H264EncoderConfig {
            width: video.width,
            height: video.height,
            fps: video.fps,
            bitrate_bps: video.video_bitrate_bps(),
            hevc: want_hevc,
        },
    )?;
    let actual_hevc = encoder.is_hevc();

    let info = StreamInfo {
        width: video.width,
        height: video.height,
        fps: video.fps,
        video_kbps: video.video_bitrate_kbps,
        audio_kbps: if aac_encoder.is_some() {
            video.audio_bitrate_kbps
        } else {
            0
        },
        hevc: actual_hevc,
    };
    let mut headers = Headers::default();
    headers.update(&flv::metadata_packet(&info));
    if aac_encoder.is_some() {
        headers.update(&flv::audio_sequence_header());
    }

    Ok(ActivePipeline {
        video,
        actual_hevc,
        encoder,
        secondary: None,
        vertical: None,
        aac_encoder,
        aac_sys_encoder: None,
        aac_mic_encoder: None,
        multitrack_audio: false,
        limiter: Limiter::default(),
        limiter_sys: Limiter::default(),
        limiter_mic: Limiter::default(),
        headers,
        recorder: None,
        broadcaster: None,
        replay_buffer: None,
        started: Instant::now(),
        frame_idx: 0,
        last_video_pts_ms: 0,
        encoded_video_frames: 0,
        encoded_audio_packets: 0,
        emitted_audio_frames: 0,
        limiter_discarded: 0,
        pcm_buf: Vec::with_capacity(AUDIO_SAMPLE_RATE as usize / 10),
        _timer_guard: ::platform::windows::HighResTimerGuard::acquire_1ms(),
    })
}

fn create_secondary_encoder(
    gpu: &GpuDevice,
    base_video: VideoOutputConfig,
    has_audio: bool,
    target: SecondaryTarget,
    bitrate_kbps: u32,
    want_hevc: bool,
) -> Result<SecondaryEncoder, String> {
    let clamped_kbps = bitrate_kbps.clamp(VIDEO_BITRATE_MIN_KBPS, VIDEO_BITRATE_MAX_KBPS);
    let encoder = WindowsH264Encoder::new(
        gpu,
        H264EncoderConfig {
            width: base_video.width,
            height: base_video.height,
            fps: base_video.fps,
            bitrate_bps: clamped_kbps.saturating_mul(1000),
            hevc: want_hevc,
        },
    )?;
    let actual_hevc = encoder.is_hevc();
    let info = StreamInfo {
        width: base_video.width,
        height: base_video.height,
        fps: base_video.fps,
        video_kbps: clamped_kbps,
        audio_kbps: if has_audio {
            base_video.audio_bitrate_kbps
        } else {
            0
        },
        hevc: actual_hevc,
    };
    let mut headers = Headers::default();
    headers.update(&flv::metadata_packet(&info));
    if has_audio {
        headers.update(&flv::audio_sequence_header());
    }
    log::info!(
        "Started secondary hardware encoder for {:?}: {} · {} kbps",
        target,
        if actual_hevc { "HEVC" } else { "H.264" },
        clamped_kbps
    );
    Ok(SecondaryEncoder {
        target,
        encoder,
        actual_hevc,
        video_kbps: clamped_kbps,
        headers,
    })
}

fn ensure_vertical_branch<'a>(
    gpu: &GpuDevice,
    pipeline: &'a mut ActivePipeline,
) -> Result<&'a mut VerticalBranch, String> {
    if pipeline.vertical.is_none() {
        let v_kbps = 6_000u32;
        let encoder = WindowsH264Encoder::new(
            gpu,
            H264EncoderConfig {
                width: 1080,
                height: 1920,
                fps: pipeline.video.fps,
                bitrate_bps: v_kbps * 1000,
                hevc: false,
            },
        )?;
        let info = StreamInfo {
            width: 1080,
            height: 1920,
            fps: pipeline.video.fps,
            video_kbps: v_kbps,
            audio_kbps: if pipeline.aac_encoder.is_some() {
                pipeline.video.audio_bitrate_kbps
            } else {
                0
            },
            hevc: false,
        };
        let mut headers = Headers::default();
        headers.update(&flv::metadata_packet(&info));
        if pipeline.aac_encoder.is_some() {
            headers.update(&flv::audio_sequence_header());
        }
        log::info!(
            "Started 9:16 vertical hardware encoder: 1080x1920 @ {} fps · {} kbps H.264",
            pipeline.video.fps,
            v_kbps
        );
        pipeline.vertical = Some(VerticalBranch {
            encoder,
            headers,
            recorder: None,
            broadcaster: None,
            encoded_frames: 0,
        });
    }
    Ok(pipeline.vertical.as_mut().expect("vertical branch initialized"))
}

fn attach_recorder(
    gpu: &GpuDevice,
    pipeline: &mut ActivePipeline,
    state: &mut GpuiRecorderState,
    vertical_ready: bool,
) -> Result<(), String> {
    state.begin_recording()?;
    let multitrack_audio = state.multitrack_audio && pipeline.aac_encoder.is_some();
    if multitrack_audio && pipeline.aac_sys_encoder.is_none() {
        pipeline.aac_sys_encoder = Some(WindowsAacEncoder::new(pipeline.video.audio_bitrate_bps())?);
        pipeline.aac_mic_encoder = Some(WindowsAacEncoder::new(pipeline.video.audio_bitrate_bps())?);
        pipeline.limiter_sys.reset();
        pipeline.limiter_mic.reset();
    }
    pipeline.multitrack_audio = multitrack_audio;

    // Si ya hay un directo activo y el usuario activó el modo de 2 encoders separados,
    // abrimos un encoder dedicado con los ajustes de grabación (códec/bitrate propio).
    let rec_video = state.video.sanitized();
    let need_separate_rec = pipeline.broadcaster.is_some()
        && state.separate_stream_encoder
        && pipeline.secondary.is_none()
        && (rec_video.video_bitrate_kbps != pipeline.video.video_bitrate_kbps
            || rec_video.hevc != pipeline.actual_hevc);

    let (rec_info, rec_headers) = if need_separate_rec {
        let sec = create_secondary_encoder(
            gpu,
            pipeline.video,
            pipeline.aac_encoder.is_some(),
            SecondaryTarget::Recorder,
            rec_video.video_bitrate_kbps,
            rec_video.hevc,
        )?;
        let info = StreamInfo {
            width: pipeline.video.width,
            height: pipeline.video.height,
            fps: pipeline.video.fps,
            video_kbps: sec.video_kbps,
            audio_kbps: if pipeline.aac_encoder.is_some() {
                pipeline.video.audio_bitrate_kbps
            } else {
                0
            },
            hevc: sec.actual_hevc,
        };
        let hdrs = sec.headers.clone();
        pipeline.secondary = Some(sec);
        (info, hdrs)
    } else {
        (pipeline.stream_info(), pipeline.headers.clone())
    };

    let workers = OutputWorkers::default();
    let noop_kf = Arc::new(|_, _| {});
    let audio_tracks = if multitrack_audio { 3 } else { 1 };
    let active_subject = ::platform::windows::devices::detect_active_app_label();
    let preset_tag = SimpleOutputPreset::tag_for(state.video, state.pause_preview_on_record);
    let filename_meta = RecordingFilenameMeta {
        subject: active_subject.clone(),
        preset_tag: Some(preset_tag.to_string()),
    };
    let recorder = Recorder::start_with_options(
        &state.output_dir,
        rec_info,
        rec_headers,
        noop_kf,
        &workers,
        audio_tracks,
        filename_meta,
    )
    .map_err(|e| format!("Recorder::start failed: {e}"))?;
    let mp4_path = recorder.path.clone();
    let recorder_error = Arc::clone(&recorder.error);
    let recorder_bytes = Arc::clone(&recorder.bytes);

    pipeline.recorder = Some(ActiveRecorder::new(
        recorder,
        workers,
        mp4_path,
        recorder_error,
        recorder_bytes,
    ));
    state.recording_paused = false;

    // Grabación paralela MP4 Vertical (1080×1920) en subcarpeta `vertical/` si está habilitada.
    if state.record_vertical && vertical_ready {
        let v_dir = Path::new(&state.output_dir).join("vertical");
        let _ = std::fs::create_dir_all(&v_dir);
        let v_dir_str = v_dir.to_string_lossy().to_string();
        let audio_kbps = if pipeline.aac_encoder.is_some() {
            pipeline.video.audio_bitrate_kbps
        } else {
            0
        };
        let v_info = StreamInfo {
            width: 1080,
            height: 1920,
            fps: pipeline.video.fps,
            video_kbps: 6_000,
            audio_kbps,
            hevc: false,
        };
        let vert = ensure_vertical_branch(gpu, pipeline)?;
        let v_workers = OutputWorkers::default();
        let v_noop_kf = Arc::new(|_, _| {});
        let v_filename_meta = RecordingFilenameMeta {
            subject: active_subject,
            preset_tag: Some(preset_tag.to_string()),
        };
        let v_rec = Recorder::start_with_options(
            &v_dir_str,
            v_info,
            vert.headers.clone(),
            v_noop_kf,
            &v_workers,
            1,
            v_filename_meta,
        )
        .map_err(|e| format!("Vertical Recorder::start failed: {e}"))?;
        let v_mp4_path = v_rec.path.clone();
        let v_rec_err = Arc::clone(&v_rec.error);
        let v_rec_bytes = Arc::clone(&v_rec.bytes);
        vert.recorder = Some(ActiveRecorder::new(
            v_rec,
            v_workers,
            v_mp4_path,
            v_rec_err,
            v_rec_bytes,
        ));
    }
    Ok(())
}

fn attach_broadcaster(
    gpu: &GpuDevice,
    pipeline: &mut ActivePipeline,
    state: &mut GpuiRecorderState,
    dests: &[Destination],
    force_h264: bool,
    effective_kbps: u32,
    vertical_ready: bool,
) -> Result<(), String> {
    let active_dests: Vec<Destination> = dests
        .iter()
        .filter(|d| d.enabled && d.is_configured())
        .map(Destination::for_stream)
        .collect();
    if active_dests.is_empty() {
        return Err(tr(
            "Activa y configura al menos un destino con URL y clave de emisión.",
            "Enable and configure at least one destination with a server URL and stream key.",
        )
        .to_string());
    }

    let (vert_dests, horiz_dests): (Vec<Destination>, Vec<Destination>) = active_dests
        .into_iter()
        .partition(|d| d.canvas == Canvas::Vertical);

    if !vert_dests.is_empty() && !vertical_ready {
        return Err(tr(
            "Activa el lienzo Vertical en la barra superior para emitir a destinos verticales (TikTok / Instagram).",
            "Enable the Vertical canvas in the top bar to stream to vertical destinations (TikTok / Instagram).",
        )
        .to_string());
    }

    if !horiz_dests.is_empty() {
        let need_separate_stream = pipeline.recorder.is_some()
            && state.separate_stream_encoder
            && pipeline.secondary.is_none()
            && ((force_h264 && pipeline.actual_hevc)
                || effective_kbps != pipeline.video.video_bitrate_kbps);

        let (bc_hevc, bc_headers) = if need_separate_stream {
            let want_hevc = state.video.hevc && !force_h264;
            let sec = create_secondary_encoder(
                gpu,
                pipeline.video,
                pipeline.aac_encoder.is_some(),
                SecondaryTarget::Broadcaster,
                effective_kbps,
                want_hevc,
            )?;
            let actual_hevc = sec.actual_hevc;
            let hdrs = sec.headers.clone();
            pipeline.secondary = Some(sec);
            (actual_hevc, hdrs)
        } else {
            if pipeline.actual_hevc && !horiz_dests.iter().all(|d| d.platform.supports_hevc()) {
                return Err(tr(
                    "La grabación actual usa HEVC (H.265), pero un destino solo admite H.264. Detén la grabación, cambia a H.264 o activa «Encoder separado» en Configuración → Stream.",
                    "Current recording uses HEVC (H.265), but a destination only supports H.264. Stop recording, switch to H.264, or enable 'Separate encoder' in Settings → Stream.",
                )
                .to_string());
            }
            (pipeline.actual_hevc, pipeline.headers.clone())
        };

        let workers = OutputWorkers::default();
        let noop_kf = Arc::new(|_, _| {});
        let options = BroadcastOptions {
            hevc: bc_hevc,
            auto_reconnect: true,
            max_reconnect_attempts: None,
            video_tracks: 1,
        };
        let broadcaster = Broadcaster::start(
            workers.clone(),
            &horiz_dests,
            options,
            bc_headers,
            noop_kf,
        );
        pipeline.broadcaster = Some(ActiveBroadcaster {
            broadcaster,
            workers,
            started: Instant::now(),
        });
    }

    if !vert_dests.is_empty() {
        let vert = ensure_vertical_branch(gpu, pipeline)?;
        let v_workers = OutputWorkers::default();
        let v_noop_kf = Arc::new(|_, _| {});
        let v_options = BroadcastOptions {
            hevc: false,
            auto_reconnect: true,
            max_reconnect_attempts: None,
            video_tracks: 1,
        };
        let v_bc = Broadcaster::start(
            v_workers.clone(),
            &vert_dests,
            v_options,
            vert.headers.clone(),
            v_noop_kf,
        );
        vert.broadcaster = Some(ActiveBroadcaster {
            broadcaster: v_bc,
            workers: v_workers,
            started: Instant::now(),
        });
    }

    state.stream_phase = StreamPhase::Live;
    state.stream_elapsed_secs = 0;
    state.stream_kbps = 0;
    state.stream_dropped_frames = 0;
    state.last_error = None;
    refresh_pipeline_stream_telemetry(pipeline, state);
    Ok(())
}

fn refresh_pipeline_stream_telemetry(pipeline: &ActivePipeline, state: &mut GpuiRecorderState) {
    let mut total_kbps = 0u32;
    let mut total_dropped = 0u64;
    let mut elapsed_secs = 0u64;
    let mut list = Vec::new();

    for bc in pipeline
        .broadcaster
        .iter()
        .chain(pipeline.vertical.as_ref().and_then(|v| v.broadcaster.as_ref()))
    {
        elapsed_secs = elapsed_secs.max(bc.started.elapsed().as_secs());
        for st in bc.broadcaster.statuses() {
            let kbps = st.kbps.load(Ordering::Relaxed);
            let dropped = st.dropped_frames.load(Ordering::Relaxed);
            let total = st.total_frames.load(Ordering::Relaxed);
            total_kbps = total_kbps.saturating_add(kbps);
            total_dropped = total_dropped.saturating_add(dropped);
            list.push(DestLiveStatus {
                dest_id: st.id,
                state: st.state(),
                kbps,
                dropped_frames: dropped,
                total_frames: total,
            });
        }
    }
    state.stream_elapsed_secs = elapsed_secs;
    state.stream_kbps = total_kbps;
    state.stream_dropped_frames = total_dropped;
    state.dest_statuses = list;
}

fn push_encoded_frames(
    headers: &mut Headers,
    mut recorder: Option<&mut ActiveRecorder>,
    broadcaster: Option<&Broadcaster>,
    mut replay_buffer: Option<&mut ReplayBuffer>,
    frames: Vec<EncodedFrame>,
    encoded_count: &mut u32,
) {
    for f in frames {
        if let Some(avcc) = f.avcc_header {
            let hdr = flv::video_sequence_header_track(&avcc, f.hevc, 0);
            headers.update(&hdr);
            if let Some(rec) = recorder.as_deref_mut() {
                rec.push_video(&hdr);
            }
            if let Some(bc) = broadcaster {
                bc.push(&hdr);
            }
            if let Some(rb) = replay_buffer.as_deref_mut() {
                rb.push(&hdr);
            }
        }
        if let Some(pkt) = flv::video_frame_track(
            f.avcc_data.len(),
            f.keyframe,
            f.pts_ms,
            0,
            f.hevc,
            0,
            |dst| {
                dst.extend_from_slice(&f.avcc_data);
                true
            },
        ) {
            if let Some(rec) = recorder.as_deref_mut() {
                rec.push_video(&pkt);
            }
            if let Some(bc) = broadcaster {
                bc.push(&pkt);
            }
            if let Some(rb) = replay_buffer.as_deref_mut() {
                rb.push(&pkt);
            }
            *encoded_count += 1;
        }
    }
}

/// Calcula el timestamp de vídeo (`pts_ms`) anclado al reloj real (`elapsed_ms`)
/// garantizando monotonicidad estricta para evitar deriva A/V ante tirones o reconexiones DXGI.
fn next_wall_clock_pts_ms(frame_idx: u32, elapsed_ms: u64, last_video_pts_ms: u32) -> u32 {
    if frame_idx == 0 {
        return 0;
    }
    let clamped = elapsed_ms.min(u64::from(u32::MAX)) as u32;
    clamped.max(last_video_pts_ms.saturating_add(1))
}

/// Calcula cuántas muestras de audio a `sample_rate` deben haberse emitido hasta `clock_ms`
/// (+1 periodo de frame) para mantener audio y vídeo sincronizados con el mismo reloj real.
fn wall_clock_audio_needed(
    clock_ms: u32,
    fps: u64,
    sample_rate: u32,
    emitted_audio_frames: usize,
) -> usize {
    let frame_ms = 1000 / fps.max(1);
    let target_audio_ms = u64::from(clock_ms).saturating_add(frame_ms);
    let target_total = (target_audio_ms * u64::from(sample_rate) / 1000) as usize;
    target_total.saturating_sub(emitted_audio_frames)
}

fn step_pipeline_audio(
    pipeline: &mut ActivePipeline,
    audio_monitor: &mut AudioMonitor,
    clock_ms: u32,
) -> Result<(), String> {
    let fps = u64::from(pipeline.video.fps.max(1));
    let want_multitrack = pipeline.recorder.is_some() && pipeline.multitrack_audio;
    let mut remaining = wall_clock_audio_needed(
        clock_ms,
        fps,
        AUDIO_SAMPLE_RATE,
        pipeline.emitted_audio_frames,
    );
    // Trocear recuperaciones largas (ej. micro-corte o reconexión) en bloques de <= 250 ms.
    const MAX_AUDIO_CHUNK: usize = (AUDIO_SAMPLE_RATE as usize) / 4;

    while remaining > 0 {
        let Some(aac) = pipeline.aac_encoder.as_mut() else {
            break;
        };
        let needed = remaining.min(MAX_AUDIO_CHUNK);
        remaining -= needed;

        let lookahead_rem = LIMITER_LOOKAHEAD.saturating_sub(pipeline.limiter_discarded);
        let pull = needed + lookahead_rem;

        audio_monitor.mix_f32.clear();
        if want_multitrack {
            audio_monitor.track_sys_f32.clear();
            audio_monitor.track_mic_f32.clear();
            audio_monitor.mixer.mix_exact_f32_multitrack(
                pull,
                &mut audio_monitor.mix_f32,
                &mut audio_monitor.track_sys_f32,
                &mut audio_monitor.track_mic_f32,
            );
            pipeline.limiter.process(&mut audio_monitor.mix_f32);
            pipeline.limiter_sys.process(&mut audio_monitor.track_sys_f32);
            pipeline.limiter_mic.process(&mut audio_monitor.track_mic_f32);
        } else {
            audio_monitor
                .mixer
                .mix_exact_f32(pull, &mut audio_monitor.mix_f32);
            pipeline.limiter.process(&mut audio_monitor.mix_f32);
        }

        let skip = lookahead_rem.min(audio_monitor.mix_f32.len());
        pipeline.limiter_discarded += skip;
        let emit_slice = &audio_monitor.mix_f32[skip..];
        pipeline.pcm_buf.clear();
        mixer::f32_stereo_to_i16(emit_slice, &mut pipeline.pcm_buf);
        pipeline.emitted_audio_frames += emit_slice.len();

        for pkt in aac.encode_pcm_i16(&pipeline.pcm_buf)? {
            let media_pkt = flv::audio_frame_track(&pkt.data, pkt.pts_ms, 0);
            if let Some(rec) = pipeline.recorder.as_mut() {
                rec.push_audio(&media_pkt);
            }
            if let Some(bc) = pipeline.broadcaster.as_ref() {
                bc.broadcaster.push(&media_pkt);
            }
            if let Some(rb) = pipeline.replay_buffer.as_mut() {
                rb.push(&media_pkt);
            }
            if let Some(vert) = pipeline.vertical.as_mut() {
                if let Some(vrec) = vert.recorder.as_mut() {
                    vrec.push_audio(&media_pkt);
                }
                if let Some(vbc) = vert.broadcaster.as_ref() {
                    vbc.broadcaster.push(&media_pkt);
                }
            }
            pipeline.encoded_audio_packets += 1;
        }

        if want_multitrack {
            if let Some(aac_sys) = pipeline.aac_sys_encoder.as_mut() {
                let sys_slice = &audio_monitor.track_sys_f32[skip..];
                pipeline.pcm_buf.clear();
                mixer::f32_stereo_to_i16(sys_slice, &mut pipeline.pcm_buf);
                for pkt in aac_sys.encode_pcm_i16(&pipeline.pcm_buf)? {
                    if let Some(rec) = pipeline.recorder.as_mut() {
                        rec.push_audio(&flv::audio_frame_track(&pkt.data, pkt.pts_ms, 1));
                        pipeline.encoded_audio_packets += 1;
                    }
                }
            }
            if let Some(aac_mic) = pipeline.aac_mic_encoder.as_mut() {
                let mic_slice = &audio_monitor.track_mic_f32[skip..];
                pipeline.pcm_buf.clear();
                mixer::f32_stereo_to_i16(mic_slice, &mut pipeline.pcm_buf);
                for pkt in aac_mic.encode_pcm_i16(&pipeline.pcm_buf)? {
                    if let Some(rec) = pipeline.recorder.as_mut() {
                        rec.push_audio(&flv::audio_frame_track(&pkt.data, pkt.pts_ms, 2));
                        pipeline.encoded_audio_packets += 1;
                    }
                }
            }
        }
    }
    Ok(())
}

fn step_pipeline_frame(
    pipeline: &mut ActivePipeline,
    cap: &mut DesktopCapture,
    audio_monitor: &mut AudioMonitor,
    state: &mut GpuiRecorderState,
) -> Result<(), String> {
    let elapsed_ms = pipeline.started.elapsed().as_millis() as u64;
    let pts_ms = next_wall_clock_pts_ms(pipeline.frame_idx, elapsed_ms, pipeline.last_video_pts_ms);
    pipeline.last_video_pts_ms = pts_ms;
    // Encode 100% zero-copy en GPU directamente desde la textura NV12 en VRAM.
    let frames = pipeline.encoder.encode_texture(cap.nv12_texture(), pts_ms)?;
    let sec_target = pipeline.secondary.as_ref().map(|s| s.target);
    let primary_rec = match sec_target {
        None | Some(SecondaryTarget::Broadcaster) => pipeline.recorder.as_mut(),
        Some(SecondaryTarget::Recorder) => None,
    };
    let primary_bc = match sec_target {
        None | Some(SecondaryTarget::Recorder) => pipeline.broadcaster.as_ref().map(|b| &b.broadcaster),
        Some(SecondaryTarget::Broadcaster) => None,
    };
    push_encoded_frames(
        &mut pipeline.headers,
        primary_rec,
        primary_bc,
        pipeline.replay_buffer.as_mut(),
        frames,
        &mut pipeline.encoded_video_frames,
    );
    if let Some(sec) = pipeline.secondary.as_mut() {
        let sec_frames = sec.encoder.encode_texture(cap.nv12_texture(), pts_ms)?;
        let mut sec_count = 0u32;
        match sec.target {
            SecondaryTarget::Broadcaster => {
                push_encoded_frames(
                    &mut sec.headers,
                    None,
                    pipeline.broadcaster.as_ref().map(|b| &b.broadcaster),
                    None,
                    sec_frames,
                    &mut sec_count,
                );
            }
            SecondaryTarget::Recorder => {
                push_encoded_frames(
                    &mut sec.headers,
                    pipeline.recorder.as_mut(),
                    None,
                    None,
                    sec_frames,
                    &mut sec_count,
                );
            }
        }
    }
    if let Some(vert) = pipeline.vertical.as_mut()
        && cap.vertical_enabled()
    {
        let v_nv12 = cap.convert_vertical_to_nv12()?;
        let v_frames = vert.encoder.encode_texture(v_nv12, pts_ms)?;
        push_encoded_frames(
            &mut vert.headers,
            vert.recorder.as_mut(),
            vert.broadcaster.as_ref().map(|b| &b.broadcaster),
            None,
            v_frames,
            &mut vert.encoded_frames,
        );
    }

    step_pipeline_audio(pipeline, audio_monitor, pts_ms)?;

    pipeline.frame_idx += 1;
    let elapsed = pipeline.started.elapsed();
    let secs_f = elapsed.as_secs_f32();
    state.fps = if secs_f > 0.05 {
        (pipeline.frame_idx as f32) / secs_f
    } else {
        pipeline.video.fps as f32
    };
    if let Some(rec) = pipeline.recorder.as_ref() {
        state.elapsed_secs = rec.active_elapsed_secs();
        state.bytes_written = rec.recorder_bytes.load(Ordering::Relaxed);
        state.recording_paused = rec.paused;
    } else {
        state.recording_paused = false;
    }
    if let Some(rb) = pipeline.replay_buffer.as_ref() {
        state.replay_active = true;
        state.replay_buffered_secs = rb.buffered_ms() / 1000;
    } else {
        state.replay_active = false;
        state.replay_buffered_secs = 0;
    }
    if pipeline.broadcaster.is_some()
        || pipeline
            .vertical
            .as_ref()
            .is_some_and(|v| v.broadcaster.is_some())
    {
        refresh_pipeline_stream_telemetry(pipeline, state);
    }
    state.peaks = audio_monitor.mixer.take_peaks();
    Ok(())
}

fn detach_recorder_only(
    pipeline: &mut ActivePipeline,
    state: &mut GpuiRecorderState,
    snapshot: &Arc<Mutex<EngineSnapshot>>,
) {
    let Some(mut rec) = pipeline.recorder.take() else {
        return;
    };
    state.recording_paused = false;
    if state.begin_stopping().is_ok() {
        publish_snapshot(snapshot, state);
    }
    if pipeline
        .secondary
        .as_ref()
        .is_some_and(|s| s.target == SecondaryTarget::Recorder)
        && let Some(mut sec) = pipeline.secondary.take()
        && let Ok(tail) = sec.encoder.finish()
    {
        let mut c = 0u32;
        push_encoded_frames(&mut sec.headers, Some(&mut rec), None, None, tail, &mut c);
    }
    if let Some(vert) = pipeline.vertical.as_mut()
        && let Some(mut vrec) = vert.recorder.take()
    {
        if vert.broadcaster.is_none()
            && let Ok(tail) = vert.encoder.finish()
        {
            push_encoded_frames(
                &mut vert.headers,
                Some(&mut vrec),
                None,
                None,
                tail,
                &mut vert.encoded_frames,
            );
        }
        drop(vrec.recorder);
        vrec.workers.wait();
        if vert.broadcaster.is_none() {
            pipeline.vertical = None;
        }
    }
    let mp4_path = rec.mp4_path;
    let err_cell = rec.recorder_error;
    let workers = rec.workers;
    drop(rec.recorder);
    workers.wait();
    if let Some(err) = err_cell.lock().clone() {
        state.fail_to_idle(err);
    } else {
        let free = free_space_bytes(Path::new(&state.output_dir));
        state.finish_recording(mp4_path, free);
    }
    publish_snapshot(snapshot, state);
}

fn detach_broadcaster_only(
    pipeline: &mut ActivePipeline,
    state: &mut GpuiRecorderState,
    snapshot: &Arc<Mutex<EngineSnapshot>>,
) {
    let bc_opt = pipeline.broadcaster.take();
    let vbc_opt = pipeline
        .vertical
        .as_mut()
        .and_then(|v| v.broadcaster.take());
    if bc_opt.is_none() && vbc_opt.is_none() {
        return;
    }
    state.stream_phase = StreamPhase::Stopping;
    publish_snapshot(snapshot, state);
    if let Some(bc) = bc_opt {
        if pipeline
            .secondary
            .as_ref()
            .is_some_and(|s| s.target == SecondaryTarget::Broadcaster)
            && let Some(mut sec) = pipeline.secondary.take()
            && let Ok(tail) = sec.encoder.finish()
        {
            let mut c = 0u32;
            push_encoded_frames(&mut sec.headers, None, Some(&bc.broadcaster), None, tail, &mut c);
        }
        bc.broadcaster.stop();
        bc.workers.wait();
    }
    if let Some(vbc) = vbc_opt {
        if let Some(vert) = pipeline.vertical.as_mut()
            && vert.recorder.is_none()
            && let Ok(tail) = vert.encoder.finish()
        {
            push_encoded_frames(
                &mut vert.headers,
                None,
                Some(&vbc.broadcaster),
                None,
                tail,
                &mut vert.encoded_frames,
            );
        }
        vbc.broadcaster.stop();
        vbc.workers.wait();
        if pipeline.vertical.as_ref().is_some_and(|v| v.recorder.is_none()) {
            pipeline.vertical = None;
        }
    }
    state.stream_phase = StreamPhase::Idle;
    state.stream_elapsed_secs = 0;
    state.stream_kbps = 0;
    state.stream_dropped_frames = 0;
    state.dest_statuses.clear();
    publish_snapshot(snapshot, state);
}

fn finalize_pipeline(mut pipeline: ActivePipeline) -> (Option<Result<PathBuf, String>>, bool) {
    let mut first_err: Option<String> = None;

    let sec_target = pipeline.secondary.as_ref().map(|s| s.target);
    let primary_rec = match sec_target {
        None | Some(SecondaryTarget::Broadcaster) => pipeline.recorder.as_mut(),
        Some(SecondaryTarget::Recorder) => None,
    };
    let primary_bc = match sec_target {
        None | Some(SecondaryTarget::Recorder) => pipeline.broadcaster.as_ref().map(|b| &b.broadcaster),
        Some(SecondaryTarget::Broadcaster) => None,
    };
    match pipeline.encoder.finish() {
        Ok(tail) => {
            push_encoded_frames(
                &mut pipeline.headers,
                primary_rec,
                primary_bc,
                None,
                tail,
                &mut pipeline.encoded_video_frames,
            );
        }
        Err(err) => {
            first_err = Some(format!("Video encoder finish failed: {err}"));
        }
    }
    if let Some(mut sec) = pipeline.secondary.take() {
        match sec.encoder.finish() {
            Ok(tail) => {
                let mut c = 0u32;
                match sec.target {
                    SecondaryTarget::Broadcaster => push_encoded_frames(
                        &mut sec.headers,
                        None,
                        pipeline.broadcaster.as_ref().map(|b| &b.broadcaster),
                        None,
                        tail,
                        &mut c,
                    ),
                    SecondaryTarget::Recorder => push_encoded_frames(
                        &mut sec.headers,
                        pipeline.recorder.as_mut(),
                        None,
                        None,
                        tail,
                        &mut c,
                    ),
                }
            }
            Err(err) => {
                first_err.get_or_insert_with(|| format!("Secondary video encoder finish failed: {err}"));
            }
        }
    }

    let flush_aac_track = |aac: &mut WindowsAacEncoder,
                           limiter: &mut Limiter,
                           track: u8,
                           discarded: usize,
                           pcm_buf: &mut Vec<i16>,
                           recorder: Option<&Recorder>,
                           broadcaster: Option<&Broadcaster>,
                           encoded_audio_packets: &mut u32,
                           first_err: &mut Option<String>| {
        if discarded > 0 {
            let mut flush_buf = vec![[0.0f32; 2]; discarded];
            limiter.process(&mut flush_buf);
            pcm_buf.clear();
            mixer::f32_stereo_to_i16(&flush_buf, pcm_buf);
            match aac.encode_pcm_i16(pcm_buf) {
                Ok(pkts) => {
                    for pkt in pkts {
                        let media_pkt = flv::audio_frame_track(&pkt.data, pkt.pts_ms, track);
                        if let Some(rec) = recorder {
                            rec.push(&media_pkt);
                        }
                        if track == 0
                            && let Some(bc) = broadcaster
                        {
                            bc.push(&media_pkt);
                        }
                        *encoded_audio_packets += 1;
                    }
                }
                Err(err) => {
                    first_err.get_or_insert_with(|| format!("AAC track {track} flush failed: {err}"));
                }
            }
        }
        match aac.finish() {
            Ok(pkts) => {
                for pkt in pkts {
                    let media_pkt = flv::audio_frame_track(&pkt.data, pkt.pts_ms, track);
                    if let Some(rec) = recorder {
                        rec.push(&media_pkt);
                    }
                    if track == 0
                        && let Some(bc) = broadcaster
                    {
                        bc.push(&media_pkt);
                    }
                    *encoded_audio_packets += 1;
                }
            }
            Err(err) => {
                first_err.get_or_insert_with(|| format!("AAC track {track} finish failed: {err}"));
            }
        }
    };

    if let Some(aac) = pipeline.aac_encoder.as_mut() {
        flush_aac_track(
            aac,
            &mut pipeline.limiter,
            0,
            pipeline.limiter_discarded,
            &mut pipeline.pcm_buf,
            pipeline.recorder.as_ref().map(|r| &r.recorder),
            pipeline.broadcaster.as_ref().map(|b| &b.broadcaster),
            &mut pipeline.encoded_audio_packets,
            &mut first_err,
        );
    }
    if let Some(aac_sys) = pipeline.aac_sys_encoder.as_mut() {
        flush_aac_track(
            aac_sys,
            &mut pipeline.limiter_sys,
            1,
            pipeline.limiter_discarded,
            &mut pipeline.pcm_buf,
            pipeline.recorder.as_ref().map(|r| &r.recorder),
            None,
            &mut pipeline.encoded_audio_packets,
            &mut first_err,
        );
    }
    if let Some(aac_mic) = pipeline.aac_mic_encoder.as_mut() {
        flush_aac_track(
            aac_mic,
            &mut pipeline.limiter_mic,
            2,
            pipeline.limiter_discarded,
            &mut pipeline.pcm_buf,
            pipeline.recorder.as_ref().map(|r| &r.recorder),
            None,
            &mut pipeline.encoded_audio_packets,
            &mut first_err,
        );
    }

    if let Some(mut vert) = pipeline.vertical.take() {
        if let Ok(tail) = vert.encoder.finish() {
            push_encoded_frames(
                &mut vert.headers,
                vert.recorder.as_mut(),
                vert.broadcaster.as_ref().map(|b| &b.broadcaster),
                None,
                tail,
                &mut vert.encoded_frames,
            );
        }
        if let Some(vbc) = vert.broadcaster.take() {
            vbc.broadcaster.stop();
            vbc.workers.wait();
        }
        if let Some(vrec) = vert.recorder.take() {
            log::info!(
                "GPUI vertical recording finalized: {} frames -> {}",
                vert.encoded_frames,
                vrec.mp4_path.display()
            );
            drop(vrec.recorder);
            vrec.workers.wait();
        }
    }

    let had_stream = if let Some(bc) = pipeline.broadcaster.take() {
        bc.broadcaster.stop();
        bc.workers.wait();
        true
    } else {
        false
    };

    let rec_result = if let Some(rec) = pipeline.recorder.take() {
        let mp4_path = rec.mp4_path;
        let err_cell = rec.recorder_error;
        let workers = rec.workers;
        drop(rec.recorder);
        workers.wait();
        if let Some(err) = err_cell.lock().clone() {
            first_err.get_or_insert(err);
        }
        log::info!(
            "GPUI recording finalized: {} video frames, {} AAC packets -> {}",
            pipeline.encoded_video_frames,
            pipeline.encoded_audio_packets,
            mp4_path.display()
        );
        Some(match first_err {
            Some(err) => Err(err),
            None => Ok(mp4_path),
        })
    } else {
        None
    };

    (rec_result, had_stream)
}

fn stop_pipeline_session(
    pipeline: ActivePipeline,
    state: &mut GpuiRecorderState,
    snapshot: &Arc<Mutex<EngineSnapshot>>,
) {
    let stopping_rec = pipeline.recorder.is_some();
    let stopping_stream = pipeline.broadcaster.is_some();
    if stopping_rec {
        let _ = state.begin_stopping();
    }
    if stopping_stream {
        state.stream_phase = StreamPhase::Stopping;
    }
    if stopping_rec || stopping_stream {
        publish_snapshot(snapshot, state);
    }
    let (rec_res, had_stream) = finalize_pipeline(pipeline);
    if let Some(res) = rec_res {
        match res {
            Ok(mp4_path) => {
                let free = free_space_bytes(Path::new(&state.output_dir));
                state.finish_recording(mp4_path, free);
            }
            Err(err) => {
                state.fail_to_idle(err);
            }
        }
    }
    if had_stream {
        state.stream_phase = StreamPhase::Idle;
        state.stream_elapsed_secs = 0;
        state.stream_kbps = 0;
        state.stream_dropped_frames = 0;
        state.dest_statuses.clear();
    }
    state.replay_active = false;
    state.replay_buffered_secs = 0;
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

fn windows_scenes_path() -> PathBuf {
    Config::path().with_file_name("windows-scenes.json")
}

fn persist_shell_config(
    state: &GpuiRecorderState,
    destinations: &[DestinationItem],
    language: Language,
) {
    let mut cfg = Config::load();
    cfg.video.width = state.video.width;
    cfg.video.height = state.video.height;
    cfg.video.fps = state.video.fps;
    cfg.output.video_bitrate_kbps = state.video.video_bitrate_kbps;
    cfg.output.audio_bitrate_kbps = state.video.audio_bitrate_kbps;
    cfg.output.record_codec = if state.video.hevc {
        RecordCodec::Hevc
    } else {
        RecordCodec::H264
    };
    cfg.output.multitrack_audio = state.multitrack_audio;
    cfg.output.record_vertical = state.record_vertical;
    cfg.output.stream_bitrate_kbps = state.stream_bitrate_kbps;
    cfg.output.separate_stream_encoder = state.separate_stream_encoder;
    cfg.output.replay_buffer_enabled = state.replay_buffer_enabled;
    cfg.output.replay_buffer_secs = sanitize_duration_secs(state.replay_buffer_secs);
    cfg.output.record_dir = state.output_dir.clone();
    cfg.audio.system_muted = !state.system_audio_enabled;
    cfg.audio.mic_muted = !state.mic_enabled;
    cfg.audio.system_volume = state.system_gain;
    cfg.audio.mic_volume = state.mic_gain;
    cfg.audio.voice_processing = state.voice_processing;
    cfg.audio.ai_noise_suppression = state.ai_noise_suppression;
    cfg.audio.noise_gate_enabled = state.noise_gate_enabled;
    cfg.audio.noise_gate_threshold_db = state.noise_gate_threshold_db;
    cfg.audio.mic_device = state.selected_mic_device_id.clone();
    cfg.ui.language = language;
    cfg.ui.pause_preview_on_record = state.pause_preview_on_record;
    cfg.ui.hotkey_feedback_sound = state.hotkey_feedback_sound;
    cfg.ui.hotkeys = state.hotkeys.clone();
    cfg.ui.settings_size = state.settings_size.min(2);
    cfg.ui.ui_scale_percent = state.ui_scale_percent.clamp(85, 135);
    cfg.ui.minimize_to_tray = state.minimize_to_tray;
    for item in destinations {
        let updated = item.to_config_dest();
        if let Some(existing) = cfg
            .destinations
            .iter_mut()
            .find(|d| d.platform == item.platform)
        {
            existing.id = updated.id;
            existing.name = updated.name;
            existing.enabled = updated.enabled;
            existing.server = updated.server;
            existing.key = updated.key;
            existing.canvas = updated.canvas;
        } else {
            cfg.destinations.push(updated);
        }
    }
    if let Err(err) = cfg.save_seq(next_save_seq()) {
        log::warn!("Could not save VantaLive config: {err}");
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

/// Genera un archivo `.ico` válido (PNG-in-ICO 256×256) desde el SVG embebido de VantaLive
/// y crea un acceso directo limpio `VantaLive.lnk` en el Escritorio de Windows.
fn create_val_live_desktop_shortcut() -> Result<PathBuf, String> {
    let exe_path = std::env::current_exe()
        .map_err(|e| format!("Could not resolve current executable path: {e}"))?;
    let work_dir = exe_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    // Guardar `vantalive.ico` junto a `config.json` para que el acceso directo tenga nuestro ícono.
    let ico_path = Config::path().with_file_name("vantalive.ico");
    if let Some((rgba, w, h)) = rasterize_val_live_icon_rgba(256)
        && let Some(img) = image::RgbaImage::from_raw(w, h, rgba)
    {
        let mut png_bytes = Vec::new();
        let mut cursor = std::io::Cursor::new(&mut png_bytes);
        if img.write_to(&mut cursor, image::ImageFormat::Png).is_ok() {
            // Cabecera estándar ICONDIR (6 bytes) + ICONDIRENTRY (16 bytes) + payload PNG.
            let mut ico = Vec::with_capacity(22 + png_bytes.len());
            ico.extend_from_slice(&[0, 0, 1, 0, 1, 0]); // reserved=0, type=1 (ICO), count=1
            ico.push(if w >= 256 { 0 } else { w as u8 });
            ico.push(if h >= 256 { 0 } else { h as u8 });
            ico.push(0); // color count
            ico.push(0); // reserved
            ico.extend_from_slice(&1u16.to_le_bytes()); // planes
            ico.extend_from_slice(&32u16.to_le_bytes()); // bpp
            ico.extend_from_slice(&(png_bytes.len() as u32).to_le_bytes());
            ico.extend_from_slice(&22u32.to_le_bytes()); // offset
            ico.extend_from_slice(&png_bytes);
            if let Some(parent) = ico_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&ico_path, ico);
        }
    }

    let desktop = dirs::desktop_dir()
        .ok_or_else(|| "Could not locate Windows Desktop directory".to_string())?;
    let lnk_path = desktop.join("VantaLive.lnk");

    let esc = |p: &Path| p.to_string_lossy().replace('\'', "''");
    let icon_line = if ico_path.exists() {
        format!("$s.IconLocation = '{},0';", esc(&ico_path))
    } else {
        String::new()
    };
    let ps_script = format!(
        "$ws = New-Object -ComObject WScript.Shell; \
         $s = $ws.CreateShortcut('{}'); \
         $s.TargetPath = '{}'; \
         $s.WorkingDirectory = '{}'; \
         $s.Description = 'VantaLive — Native GPU Recorder & Multistreamer'; \
         {} $s.Save();",
        esc(&lnk_path),
        esc(&exe_path),
        esc(&work_dir),
        icon_line,
    );
    let output = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps_script])
        .output()
        .map_err(|e| format!("Failed to invoke PowerShell for shortcut: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("Shortcut creation failed: {}", stderr.trim()));
    }
    Ok(lnk_path)
}

const HANDLE_SIZE: f32 = 10.;
const HANDLE_HIT_RADIUS: f32 = 14.;
const CENTER_SNAP_PX: f32 = 14.;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResizeHandle {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
    Top,
    Bottom,
    Left,
    Right,
}

impl ResizeHandle {
    const fn is_corner(self) -> bool {
        matches!(
            self,
            Self::TopLeft | Self::TopRight | Self::BottomLeft | Self::BottomRight
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SourceDragKind {
    Move,
    Resize(ResizeHandle),
}

#[derive(Clone, Copy, Debug)]
struct SourceDrag {
    canvas: CanvasId,
    source_id: u64,
    kind: SourceDragKind,
    start_mouse: (f32, f32),
    start_layout: LayerLayout,
    start_rect: CaptureRect,
    base_size: (f32, f32),
    anchor: (f32, f32),
}

struct SourceEditorState {
    source_id: u64,
    input_a: Entity<InputState>,
    input_b: Entity<InputState>,
    input_c: Entity<InputState>,
    web_error: Option<String>,
    pending_window: Option<(u64, String)>,
    window_preview_image: Option<Arc<RenderImage>>,
    window_preview_loading: bool,
    window_preview_error: Option<String>,
    window_preview_req_id: u64,
}

/// Calcula el tamaño natural (en píxeles) de una fuente para posicionamiento y hit-test.
fn source_natural_size(
    src: &SourceItem,
    desktop_size: (u32, u32),
    canvas_size: (u32, u32),
    live_sizes: Option<&HashMap<u64, (u32, u32)>>,
) -> (u32, u32) {
    match &src.kind {
        SourceKind::Background(_) => canvas_size,
        SourceKind::Display { .. } => desktop_size,
        SourceKind::Window { .. } | SourceKind::Camera { .. } => live_sizes
            .and_then(|m| m.get(&src.id).copied())
            .filter(|&(w, h)| w > 0 && h > 0)
            .unwrap_or((1280, 720)),
        SourceKind::Web { width, height, .. } => live_sizes
            .and_then(|m| m.get(&src.id).copied())
            .filter(|&(w, h)| w > 0 && h > 0)
            .unwrap_or_else(|| sanitize_web_dimensions(*width, *height)),
        SourceKind::Logo(_)
        | SourceKind::Title(_)
        | SourceKind::Checklist(_)
        | SourceKind::Chat(_) => src
            .cached_raster
            .as_ref()
            .map(|r| (r.width.max(1), r.height.max(1)))
            .unwrap_or((320, 180)),
    }
}

/// Calcula el rectángulo exacto de una fuente sobre `canvas` usando la misma función
/// `compute_layer_rect` que emplea el compositor GPU D3D11.
fn source_rect_on_canvas(
    src: &SourceItem,
    canvas: CanvasId,
    desktop_size: (u32, u32),
    canvas_size: (u32, u32),
    live_sizes: Option<&HashMap<u64, (u32, u32)>>,
) -> CaptureRect {
    let layout = src.layout(canvas).sanitized();
    let (nat_w, nat_h) = source_natural_size(src, desktop_size, canvas_size, live_sizes);
    let uncropped = compute_layer_rect(
        nat_w,
        nat_h,
        canvas_size.0,
        canvas_size.1,
        layout.mode,
        false,
        layout.scale_x,
        layout.scale_y,
        layout.offset_x,
        layout.offset_y,
    );
    apply_crop_to_rect(uncropped, layout.crop)
}

/// Hit-test de fuentes visibles de frente hacia atrás (`scene.sources` orden UI).
/// Si la fuente más al frente bajo el cursor está bloqueada con candado, absorbe el clic
/// (devuelve `None`) para evitar agarrar o mover accidentalmente una capa de atrás.
fn hit_test_scene_source(
    scene: &Scene,
    canvas: CanvasId,
    pos: (f32, f32),
    desktop_size: (u32, u32),
    canvas_size: (u32, u32),
    live_sizes: Option<&HashMap<u64, (u32, u32)>>,
) -> Option<u64> {
    for src in &scene.sources {
        if !src.visible || matches!(src.kind, SourceKind::Background(_)) {
            continue;
        }
        let rect = source_rect_on_canvas(src, canvas, desktop_size, canvas_size, live_sizes);
        if point_in_capture_rect(pos, rect) {
            return if src.locked { None } else { Some(src.id) };
        }
    }
    None
}

/// Decide qué fuente seleccionar/arrastrar al hacer clic dentro del lienzo:
/// - Si hay una fuente más al frente que la seleccionada y más pequeña (o igual) que ella
///   (p. ej. un overlay `Web` delante de `Display` a pantalla completa), selecciona esa fuente frontal.
/// - Si la fuente ya seleccionada es más pequeña y el clic cae dentro de su marco
///   (p. ej. seleccionaste `Web` en `SOURCES` aunque `Display` esté delante), mantiene `Web` para poder moverla.
/// - En cualquier otro caso, usa `hit_test_scene_source` normal (de frente hacia atrás).
fn resolve_canvas_click_target(
    scene: &Scene,
    canvas: CanvasId,
    pos: (f32, f32),
    selected_id: Option<u64>,
    desktop_size: (u32, u32),
    canvas_size: (u32, u32),
    live_sizes: Option<&HashMap<u64, (u32, u32)>>,
) -> Option<u64> {
    let front_hit =
        hit_test_scene_source(scene, canvas, pos, desktop_size, canvas_size, live_sizes);

    if let Some(sel_id) = selected_id
        && let Some(sel_idx) = scene.sources.iter().position(|s| s.id == sel_id)
    {
        let sel_src = &scene.sources[sel_idx];
        if sel_src.visible && !sel_src.locked && !matches!(sel_src.kind, SourceKind::Background(_)) {
            let sel_rect =
                source_rect_on_canvas(sel_src, canvas, desktop_size, canvas_size, live_sizes);
            if point_in_capture_rect(pos, sel_rect) {
                if let Some(hit_id) = front_hit
                    && hit_id != sel_id
                    && let Some(hit_idx) = scene.sources.iter().position(|s| s.id == hit_id)
                {
                    let hit_rect = source_rect_on_canvas(
                        &scene.sources[hit_idx],
                        canvas,
                        desktop_size,
                        canvas_size,
                        live_sizes,
                    );
                    let hit_area = i64::from(hit_rect.width()) * i64::from(hit_rect.height());
                    let sel_area = i64::from(sel_rect.width()) * i64::from(sel_rect.height());
                    if hit_idx < sel_idx && hit_area <= sel_area {
                        return Some(hit_id);
                    }
                }
                return Some(sel_id);
            }
        }
    }

    front_hit
}

/// Construye la lista ordenada de capas GPU (atrás → adelante) reutilizando `Arc<ImageLayerData>`
/// cacheados por `(id, version)` para que arrastrar a 60 fps no copie píxeles.
fn build_layer_specs(
    scene: &mut Scene,
    canvas: CanvasId,
    desktop_rotation: DisplayRotation,
    cache: &mut HashMap<u64, Arc<ImageLayerData>>,
) -> Vec<LayerSpec> {
    for src in &mut scene.sources {
        src.ensure_raster_fresh();
        if let Some(buf) = src.cached_raster.as_ref() {
            let needs_arc = cache
                .get(&src.id)
                .is_none_or(|arc| {
                    arc.version != buf.version
                        || arc.width != buf.width
                        || arc.height != buf.height
                });
            if needs_arc {
                cache.insert(
                    src.id,
                    Arc::new(ImageLayerData {
                        id: src.id,
                        version: buf.version,
                        width: buf.width,
                        height: buf.height,
                        pixels: buf.pixels.clone(),
                        premultiplied: buf.premultiplied,
                        is_bgra: buf.is_bgra,
                    }),
                );
            }
        }
    }

    let mut out = Vec::with_capacity(scene.sources.len());
    for src in scene.draw_order() {
        let layout = src.layout(canvas).sanitized();
        let kind = match &src.kind {
            SourceKind::Background(bg) => LayerKind::SolidOrGradient {
                top_left: bg.top_left,
                bottom_right: bg.bottom_right,
                angle_rad: bg.angle_rad,
            },
            SourceKind::Display { .. } => LayerKind::Desktop {
                rotation: desktop_rotation,
            },
            SourceKind::Window { hwnd_id, .. } => LayerKind::Window { hwnd_id: *hwnd_id },
            SourceKind::Camera { device_id, .. } => LayerKind::Camera {
                device_id: device_id.clone(),
            },
            SourceKind::Web { url, width, height } => LayerKind::Web {
                url: url.clone(),
                width: *width,
                height: *height,
                reload_nonce: src.content_version,
            },
            SourceKind::Logo(_)
            | SourceKind::Title(_)
            | SourceKind::Checklist(_)
            | SourceKind::Chat(_) => {
                let Some(img) = cache.get(&src.id) else {
                    continue;
                };
                LayerKind::ImageRgba(Arc::clone(img))
            }
        };
        out.push(LayerSpec {
            id: src.id,
            kind,
            visible: src.visible,
            mode: layout.mode,
            use_native_size: false,
            scale_x: layout.scale_x,
            scale_y: layout.scale_y,
            offset_x: layout.offset_x,
            offset_y: layout.offset_y,
            rotation: layout.rotation,
            corner_radius: layout.corner_radius,
            opacity: layout.opacity,
            crop: layout.crop,
        });
    }
    out
}

/// Desplaza el `LayerLayout` de cualquier fuente con imán suave al centro.
fn compute_layout_drag_move(
    start: LayerLayout,
    delta: (f32, f32),
    canvas: (f32, f32),
    snap_px: f32,
) -> LayerLayout {
    let half_w = (canvas.0 * 0.5).max(1.0);
    let half_h = (canvas.1 * 0.5).max(1.0);
    let mut ox = start.offset_x + delta.0 / half_w;
    let mut oy = start.offset_y + delta.1 / half_h;
    if (ox * half_w).abs() <= snap_px {
        ox = 0.0;
    }
    if (oy * half_h).abs() <= snap_px {
        oy = 0.0;
    }
    LayerLayout {
        offset_x: ox,
        offset_y: oy,
        ..start
    }
    .sanitized()
}

/// Recorta una fuente al estilo OBS (`Alt + arrastrar` cualquier borde o esquina)
/// manteniendo fijos los bordes opuestos y sin deformar la escala de la imagen.
fn compute_layout_drag_crop(
    handle: ResizeHandle,
    mouse_pos: (f32, f32),
    start: LayerLayout,
    uncropped_rect: CaptureRect,
) -> LayerLayout {
    let w = uncropped_rect.width().max(1) as f32;
    let h = uncropped_rect.height().max(1) as f32;
    let [mut cl, mut ct, mut cr, mut cb] = start.crop;

    if matches!(
        handle,
        ResizeHandle::Left | ResizeHandle::TopLeft | ResizeHandle::BottomLeft
    ) {
        cl = ((mouse_pos.0 - uncropped_rect.left as f32) / w).clamp(0.0, (0.90 - cr).min(0.49));
    }
    if matches!(
        handle,
        ResizeHandle::Right | ResizeHandle::TopRight | ResizeHandle::BottomRight
    ) {
        cr = ((uncropped_rect.right as f32 - mouse_pos.0) / w).clamp(0.0, (0.90 - cl).min(0.49));
    }
    if matches!(
        handle,
        ResizeHandle::Top | ResizeHandle::TopLeft | ResizeHandle::TopRight
    ) {
        ct = ((mouse_pos.1 - uncropped_rect.top as f32) / h).clamp(0.0, (0.90 - cb).min(0.49));
    }
    if matches!(
        handle,
        ResizeHandle::Bottom | ResizeHandle::BottomLeft | ResizeHandle::BottomRight
    ) {
        cb = ((uncropped_rect.bottom as f32 - mouse_pos.1) / h).clamp(0.0, (0.90 - ct).min(0.49));
    }

    LayerLayout {
        crop: [cl, ct, cr, cb],
        ..start
    }
    .sanitized()
}

/// Redimensiona el `LayerLayout` de cualquier fuente desde sus 8 manijas (Shift = aspecto libre).
#[allow(clippy::too_many_arguments)]
fn compute_layout_drag_resize(
    handle: ResizeHandle,
    mouse: (f32, f32),
    anchor: (f32, f32),
    start_layout: LayerLayout,
    start_rect: CaptureRect,
    base_size: (f32, f32),
    canvas: (f32, f32),
    free_aspect: bool,
) -> LayerLayout {
    let bw = base_size.0.max(1.0);
    let bh = base_size.1.max(1.0);
    let half_w = (canvas.0 * 0.5).max(1.0);
    let half_h = (canvas.1 * 0.5).max(1.0);

    let (scale_x, scale_y, center_x, center_y) = match handle {
        ResizeHandle::TopLeft
        | ResizeHandle::TopRight
        | ResizeHandle::BottomLeft
        | ResizeHandle::BottomRight => {
            let (dx_dir, dy_dir) = match handle {
                ResizeHandle::TopLeft => (-1.0_f32, -1.0_f32),
                ResizeHandle::TopRight => (1.0_f32, -1.0_f32),
                ResizeHandle::BottomLeft => (-1.0_f32, 1.0_f32),
                ResizeHandle::BottomRight => (1.0_f32, 1.0_f32),
                _ => unreachable!(),
            };
            let span_w = (mouse.0 - anchor.0) * dx_dir;
            let span_h = (mouse.1 - anchor.1) * dy_dir;
            let (sx, sy) = if free_aspect {
                (
                    (span_w / bw).clamp(LayerLayout::MIN_SCALE, LayerLayout::MAX_SCALE),
                    (span_h / bh).clamp(LayerLayout::MIN_SCALE, LayerLayout::MAX_SCALE),
                )
            } else {
                let s = (span_w / bw)
                    .max(span_h / bh)
                    .clamp(LayerLayout::MIN_SCALE, LayerLayout::MAX_SCALE);
                (s, s)
            };
            let cx = anchor.0 + dx_dir * (bw * sx) * 0.5;
            let cy = anchor.1 + dy_dir * (bh * sy) * 0.5;
            (sx, sy, cx, cy)
        }
        ResizeHandle::Left | ResizeHandle::Right => {
            let dx_dir = if handle == ResizeHandle::Right { 1.0_f32 } else { -1.0_f32 };
            let span_w = (mouse.0 - anchor.0) * dx_dir;
            let sx = (span_w / bw).clamp(LayerLayout::MIN_SCALE, LayerLayout::MAX_SCALE);
            let cx = anchor.0 + dx_dir * (bw * sx) * 0.5;
            let cy = (start_rect.top + start_rect.bottom) as f32 * 0.5;
            (sx, start_layout.scale_y, cx, cy)
        }
        ResizeHandle::Top | ResizeHandle::Bottom => {
            let dy_dir = if handle == ResizeHandle::Bottom { 1.0_f32 } else { -1.0_f32 };
            let span_h = (mouse.1 - anchor.1) * dy_dir;
            let sy = (span_h / bh).clamp(LayerLayout::MIN_SCALE, LayerLayout::MAX_SCALE);
            let cx = (start_rect.left + start_rect.right) as f32 * 0.5;
            let cy = anchor.1 + dy_dir * (bh * sy) * 0.5;
            (start_layout.scale_x, sy, cx, cy)
        }
    };

    LayerLayout {
        scale_x,
        scale_y,
        offset_x: (center_x - half_w) / half_w,
        offset_y: (center_y - half_h) / half_h,
        ..start_layout
    }
    .sanitized()
}

fn source_kind_icon(kind: &SourceKind) -> AppIcon {
    match kind {
        SourceKind::Background(_) => AppIcon::Blend,
        SourceKind::Display { .. } => AppIcon::Monitor,
        SourceKind::Window { .. } => AppIcon::Window,
        SourceKind::Camera { .. } => AppIcon::Camera,
        SourceKind::Web { .. } => AppIcon::Globe,
        SourceKind::Logo(_) => AppIcon::Image,
        SourceKind::Title(_) => AppIcon::Type,
        SourceKind::Checklist(_) => AppIcon::BadgeCheck,
        SourceKind::Chat(_) => AppIcon::MessagesSquare,
    }
}

fn source_preset_label(preset: SourcePreset) -> &'static str {
    match preset {
        SourcePreset::Background => tr("Fondo", "Background"),
        SourcePreset::Display => tr("Pantalla completa", "Display capture"),
        SourcePreset::Window => tr("Ventana", "Window"),
        SourcePreset::Camera => tr("Cámara", "Camera"),
        SourcePreset::Web => tr("Navegador / Web", "Web / Browser"),
        SourcePreset::Logo => "Logo",
        SourcePreset::Title => tr("Título", "Title"),
        SourcePreset::Checklist => "Checklist",
        SourcePreset::Chat => "Chat",
    }
}

fn source_preset_icon(preset: SourcePreset) -> AppIcon {
    match preset {
        SourcePreset::Background => AppIcon::Blend,
        SourcePreset::Display => AppIcon::Monitor,
        SourcePreset::Window => AppIcon::Window,
        SourcePreset::Camera => AppIcon::Camera,
        SourcePreset::Web => AppIcon::Globe,
        SourcePreset::Logo => AppIcon::Image,
        SourcePreset::Title => AppIcon::Type,
        SourcePreset::Checklist => AppIcon::BadgeCheck,
        SourcePreset::Chat => AppIcon::MessagesSquare,
    }
}

const CANVAS_LABEL_HEIGHT: f32 = 24.0;

/// Calcula el sub-rectángulo centrado con relación `aspect_w : aspect_h` dentro de `bounds`,
/// reservando `CANVAS_LABEL_HEIGHT` encima para la etiqueta (`● Horizontal` / `Vertical`)
/// igual que en `src/ui/main_view.rs`.
fn fit_aspect_rect(bounds: Bounds<Pixels>, aspect_w: f32, aspect_h: f32) -> Bounds<Pixels> {
    let bw = f32::from(bounds.size.width).max(1.0);
    let bh = (f32::from(bounds.size.height) - CANVAS_LABEL_HEIGHT).max(1.0);
    let aw = aspect_w.max(1.0);
    let ah = aspect_h.max(1.0);
    let scale = (bw / aw).min(bh / ah);
    let rw = aw * scale;
    let rh = ah * scale;
    Bounds {
        origin: point(
            bounds.origin.x + px((bw - rw) * 0.5),
            bounds.origin.y + px(CANVAS_LABEL_HEIGHT + (bh - rh) * 0.5),
        ),
        size: size(px(rw), px(rh)),
    }
}

/// Pinta la etiqueta discreta del lienzo (`● Horizontal` / `Vertical`) alineada con su
/// borde superior izquierdo, exactamente como `paint_canvas_label` en `src/ui/main_view.rs`.
fn paint_canvas_label(
    label: &'static str,
    rect: Bounds<Pixels>,
    active: bool,
    foreground: Hsla,
    muted: Hsla,
    window: &mut Window,
    cx: &mut App,
) {
    let mut font = window.text_style().font();
    if active {
        font.weight = FontWeight::SEMIBOLD;
    }
    let text: SharedString = label.into();
    let run = TextRun {
        len: text.len(),
        font,
        color: if active { foreground } else { muted },
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let line_height = px(16.);
    let top =
        rect.origin.y - px(CANVAS_LABEL_HEIGHT) + (px(CANVAS_LABEL_HEIGHT - 4.) - line_height) / 2.;
    let mut x = rect.origin.x;
    if active {
        let dot = px(6.);
        let bounds = Bounds {
            origin: point(x, top + (line_height - dot) / 2.),
            size: size(dot, dot),
        };
        window.paint_quad(fill(bounds, palette::accent()).corner_radii(dot / 2.));
        x += dot + px(6.);
    }
    let line = window
        .text_system()
        .shape_line(text, px(12.5), &[run], None);
    let _ = line.paint(point(x, top), line_height, TextAlign::Left, None, window, cx);
}

/// 8 manijas (4 esquinas primero para prioridad de hit-test + 4 laterales, estilo OBS / Midulive).
fn handle_points(rect: CaptureRect) -> [(ResizeHandle, (f32, f32)); 8] {
    let mid_x = (rect.left + rect.right) as f32 * 0.5;
    let mid_y = (rect.top + rect.bottom) as f32 * 0.5;
    [
        (ResizeHandle::TopLeft, (rect.left as f32, rect.top as f32)),
        (ResizeHandle::TopRight, (rect.right as f32, rect.top as f32)),
        (ResizeHandle::BottomLeft, (rect.left as f32, rect.bottom as f32)),
        (ResizeHandle::BottomRight, (rect.right as f32, rect.bottom as f32)),
        (ResizeHandle::Top, (mid_x, rect.top as f32)),
        (ResizeHandle::Bottom, (mid_x, rect.bottom as f32)),
        (ResizeHandle::Left, (rect.left as f32, mid_y)),
        (ResizeHandle::Right, (rect.right as f32, mid_y)),
    ]
}

fn hit_test_handle(pos: (f32, f32), rect: CaptureRect, radius: f32) -> Option<ResizeHandle> {
    let r2 = radius * radius;
    for (handle, (cx, cy)) in handle_points(rect) {
        let dx = pos.0 - cx;
        let dy = pos.1 - cy;
        if dx * dx + dy * dy <= r2 {
            return Some(handle);
        }
    }
    None
}

fn point_in_capture_rect(pos: (f32, f32), rect: CaptureRect) -> bool {
    pos.0 >= rect.left as f32
        && pos.0 <= rect.right as f32
        && pos.1 >= rect.top as f32
        && pos.1 <= rect.bottom as f32
}

/// Detecta si el cursor está sobre el perímetro (borde) de un rectángulo con margen `margin`.
fn point_on_rect_border(pos: (f32, f32), rect: CaptureRect, margin: f32) -> bool {
    let l = rect.left as f32;
    let r = rect.right as f32;
    let t = rect.top as f32;
    let b = rect.bottom as f32;
    let in_outer = pos.0 >= l - margin && pos.0 <= r + margin && pos.1 >= t - margin && pos.1 <= b + margin;
    let in_inner = pos.0 > l + margin && pos.0 < r - margin && pos.1 > t + margin && pos.1 < b - margin;
    in_outer && !in_inner
}

fn opposite_handle_anchor(handle: ResizeHandle, rect: CaptureRect) -> (f32, f32) {
    let mid_x = (rect.left + rect.right) as f32 * 0.5;
    let mid_y = (rect.top + rect.bottom) as f32 * 0.5;
    match handle {
        ResizeHandle::TopLeft => (rect.right as f32, rect.bottom as f32),
        ResizeHandle::TopRight => (rect.left as f32, rect.bottom as f32),
        ResizeHandle::BottomLeft => (rect.right as f32, rect.top as f32),
        ResizeHandle::BottomRight => (rect.left as f32, rect.top as f32),
        ResizeHandle::Top => (mid_x, rect.bottom as f32),
        ResizeHandle::Bottom => (mid_x, rect.top as f32),
        ResizeHandle::Left => (rect.right as f32, mid_y),
        ResizeHandle::Right => (rect.left as f32, mid_y),
    }
}

/// Desplaza la fuente sobre el lienzo con imán suave al centro (estilo OBS / Midulive).
#[cfg(test)]
fn compute_drag_move(
    start: CaptureTransform,
    delta: (f32, f32),
    canvas: (f32, f32),
    snap_px: f32,
) -> CaptureTransform {
    let half_w = (canvas.0 * 0.5).max(1.0);
    let half_h = (canvas.1 * 0.5).max(1.0);
    let mut ox = start.offset_x + delta.0 / half_w;
    let mut oy = start.offset_y + delta.1 / half_h;
    if (ox * half_w).abs() <= snap_px {
        ox = 0.0;
    }
    if (oy * half_h).abs() <= snap_px {
        oy = 0.0;
    }
    CaptureTransform {
        mode: CaptureScaleMode::Fit,
        scale_x: start.scale_x,
        scale_y: start.scale_y,
        offset_x: ox,
        offset_y: oy,
    }
    .sanitized()
}

/// Redimensiona la fuente desde cualquiera de las 8 manijas (estilo OBS / Midulive):
/// - Esquinas sin `Shift`: mantienen la proporción (`scale_x == scale_y`) con la esquina opuesta anclada.
/// - Esquinas con `Shift` (`free_aspect = true`): escalan ancho y alto independientemente.
/// - Laterales (`Top`/`Bottom`/`Left`/`Right`): estiran libremente ese eje manteniendo anclado el borde opuesto.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn compute_drag_resize(
    handle: ResizeHandle,
    mouse: (f32, f32),
    anchor: (f32, f32),
    start_transform: CaptureTransform,
    start_rect: CaptureRect,
    base_size: (f32, f32),
    canvas: (f32, f32),
    free_aspect: bool,
) -> CaptureTransform {
    let bw = base_size.0.max(1.0);
    let bh = base_size.1.max(1.0);
    let half_w = (canvas.0 * 0.5).max(1.0);
    let half_h = (canvas.1 * 0.5).max(1.0);

    let (scale_x, scale_y, center_x, center_y) = match handle {
        ResizeHandle::TopLeft
        | ResizeHandle::TopRight
        | ResizeHandle::BottomLeft
        | ResizeHandle::BottomRight => {
            let (dx_dir, dy_dir) = match handle {
                ResizeHandle::TopLeft => (-1.0_f32, -1.0_f32),
                ResizeHandle::TopRight => (1.0_f32, -1.0_f32),
                ResizeHandle::BottomLeft => (-1.0_f32, 1.0_f32),
                ResizeHandle::BottomRight => (1.0_f32, 1.0_f32),
                _ => unreachable!(),
            };
            let span_w = (mouse.0 - anchor.0) * dx_dir;
            let span_h = (mouse.1 - anchor.1) * dy_dir;
            let (sx, sy) = if free_aspect {
                (
                    (span_w / bw).clamp(CaptureTransform::MIN_SCALE, CaptureTransform::MAX_SCALE),
                    (span_h / bh).clamp(CaptureTransform::MIN_SCALE, CaptureTransform::MAX_SCALE),
                )
            } else {
                let s = (span_w / bw)
                    .max(span_h / bh)
                    .clamp(CaptureTransform::MIN_SCALE, CaptureTransform::MAX_SCALE);
                (s, s)
            };
            let cx = anchor.0 + dx_dir * (bw * sx) * 0.5;
            let cy = anchor.1 + dy_dir * (bh * sy) * 0.5;
            (sx, sy, cx, cy)
        }
        ResizeHandle::Left | ResizeHandle::Right => {
            let dx_dir = if handle == ResizeHandle::Right { 1.0_f32 } else { -1.0_f32 };
            let span_w = (mouse.0 - anchor.0) * dx_dir;
            let sx = (span_w / bw).clamp(CaptureTransform::MIN_SCALE, CaptureTransform::MAX_SCALE);
            let cx = anchor.0 + dx_dir * (bw * sx) * 0.5;
            let cy = (start_rect.top + start_rect.bottom) as f32 * 0.5;
            (sx, start_transform.scale_y, cx, cy)
        }
        ResizeHandle::Top | ResizeHandle::Bottom => {
            let dy_dir = if handle == ResizeHandle::Bottom { 1.0_f32 } else { -1.0_f32 };
            let span_h = (mouse.1 - anchor.1) * dy_dir;
            let sy = (span_h / bh).clamp(CaptureTransform::MIN_SCALE, CaptureTransform::MAX_SCALE);
            let cx = (start_rect.left + start_rect.right) as f32 * 0.5;
            let cy = anchor.1 + dy_dir * (bh * sy) * 0.5;
            (start_transform.scale_x, sy, cx, cy)
        }
    };

    CaptureTransform {
        mode: CaptureScaleMode::Fit,
        scale_x,
        scale_y,
        offset_x: (center_x - half_w) / half_w,
        offset_y: (center_y - half_h) / half_h,
    }
    .sanitized()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SettingsTab {
    #[default]
    Video,
    Stream,
    Recording,
    Audio,
    Hotkeys,
    General,
    About,
}

impl SettingsTab {
    const ALL: [Self; 7] = [
        Self::Video,
        Self::Stream,
        Self::Recording,
        Self::Audio,
        Self::Hotkeys,
        Self::General,
        Self::About,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Video => tr("Vídeo", "Video"),
            Self::Stream => "Stream",
            Self::Recording => tr("Grabación", "Recording"),
            Self::Audio => "Audio",
            Self::Hotkeys => tr("Atajos", "Hotkeys"),
            Self::General => "General",
            Self::About => tr("Acerca de", "About"),
        }
    }

    fn lead(self) -> &'static str {
        match self {
            Self::Video => tr(
                "Resolución de salida y fotogramas por segundo.",
                "Output resolution and frames per second.",
            ),
            Self::Stream => tr(
                "Configura claves de emisión, URL RTMP personalizada y multistream en vivo.",
                "Configure stream keys, custom RTMP URL, and live multistreaming.",
            ),
            Self::Recording => tr(
                "Modo Simple con presets en 1 clic, Replay Buffer o Modo Avanzado completo.",
                "Simple Mode with 1-click presets, Replay Buffer, or full Advanced Mode.",
            ),
            Self::Audio => tr(
                "Dispositivos WASAPI, supresión de ruido IA y procesado de voz.",
                "WASAPI devices, AI noise suppression, and voice processing.",
            ),
            Self::Hotkeys => tr(
                "Atajos globales de Windows (funcionan dentro de juegos en pantalla completa) y sonido de confirmación.",
                "Global Windows hotkeys (work inside fullscreen games) and confirmation sound.",
            ),
            Self::General => tr(
                "Idioma de la interfaz y restablecimiento de encuadre.",
                "Interface language and framing reset.",
            ),
            Self::About => tr(
                "Información legal, atribución y licencia de VantaLive.",
                "Legal notices, attribution, and license for VantaLive.",
            ),
        }
    }

    fn icon(self) -> Icon {
        match self {
            Self::Video => AppIcon::Monitor.icon(),
            Self::Stream => AppIcon::Radio.icon(),
            Self::Recording => AppIcon::Record.icon(),
            Self::Audio => AppIcon::Volume.icon(),
            Self::Hotkeys => Icon::new(IconName::Settings2),
            Self::General => Icon::new(IconName::Settings),
            Self::About => AppIcon::BadgeCheck.icon(),
        }
    }
}

#[derive(Clone, Debug)]
struct DestinationItem {
    id: &'static str,
    dest_id: u64,
    platform: Platform,
    name: &'static str,
    logo_path: &'static str,
    vertical: bool,
    enabled: bool,
    server: String,
    key: String,
    bandwidth_test: bool,
}

impl DestinationItem {
    fn is_configured(&self) -> bool {
        !self.server.trim().is_empty() && !self.key.trim().is_empty()
    }

    fn to_config_dest(&self) -> Destination {
        Destination {
            id: self.dest_id,
            platform: self.platform,
            name: self.name.to_string(),
            enabled: self.enabled,
            server: self.server.trim().to_string(),
            key: self.key.trim().to_string(),
            canvas: if self.vertical {
                Canvas::Vertical
            } else {
                Canvas::Main
            },
            enhanced: false,
            enhanced_vertical: false,
            bandwidth_test: self.bandwidth_test,
        }
    }
}

fn default_destinations() -> Vec<DestinationItem> {
    vec![
        DestinationItem {
            id: "youtube",
            dest_id: 101,
            platform: Platform::YouTube,
            name: "YouTube",
            logo_path: "midulive/platforms/youtube.svg",
            vertical: false,
            enabled: false,
            server: Platform::YouTube.default_server().to_string(),
            key: String::new(),
            bandwidth_test: false,
        },
        DestinationItem {
            id: "twitch",
            dest_id: 102,
            platform: Platform::Twitch,
            name: "Twitch",
            logo_path: "midulive/platforms/twitch.svg",
            vertical: false,
            enabled: false,
            server: Platform::Twitch.default_server().to_string(),
            key: String::new(),
            bandwidth_test: false,
        },
        DestinationItem {
            id: "kick",
            dest_id: 103,
            platform: Platform::Kick,
            name: "Kick",
            logo_path: "midulive/platforms/kick.svg",
            vertical: false,
            enabled: false,
            server: Platform::Kick.default_server().to_string(),
            key: String::new(),
            bandwidth_test: false,
        },
        DestinationItem {
            id: "tiktok",
            dest_id: 104,
            platform: Platform::TikTok,
            name: "TikTok",
            logo_path: "midulive/platforms/tiktok.svg",
            vertical: true,
            enabled: false,
            server: Platform::TikTok.default_server().to_string(),
            key: String::new(),
            bandwidth_test: false,
        },
        DestinationItem {
            id: "instagram",
            dest_id: 105,
            platform: Platform::Instagram,
            name: "Instagram",
            logo_path: "midulive/platforms/instagram.svg",
            vertical: true,
            enabled: false,
            server: Platform::Instagram.default_server().to_string(),
            key: String::new(),
            bandwidth_test: false,
        },
        DestinationItem {
            id: "custom",
            dest_id: 106,
            platform: Platform::Custom,
            name: "Custom RTMP",
            logo_path: "midulive/radio.svg",
            vertical: false,
            enabled: false,
            server: String::new(),
            key: String::new(),
            bandwidth_test: false,
        },
    ]
}

fn load_destinations_from_config(cfg: &Config) -> Vec<DestinationItem> {
    let mut items = default_destinations();
    for item in &mut items {
        if let Some(saved) = cfg
            .destinations
            .iter()
            .find(|d| d.platform == item.platform)
        {
            if saved.id != 0 {
                item.dest_id = saved.id;
            }
            item.enabled = saved.enabled;
            if !saved.server.trim().is_empty()
                || matches!(item.platform, Platform::Custom | Platform::TikTok)
            {
                item.server = saved.server.clone();
            }
            item.key = saved.key.clone();
            item.bandwidth_test = saved.bandwidth_test;
        }
    }
    items
}

struct SourceContextMenu {
    source_id: u64,
    position: Point<Pixels>,
}

struct MiduliveWindowsShell {
    state: GpuiRecorderState,
    engine: Option<EngineRuntime>,
    scenes: SceneManager,
    destinations: Vec<DestinationItem>,
    dest_server_inputs: HashMap<&'static str, Entity<InputState>>,
    dest_key_inputs: HashMap<&'static str, Entity<InputState>>,
    language: Language,
    image_layer_cache: HashMap<u64, Arc<ImageLayerData>>,
    last_revision: u64,
    last_preview_seq: u64,
    last_preview_v_seq: u64,
    preview_surface_h: Option<WindowsDxgiSurface>,
    preview_surface_v: Option<WindowsDxgiSurface>,
    zerocopy_logged: bool,
    preview_image: Option<Arc<RenderImage>>,
    preview_image_v: Option<Arc<RenderImage>>,
    preview_bounds_h: Rc<Cell<Option<Bounds<Pixels>>>>,
    preview_bounds_v: Rc<Cell<Option<Bounds<Pixels>>>>,
    active_canvas: CanvasId,
    source_drag: Option<SourceDrag>,
    mic_slider: Entity<SliderState>,
    system_slider: Entity<SliderState>,
    bitrate_slider: Entity<SliderState>,
    noise_gate_slider: Entity<SliderState>,
    meter_db: [f32; 6],
    meter_held: [f32; 6],
    last_meter_tick: Instant,
    show_horizontal: bool,
    show_vertical: bool,
    show_add_source_menu: bool,
    context_menu: Option<SourceContextMenu>,
    editing_scene_rename: Option<Entity<InputState>>,
    editing_source: Option<SourceEditorState>,
    available_cameras: Vec<CameraDeviceInfo>,
    available_windows: Vec<WindowInfo>,
    show_settings: bool,
    settings_tab: SettingsTab,
    settings_mode: SettingsMode,
    selected_stream_dest: usize,
    hotkey_manager: Option<GlobalHotkeyManager>,
    tray_manager: Option<SystemTrayManager>,
    tray_rx: Option<Receiver<TrayAction>>,
    last_tray_status: TrayStatus,
    shortcut_status: Option<String>,
    hotkey_status: HotkeyRegistrationStatus,
    capturing_hotkey: Option<HotkeyAction>,
    hotkey_capture_error: Option<String>,
    replay_toast: Option<(String, Instant)>,
    last_seen_replay_seq: u64,
    preview_paused: bool,
    preview_paused_for_gaming: bool,
    /// Override manual del botón rápido de Preview (`Some(true)` = pausado, `Some(false)` = forzado visible, `None` = automático).
    preview_manual_override: Option<bool>,
    closing: bool,
    force_quit: bool,
    scenes_dirty_since: Option<Instant>,
    focus_handle: FocusHandle,
    _subs: Vec<Subscription>,
    poll_task: Option<Task<()>>,
}

impl Drop for MiduliveWindowsShell {
    fn drop(&mut self) {
        self.begin_shutdown();
    }
}

impl MiduliveWindowsShell {
    fn new(force_mic: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let cfg = Config::load();
        let language = cfg.ui.language;
        i18n::apply(language);
        let output_dir = cfg.output.record_dir.clone();
        if let Err(err) = std::fs::create_dir_all(&output_dir) {
            log::warn!("Could not ensure GPUI output directory '{output_dir}': {err}");
        }
        let initial_video = VideoOutputConfig {
            width: cfg.video.width,
            height: cfg.video.height,
            fps: cfg.video.fps,
            video_bitrate_kbps: cfg.output.video_bitrate_kbps,
            audio_bitrate_kbps: cfg.output.audio_bitrate_kbps,
            use_native_resolution: false,
            hevc: cfg.output.record_codec == RecordCodec::Hevc,
        }
        .sanitized();
        let system_audio_enabled = !cfg.audio.system_muted;
        let mic_enabled = force_mic || !cfg.audio.mic_muted;
        let initial_sys_gain = cfg.audio.system_volume.clamp(0.0, SYSTEM_GAIN_MAX);
        let initial_mic_gain = cfg.audio.mic_volume.clamp(0.0, MIC_GAIN_MAX);
        let initial_mic_device = cfg.audio.mic_device.clone();

        let (engine, mut state) = match EngineRuntime::start(
            output_dir.clone(),
            initial_video,
            system_audio_enabled,
            mic_enabled,
            initial_sys_gain,
            initial_mic_gain,
            cfg.audio.voice_processing,
            cfg.audio.ai_noise_suppression,
            cfg.audio.noise_gate_enabled,
            cfg.audio.noise_gate_threshold_db,
            cfg.output.multitrack_audio,
            cfg.output.record_vertical,
            cfg.output.stream_bitrate_kbps,
            cfg.output.separate_stream_encoder,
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
                fallback.video = initial_video;
                fallback.set_system_gain(initial_sys_gain);
                fallback.set_mic_gain(initial_mic_gain);
                fallback.voice_processing = cfg.audio.voice_processing;
                fallback.ai_noise_suppression = cfg.audio.ai_noise_suppression;
                fallback.set_noise_gate(
                    cfg.audio.noise_gate_enabled,
                    cfg.audio.noise_gate_threshold_db,
                );
                fallback.multitrack_audio = cfg.output.multitrack_audio;
                fallback.record_vertical = cfg.output.record_vertical;
                fallback.stream_bitrate_kbps = cfg.output.stream_bitrate_kbps;
                fallback.separate_stream_encoder = cfg.output.separate_stream_encoder;
                fallback.last_error = Some(err);
                (None, fallback)
            }
        };
        state.pause_preview_on_record = cfg.ui.pause_preview_on_record;
        state.replay_buffer_enabled = cfg.output.replay_buffer_enabled;
        state.replay_buffer_secs = sanitize_duration_secs(cfg.output.replay_buffer_secs);
        state.hotkey_feedback_sound = cfg.ui.hotkey_feedback_sound;
        state.hotkeys = cfg.ui.hotkeys.clone();
        state.settings_size = cfg.ui.settings_size.min(2);
        state.ui_scale_percent = cfg.ui.ui_scale_percent.clamp(85, 135);
        state.minimize_to_tray = cfg.ui.minimize_to_tray;

        let initial_bindings = vec![
            (HotkeyAction::SaveReplay, state.hotkeys.save_replay.clone()),
            (
                HotkeyAction::ToggleRecording,
                state.hotkeys.toggle_recording.clone(),
            ),
            (
                HotkeyAction::ToggleMicMute,
                state.hotkeys.toggle_mic_mute.clone(),
            ),
            (
                HotkeyAction::ToggleStreaming,
                state.hotkeys.toggle_streaming.clone(),
            ),
        ];
        let (hotkey_mgr, hotkey_status) = GlobalHotkeyManager::start(&initial_bindings);

        let mic_slider = cx.new(|_| {
            SliderState::new()
                .min(0.)
                .max(1.0)
                .step(0.01)
                .default_value(mic_gain_to_slider(state.mic_gain))
        });
        let system_slider = cx.new(|_| {
            SliderState::new()
                .min(0.)
                .max(SYSTEM_GAIN_MAX)
                .step(0.01)
                .default_value(state.system_gain)
        });
        let bitrate_slider = cx.new(|_| {
            SliderState::new()
                .min(VIDEO_BITRATE_MIN_KBPS as f32)
                .max(VIDEO_BITRATE_MAX_KBPS as f32)
                .step(VIDEO_BITRATE_STEP_KBPS as f32)
                .default_value(state.video.video_bitrate_kbps as f32)
        });
        let noise_gate_slider = cx.new(|_| {
            SliderState::new()
                .min(NOISE_GATE_MIN_THRESHOLD_DB)
                .max(NOISE_GATE_MAX_THRESHOLD_DB)
                .step(1.0)
                .default_value(state.noise_gate_threshold_db)
        });

        // Cancela el timer de polling y apaga el motor ANTES de destruir el HWND Win32,
        // eliminando el spam de `ERROR_INVALID_WINDOW_HANDLE (0x80070578)` al cerrar.
        let shell = cx.weak_entity();
        window.on_window_should_close(cx, move |_window, cx| {
            let mut allow_close = true;
            let _ = shell.update(cx, |this, _cx| {
                if this.state.minimize_to_tray
                    && !this.force_quit
                    && let Some(tray) = this.tray_manager.as_ref()
                {
                    tray.set_main_window_visible(false);
                    allow_close = false;
                } else {
                    this.begin_shutdown();
                }
            });
            allow_close
        });

        let mut subs = vec![
            cx.subscribe(&mic_slider, |this: &mut Self, _, ev: &SliderEvent, cx| {
                let pos = match ev {
                    SliderEvent::Change(v) | SliderEvent::Release(v) => v.start(),
                };
                this.set_mic_gain(slider_to_mic_gain(pos), cx);
            }),
            cx.subscribe(&system_slider, |this: &mut Self, _, ev: &SliderEvent, cx| {
                let gain = match ev {
                    SliderEvent::Change(v) | SliderEvent::Release(v) => v.start(),
                };
                this.set_system_gain(gain, cx);
            }),
            cx.subscribe(&bitrate_slider, |this: &mut Self, _, ev: &SliderEvent, cx| {
                let kbps = match ev {
                    SliderEvent::Change(v) | SliderEvent::Release(v) => v.start().round() as u32,
                };
                this.set_video_bitrate_kbps(kbps, cx);
            }),
            cx.subscribe(&noise_gate_slider, |this: &mut Self, _, ev: &SliderEvent, cx| {
                let db = match ev {
                    SliderEvent::Change(v) | SliderEvent::Release(v) => v.start(),
                };
                this.set_noise_gate_threshold_db(db, cx);
            }),
        ];

        let destinations = load_destinations_from_config(&cfg);
        let mut dest_server_inputs: HashMap<&'static str, Entity<InputState>> = HashMap::new();
        let mut dest_key_inputs: HashMap<&'static str, Entity<InputState>> = HashMap::new();
        for dest in &destinations {
            let dest_id = dest.id;
            let server_val = dest.server.clone();
            let server_input = cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(server_val)
                    .placeholder("rtmps://... o rtmp://...")
            });
            subs.push(cx.subscribe(
                &server_input,
                move |this: &mut Self, input, ev: &InputEvent, cx| {
                    if matches!(ev, InputEvent::Change) {
                        let val = input.read(cx).value().trim().to_string();
                        if let Some(d) = this.destinations.iter_mut().find(|d| d.id == dest_id)
                            && d.server != val
                        {
                            d.server = val;
                            persist_shell_config(&this.state, &this.destinations, this.language);
                            cx.notify();
                        }
                    }
                },
            ));
            dest_server_inputs.insert(dest_id, server_input);

            let key_val = dest.key.clone();
            let key_input = cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(key_val)
                    .placeholder(tr("Clave de emisión (Stream Key)", "Stream Key"))
                    .masked(true)
            });
            subs.push(cx.subscribe(
                &key_input,
                move |this: &mut Self, input, ev: &InputEvent, cx| {
                    if matches!(ev, InputEvent::Change) {
                        let val = input.read(cx).value().trim().to_string();
                        if let Some(d) = this.destinations.iter_mut().find(|d| d.id == dest_id)
                            && d.key != val
                        {
                            d.key = val;
                            persist_shell_config(&this.state, &this.destinations, this.language);
                            cx.notify();
                        }
                    }
                },
            ));
            dest_key_inputs.insert(dest_id, key_input);
        }

        let poll_task = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(UI_POLL_INTERVAL).await;
                let keep_going = this
                    .update_in(cx, |shell, window, cx| shell.poll_engine(window, cx))
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        });

        let scenes_path = windows_scenes_path();
        let (mut scenes, restored_vertical) =
            match PersistedWindowsScenes::load_from_path(&scenes_path, state.selected_display_index()) {
                Some(p) => (p.manager, p.show_vertical),
                None => (SceneManager::default_coding(state.selected_display_index()), false),
            };
        scenes.ensure_rasters_fresh();

        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        let tray_labels = TrayLabels {
            toggle_visible: tr("Mostrar / Ocultar VantaLive", "Show / Hide VantaLive").to_string(),
            toggle_recording: tr("Iniciar / Detener grabación", "Start / Stop recording").to_string(),
            save_replay: tr("Guardar clip (Replay)", "Save clip (Replay)").to_string(),
            quit: tr("Salir de VantaLive", "Quit VantaLive").to_string(),
        };
        let tray_icon = rasterize_val_live_icon_rgba(32);
        let (tray_manager, tray_rx) = match SystemTrayManager::start("VantaLive", tray_icon, tray_labels) {
            Ok((mgr, rx)) => (Some(mgr), Some(rx)),
            Err(err) => {
                log::warn!("System tray unavailable: {err}");
                (None, None)
            }
        };

        let mut shell = Self {
            state,
            engine,
            scenes,
            destinations,
            dest_server_inputs,
            dest_key_inputs,
            language,
            image_layer_cache: HashMap::new(),
            last_revision: 0,
            last_preview_seq: 0,
            last_preview_v_seq: 0,
            preview_surface_h: None,
            preview_surface_v: None,
            zerocopy_logged: false,
            preview_image: None,
            preview_image_v: None,
            preview_bounds_h: Rc::new(Cell::new(None)),
            preview_bounds_v: Rc::new(Cell::new(None)),
            active_canvas: CanvasId::Horizontal,
            source_drag: None,
            mic_slider,
            system_slider,
            bitrate_slider,
            noise_gate_slider,
            meter_db: [FLOOR_DB; 6],
            meter_held: [FLOOR_DB; 6],
            last_meter_tick: Instant::now(),
            show_horizontal: true,
            show_vertical: restored_vertical,
            show_add_source_menu: false,
            context_menu: None,
            editing_scene_rename: None,
            editing_source: None,
            available_cameras: Vec::new(),
            available_windows: Vec::new(),
            show_settings: std::env::var("VANTALIVE_VERIFY_TAB").is_ok(),
            settings_tab: match std::env::var("VANTALIVE_VERIFY_TAB")
                .unwrap_or_default()
                .to_ascii_lowercase()
                .as_str()
            {
                "hotkeys" => SettingsTab::Hotkeys,
                "stream" => SettingsTab::Stream,
                "general" => SettingsTab::General,
                "recording" => SettingsTab::Recording,
                _ => SettingsTab::Recording,
            },
            settings_mode: SettingsMode::Simple,
            selected_stream_dest: 0,
            hotkey_manager: Some(hotkey_mgr),
            tray_manager,
            tray_rx,
            last_tray_status: TrayStatus::Idle,
            shortcut_status: None,
            hotkey_status,
            capturing_hotkey: None,
            hotkey_capture_error: None,
            replay_toast: None,
            last_seen_replay_seq: 0,
            preview_paused: false,
            preview_paused_for_gaming: false,
            preview_manual_override: None,
            closing: false,
            force_quit: false,
            scenes_dirty_since: None,
            focus_handle,
            _subs: subs,
            poll_task: Some(poll_task),
        };
        shell.sync_layers_to_engine();
        if shell.state.replay_buffer_enabled {
            shell.send_cmd(EngineCommand::SetReplayBuffer {
                enabled: true,
                secs: shell.state.replay_buffer_secs,
            });
        }
        shell.scenes_dirty_since = None;
        shell
    }

    fn flush_persisted_scenes(&mut self) {
        self.scenes_dirty_since = None;
        let payload = PersistedWindowsScenes {
            show_vertical: self.show_vertical,
            manager: self.scenes.clone(),
        };
        if let Err(err) = payload.save_to_path(&windows_scenes_path()) {
            log::warn!("Could not persist VantaLive scenes: {err}");
        }
    }

    fn begin_shutdown(&mut self) {
        self.closing = true;
        self.source_drag = None;
        if self.scenes_dirty_since.is_some() {
            self.flush_persisted_scenes();
        }
        drop(self.poll_task.take());
        drop(self.hotkey_manager.take());
        drop(self.tray_rx.take());
        drop(self.tray_manager.take());
        drop(self.engine.take());
    }

    fn poll_engine(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.closing {
            return false;
        }

        let mut changed = false;

        let mut triggered_actions = Vec::new();
        if let Some(mgr) = self.hotkey_manager.as_ref() {
            while let Some(act) = mgr.try_recv() {
                triggered_actions.push(act);
            }
        }
        if !triggered_actions.is_empty() && self.capturing_hotkey.is_none() {
            for act in triggered_actions {
                self.handle_global_hotkey(act, cx);
            }
            changed = true;
        }

        let mut tray_actions = Vec::new();
        if let Some(rx) = self.tray_rx.as_ref() {
            while let Ok(act) = rx.try_recv() {
                tray_actions.push(act);
            }
        }
        for act in tray_actions {
            match act {
                TrayAction::ToggleVisible => {
                    if let Some(tray) = self.tray_manager.as_ref() {
                        tray.toggle_main_window();
                    }
                }
                TrayAction::ToggleRecording => {
                    self.toggle_recording(cx);
                }
                TrayAction::SaveReplay => {
                    self.save_replay_clip(cx);
                }
                TrayAction::Quit => {
                    self.force_quit = true;
                    self.begin_shutdown();
                    cx.quit();
                    return false;
                }
            }
            changed = true;
        }

        let Some(engine) = self.engine.as_ref() else {
            return changed;
        };

        if let Ok(guard) = engine.snapshot.try_lock()
            && guard.revision != self.last_revision
        {
            self.last_revision = guard.revision;
            let pause_preview_on_record = self.state.pause_preview_on_record;
            let hotkey_feedback_sound = self.state.hotkey_feedback_sound;
            let hotkeys = self.state.hotkeys.clone();
            let settings_size = self.state.settings_size;
            let ui_scale_percent = self.state.ui_scale_percent;
            let minimize_to_tray = self.state.minimize_to_tray;
            self.state = guard.state.clone();
            self.state.pause_preview_on_record = pause_preview_on_record;
            self.state.hotkey_feedback_sound = hotkey_feedback_sound;
            self.state.hotkeys = hotkeys;
            self.state.settings_size = settings_size;
            self.state.ui_scale_percent = ui_scale_percent;
            self.state.minimize_to_tray = minimize_to_tray;
            if self.state.last_replay_saved_seq != self.last_seen_replay_seq {
                self.last_seen_replay_seq = self.state.last_replay_saved_seq;
                let clip_label = self
                    .state
                    .last_replay_clip_name
                    .clone()
                    .unwrap_or_else(|| tr("Clip guardado", "Clip saved").to_string());
                self.replay_toast = Some((clip_label, Instant::now()));
                self.play_tone(FeedbackTone::ClipSaved);
            }
            changed = true;
        }

        if let Some((_, at)) = self.replay_toast.as_ref()
            && at.elapsed() >= Duration::from_secs(4)
        {
            self.replay_toast = None;
            changed = true;
        }

        // Optimización Gaming / Valorant: si la ventana está minimizada/oculta o si el toggle
        // "Pausar preview al grabar" está activo durante una grabación o Replay Buffer, suspendemos
        // el readback GPU→CPU (`preview_readback_loop`) y evitamos copias/subidas de `bgra_output`.
        let vp = window.viewport_size();
        let window_hidden = vp.width <= px(1.)
            || vp.height <= px(1.)
            || ::platform::windows::window::is_process_window_minimized_or_hidden();
        let auto_recording_pause = self.state.pause_preview_on_record
            && (self.state.phase == RecordingPhase::Recording
                || self.state.replay_active
                || self.state.is_streaming());
        let stage_paused = match self.preview_manual_override {
            Some(v) => v,
            None => auto_recording_pause,
        };
        let should_pause_preview = window_hidden || stage_paused;

        if self.preview_paused != should_pause_preview {
            self.preview_paused = should_pause_preview;
            engine
                .preview_paused
                .store(should_pause_preview, Ordering::Release);
            if !should_pause_preview {
                notify_preview_wake(&engine.preview_wake);
                notify_preview_wake(&engine.preview_v_wake);
            }
            changed = true;
        }
        if self.preview_paused_for_gaming != stage_paused {
            self.preview_paused_for_gaming = stage_paused;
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

        if !should_pause_preview {
            if let Some(shared) = engine.preview_slot.shared_bgra_preview() {
                if !self.zerocopy_logged {
                    self.zerocopy_logged = true;
                    log::info!("[PREVIEW] Zero-copy DXGI PaintSurface active (readback=off)");
                    eprintln!("[PREVIEW] Zero-copy DXGI PaintSurface active (readback=off)");
                }
                let next_surface = WindowsDxgiSurface {
                    shared_handle: shared.handle,
                    width: shared.width,
                    height: shared.height,
                };
                if self.preview_surface_h != Some(next_surface)
                    || shared.frame_seq != self.last_preview_seq
                {
                    self.preview_surface_h = Some(next_surface);
                    self.last_preview_seq = shared.frame_seq;
                    if let Some(old_img) = self.preview_image.take() {
                        let _ = window.drop_image(old_img);
                    }
                    changed = true;
                }
            } else {
                if self.preview_surface_h.is_some() {
                    self.preview_surface_h = None;
                    changed = true;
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
            }

            if let Some(shared) = engine.preview_v_slot.shared_bgra_preview() {
                let next_surface = WindowsDxgiSurface {
                    shared_handle: shared.handle,
                    width: shared.width,
                    height: shared.height,
                };
                if self.preview_surface_v != Some(next_surface)
                    || shared.frame_seq != self.last_preview_v_seq
                {
                    self.preview_surface_v = Some(next_surface);
                    self.last_preview_v_seq = shared.frame_seq;
                    if let Some(old_img) = self.preview_image_v.take() {
                        let _ = window.drop_image(old_img);
                    }
                    changed = true;
                }
            } else {
                if self.preview_surface_v.is_some() {
                    self.preview_surface_v = None;
                    changed = true;
                }
                let next_v_frame = engine
                    .preview_v_frame
                    .try_lock()
                    .ok()
                    .and_then(|mut guard| guard.take());
                if let Some(frame) = next_v_frame
                    && frame.seq != self.last_preview_v_seq
                    && let Some(render_img) =
                        bgra_frame_to_render_image(frame.width, frame.height, frame.bytes)
                {
                    self.last_preview_v_seq = frame.seq;
                    if let Some(old_img) = self.preview_image_v.replace(render_img) {
                        let _ = window.drop_image(old_img);
                    }
                    changed = true;
                }
            }
        }

        if self.source_drag.is_none()
            && self
                .scenes_dirty_since
                .is_some_and(|t| t.elapsed() >= Duration::from_millis(400))
        {
            self.flush_persisted_scenes();
        }

        let next_tray_status = match (
            self.state.phase == RecordingPhase::Recording && !self.state.recording_paused,
            self.state.stream_phase == StreamPhase::Live,
            self.state.replay_active,
        ) {
            (true, true, _) => TrayStatus::LiveAndRecording,
            (true, false, _) => TrayStatus::Recording,
            (false, true, _) => TrayStatus::Streaming,
            (false, false, true) => TrayStatus::ReplayOnly,
            (false, false, false) => TrayStatus::Idle,
        };
        if next_tray_status != self.last_tray_status {
            self.last_tray_status = next_tray_status;
            if let Some(tray) = self.tray_manager.as_ref() {
                let tip = match next_tray_status {
                    TrayStatus::Idle => "VantaLive",
                    TrayStatus::Recording => tr("VantaLive · Grabando (REC)", "VantaLive · Recording (REC)"),
                    TrayStatus::Streaming => tr("VantaLive · En vivo (LIVE)", "VantaLive · Live (Streaming)"),
                    TrayStatus::LiveAndRecording => {
                        tr("VantaLive · En vivo + Grabando", "VantaLive · Live + Recording")
                    }
                    TrayStatus::ReplayOnly => {
                        tr("VantaLive · Replay Buffer activo", "VantaLive · Replay Buffer armed")
                    }
                };
                tray.set_status(next_tray_status, tip);
            }
        }

        if changed && !window_hidden {
            cx.notify();
        }
        true
    }

    fn sync_layers_to_engine(&mut self) {
        let scene = self.scenes.active_scene_mut();
        let horizontal = build_layer_specs(
            scene,
            CanvasId::Horizontal,
            DisplayRotation::Identity,
            &mut self.image_layer_cache,
        );
        let vertical = if self.show_vertical {
            build_layer_specs(
                scene,
                CanvasId::Vertical,
                DisplayRotation::Identity,
                &mut self.image_layer_cache,
            )
        } else {
            Vec::new()
        };
        self.send_cmd(EngineCommand::SetLayers {
            horizontal,
            vertical_enabled: self.show_vertical,
            vertical,
        });
        if !self.closing {
            self.scenes_dirty_since = Some(Instant::now());
        }
    }

    fn send_cmd(&self, cmd: EngineCommand) {
        if let Some(engine) = self.engine.as_ref() {
            let _ = engine.cmd_tx.send(cmd);
        }
    }

    fn set_video_resolution(&mut self, width: u32, height: u32, use_native: bool, cx: &mut Context<Self>) {
        if self.state.set_video_resolution(width, height, use_native) {
            self.send_cmd(EngineCommand::SetVideoConfig(self.state.video));
            persist_shell_config(&self.state, &self.destinations, self.language);
            cx.notify();
        }
    }

    fn set_video_fps(&mut self, fps: u32, cx: &mut Context<Self>) {
        if self.state.set_video_fps(fps) {
            self.send_cmd(EngineCommand::SetVideoConfig(self.state.video));
            persist_shell_config(&self.state, &self.destinations, self.language);
            cx.notify();
        }
    }

    fn set_video_bitrate_kbps(&mut self, kbps: u32, cx: &mut Context<Self>) {
        if self.state.set_video_bitrate_kbps(kbps) {
            self.send_cmd(EngineCommand::SetVideoConfig(self.state.video));
            persist_shell_config(&self.state, &self.destinations, self.language);
            cx.notify();
        }
    }

    fn apply_bitrate_preset(&mut self, kbps: u32, window: &mut Window, cx: &mut Context<Self>) {
        if !self.state.can_change_capture_settings() {
            return;
        }
        self.bitrate_slider.update(cx, |s, cx| {
            s.set_value(kbps as f32, window, cx);
        });
        self.set_video_bitrate_kbps(kbps, cx);
    }

    fn set_video_hevc(&mut self, hevc: bool, cx: &mut Context<Self>) {
        if self.state.set_video_hevc(hevc) {
            self.send_cmd(EngineCommand::SetVideoConfig(self.state.video));
            persist_shell_config(&self.state, &self.destinations, self.language);
            cx.notify();
        }
    }

    fn toggle_multitrack_audio(&mut self, cx: &mut Context<Self>) {
        if !self.state.can_change_capture_settings() {
            return;
        }
        let next = !self.state.multitrack_audio;
        self.state.multitrack_audio = next;
        self.send_cmd(EngineCommand::SetMultitrackAudio(next));
        persist_shell_config(&self.state, &self.destinations, self.language);
        cx.notify();
    }

    fn toggle_record_vertical(&mut self, cx: &mut Context<Self>) {
        if !self.state.can_change_capture_settings() {
            return;
        }
        let next = !self.state.record_vertical;
        self.state.record_vertical = next;
        self.send_cmd(EngineCommand::SetRecordVertical(next));
        persist_shell_config(&self.state, &self.destinations, self.language);
        cx.notify();
    }

    fn set_stream_bitrate(&mut self, kbps: Option<u32>, cx: &mut Context<Self>) {
        if self.state.stream_phase != StreamPhase::Idle {
            return;
        }
        let next = kbps.map(|k| k.clamp(VIDEO_BITRATE_MIN_KBPS, VIDEO_BITRATE_MAX_KBPS));
        if self.state.stream_bitrate_kbps == next {
            return;
        }
        self.state.stream_bitrate_kbps = next;
        self.send_cmd(EngineCommand::SetStreamBitrate(next));
        persist_shell_config(&self.state, &self.destinations, self.language);
        cx.notify();
    }

    fn set_separate_stream_encoder(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if !self.state.can_change_capture_settings() {
            return;
        }
        if self.state.separate_stream_encoder == enabled {
            return;
        }
        self.state.separate_stream_encoder = enabled;
        self.send_cmd(EngineCommand::SetSeparateStreamEncoder(enabled));
        persist_shell_config(&self.state, &self.destinations, self.language);
        cx.notify();
    }

    fn set_audio_bitrate_kbps(&mut self, kbps: u32, cx: &mut Context<Self>) {
        if self.state.set_audio_bitrate_kbps(kbps) {
            self.send_cmd(EngineCommand::SetVideoConfig(self.state.video));
            persist_shell_config(&self.state, &self.destinations, self.language);
            cx.notify();
        }
    }

    fn apply_simple_preset(
        &mut self,
        preset: SimpleOutputPreset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.apply_simple_preset(preset) {
            let kbps = self.state.video.video_bitrate_kbps as f32;
            self.bitrate_slider.update(cx, |s, cx| {
                s.set_value(kbps, window, cx);
            });
            self.send_cmd(EngineCommand::SetVideoConfig(self.state.video));
            persist_shell_config(&self.state, &self.destinations, self.language);
            cx.notify();
        }
    }

    fn toggle_pause_preview_on_record(&mut self, cx: &mut Context<Self>) {
        self.state.pause_preview_on_record = !self.state.pause_preview_on_record;
        self.preview_manual_override = None;
        persist_shell_config(&self.state, &self.destinations, self.language);
        cx.notify();
    }

    fn toggle_quick_preview_pause(&mut self, cx: &mut Context<Self>) {
        let next_paused = !self.preview_paused_for_gaming;
        self.preview_manual_override = Some(next_paused);
        self.preview_paused_for_gaming = next_paused;
        self.preview_paused = next_paused;
        if let Some(engine) = &self.engine {
            engine.preview_paused.store(next_paused, Ordering::Release);
            if !next_paused {
                notify_preview_wake(&engine.preview_wake);
                notify_preview_wake(&engine.preview_v_wake);
            }
        }
        cx.notify();
    }

    fn set_language(&mut self, language: Language, cx: &mut Context<Self>) {
        if self.language != language {
            self.language = language;
            i18n::apply(language);
            persist_shell_config(&self.state, &self.destinations, self.language);
            cx.notify();
        }
    }

    fn reset_all_scene_layouts(&mut self, cx: &mut Context<Self>) {
        let canvas = self.active_canvas;
        let scene = self.scenes.active_scene_mut();
        for src in &mut scene.sources {
            if !src.locked {
                src.layout_mut(canvas).reset();
            }
        }
        self.state.reset_capture_transform();
        self.source_drag = None;
        self.sync_layers_to_engine();
        cx.notify();
    }

    fn toggle_destination(&mut self, id: &'static str, enabled: bool, cx: &mut Context<Self>) {
        let mut needs_vertical = false;
        let mut live_dest: Option<Destination> = None;
        if let Some(dest) = self.destinations.iter_mut().find(|d| d.id == id) {
            dest.enabled = enabled;
            needs_vertical = dest.vertical && enabled;
            live_dest = Some(dest.to_config_dest());
        }
        if needs_vertical && !self.show_vertical {
            self.show_vertical = true;
            self.sync_layers_to_engine();
        }
        persist_shell_config(&self.state, &self.destinations, self.language);
        if self.state.is_streaming()
            && let Some(dest) = live_dest
        {
            self.send_cmd(EngineCommand::SetStreamDestination { dest, enabled });
        }
        cx.notify();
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
        persist_shell_config(&self.state, &self.destinations, self.language);
        cx.notify();
    }

    fn toggle_mic(&mut self, cx: &mut Context<Self>) {
        let next = !self.state.mic_enabled;
        self.state.set_mic_enabled(next);
        self.send_cmd(EngineCommand::SetMicEnabled(next));
        persist_shell_config(&self.state, &self.destinations, self.language);
        cx.notify();
    }

    fn set_system_gain(&mut self, gain: f32, cx: &mut Context<Self>) {
        self.state.set_system_gain(gain);
        self.send_cmd(EngineCommand::SetSystemGain(self.state.system_gain));
        persist_shell_config(&self.state, &self.destinations, self.language);
        cx.notify();
    }

    fn set_mic_gain(&mut self, gain: f32, cx: &mut Context<Self>) {
        self.state.set_mic_gain(gain);
        self.send_cmd(EngineCommand::SetMicGain(self.state.mic_gain));
        persist_shell_config(&self.state, &self.destinations, self.language);
        cx.notify();
    }

    fn reset_selected_source_layout(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.scenes.selected_source_id
            && let Some(src) = self.scenes.active_scene_mut().source_mut(id)
        {
            if src.locked {
                return;
            }
            let canvas = self.active_canvas;
            *src.layout_mut(canvas) = src.kind.default_layout(canvas);
            if matches!(src.kind, SourceKind::Display { .. }) {
                self.state.reset_capture_transform();
            }
            self.source_drag = None;
            self.sync_layers_to_engine();
            cx.notify();
        }
    }

    fn canvas_size_u32(&self, canvas: CanvasId) -> (u32, u32) {
        match canvas {
            CanvasId::Horizontal => (self.state.video.width, self.state.video.height),
            CanvasId::Vertical => (VERTICAL_PREVIEW_WIDTH, VERTICAL_PREVIEW_HEIGHT),
        }
    }

    fn canvas_size_f32(&self, canvas: CanvasId) -> (f32, f32) {
        let (w, h) = self.canvas_size_u32(canvas);
        (w as f32, h as f32)
    }

    fn selected_source_rect_on(&self, canvas: CanvasId) -> Option<(u64, bool, CaptureRect)> {
        let id = self.scenes.selected_source_id?;
        let src = self.scenes.active_scene().source(id)?;
        if !src.visible {
            return None;
        }
        let rect = source_rect_on_canvas(
            src,
            canvas,
            self.state.active_desktop_size,
            self.canvas_size_u32(canvas),
            Some(&self.state.live_source_sizes),
        );
        Some((id, src.locked, rect))
    }

    fn window_pos_to_canvas(&self, canvas: CanvasId, pos: Point<Pixels>) -> Option<((f32, f32), f32)> {
        let stage_bounds = match canvas {
            CanvasId::Horizontal => self.preview_bounds_h.get()?,
            CanvasId::Vertical => self.preview_bounds_v.get()?,
        };
        let (cw, ch) = self.canvas_size_f32(canvas);
        let canvas_rect = fit_aspect_rect(stage_bounds, cw, ch);
        let rw = f32::from(canvas_rect.size.width);
        let rh = f32::from(canvas_rect.size.height);
        if rw <= 1.0 || rh <= 1.0 {
            return None;
        }
        let scale = cw / rw;
        let x = f32::from(pos.x - canvas_rect.origin.x) * scale;
        let y = f32::from(pos.y - canvas_rect.origin.y) * scale;
        Some(((x, y), scale))
    }

    fn has_open_modal(&self) -> bool {
        self.show_add_source_menu
            || self.context_menu.is_some()
            || self.editing_source.is_some()
            || self.show_settings
            || self.editing_scene_rename.is_some()
    }

    fn fit_source_to_screen(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(layout) = self.scenes.layout_mut(id, self.active_canvas) {
            *layout = LayerLayout::uniform(1.0, 0.0, 0.0, 0.0, CaptureScaleMode::Fit);
            self.sync_layers_to_engine();
            cx.notify();
        }
    }

    fn bring_source_to_front(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.scenes.bring_source_to_front(id) {
            self.sync_layers_to_engine();
            cx.notify();
        }
    }

    fn send_source_to_back(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.scenes.send_source_to_back(id) {
            self.sync_layers_to_engine();
            cx.notify();
        }
    }

    fn preview_right_click(
        &mut self,
        canvas: CanvasId,
        ev: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.editing_source.is_some() || self.show_settings || self.editing_scene_rename.is_some() {
            return;
        }
        self.show_add_source_menu = false;
        window.focus(&self.focus_handle, cx);
        let Some((pos, _scale)) = self.window_pos_to_canvas(canvas, ev.position) else {
            return;
        };
        self.active_canvas = canvas;
        let canvas_u32 = self.canvas_size_u32(canvas);
        let desktop_size = self.state.active_desktop_size;

        let target_id = resolve_canvas_click_target(
            self.scenes.active_scene(),
            canvas,
            pos,
            self.scenes.selected_source_id,
            desktop_size,
            canvas_u32,
            Some(&self.state.live_source_sizes),
        );
        if let Some(id) = target_id {
            self.scenes.selected_source_id = Some(id);
            self.context_menu = Some(SourceContextMenu {
                source_id: id,
                position: ev.position,
            });
            cx.notify();
        }
    }

    fn preview_mouse_down(
        &mut self,
        canvas: CanvasId,
        ev: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.has_open_modal() {
            return;
        }
        window.focus(&self.focus_handle, cx);
        let Some((pos, scale)) = self.window_pos_to_canvas(canvas, ev.position) else {
            return;
        };
        self.active_canvas = canvas;
        let canvas_u32 = self.canvas_size_u32(canvas);
        let desktop_size = self.state.active_desktop_size;

        if ev.click_count >= 2 {
            // Doble clic en borde o manija de la fuente seleccionada → ajustar a pantalla (100%).
            if let Some((sel_id, false, rect)) = self.selected_source_rect_on(canvas) {
                let border_margin = HANDLE_HIT_RADIUS * scale;
                if hit_test_handle(pos, rect, border_margin).is_some()
                    || point_on_rect_border(pos, rect, border_margin)
                {
                    self.source_drag = None;
                    self.fit_source_to_screen(sel_id, cx);
                    return;
                }
            }
            let target_id = resolve_canvas_click_target(
                self.scenes.active_scene(),
                canvas,
                pos,
                self.scenes.selected_source_id,
                desktop_size,
                canvas_u32,
                Some(&self.state.live_source_sizes),
            )
            .or(self.scenes.selected_source_id);
            if let Some(id) = target_id
                && let Some(src) = self.scenes.active_scene().source(id)
            {
                let is_display = matches!(src.kind, SourceKind::Display { .. });
                self.scenes.selected_source_id = Some(id);
                self.source_drag = None;
                if is_display {
                    self.fit_source_to_screen(id, cx);
                } else {
                    self.open_source_editor(id, window, cx);
                }
            }
            return;
        }

        // 1. Si hay fuente seleccionada visible y desbloqueada, priorizar siempre sus 8 manijas (resize/crop).
        if let Some((sel_id, false, rect)) = self.selected_source_rect_on(canvas)
            && let Some(src) = self.scenes.active_scene().source(sel_id)
            && let Some(handle) = hit_test_handle(pos, rect, HANDLE_HIT_RADIUS * scale)
        {
            let layout = src.layout(canvas).sanitized();
            let (nat_w, nat_h) = source_natural_size(
                src,
                desktop_size,
                canvas_u32,
                Some(&self.state.live_source_sizes),
            );
            let base_rect = compute_layer_rect(
                nat_w,
                nat_h,
                canvas_u32.0,
                canvas_u32.1,
                layout.mode,
                false,
                1.0,
                1.0,
                0.0,
                0.0,
            );
            self.source_drag = Some(SourceDrag {
                canvas,
                source_id: sel_id,
                kind: SourceDragKind::Resize(handle),
                start_mouse: pos,
                start_layout: layout,
                start_rect: rect,
                base_size: (base_rect.width() as f32, base_rect.height() as f32),
                anchor: opposite_handle_anchor(handle, rect),
            });
            cx.notify();
            return;
        }

        // 2. Resolución inteligente Z + tamaño: permite seleccionar una capa pequeña delante de
        //    Display Y también arrastrar una capa pequeña seleccionada detrás de Display.
        if let Some(hit_id) = resolve_canvas_click_target(
            self.scenes.active_scene(),
            canvas,
            pos,
            self.scenes.selected_source_id,
            desktop_size,
            canvas_u32,
            Some(&self.state.live_source_sizes),
        ) && let Some(src) = self.scenes.active_scene().source(hit_id)
        {
            let layout = src.layout(canvas).sanitized();
            let rect = source_rect_on_canvas(
                src,
                canvas,
                desktop_size,
                canvas_u32,
                Some(&self.state.live_source_sizes),
            );
            self.scenes.selected_source_id = Some(hit_id);
            self.source_drag = Some(SourceDrag {
                canvas,
                source_id: hit_id,
                kind: SourceDragKind::Move,
                start_mouse: pos,
                start_layout: layout,
                start_rect: rect,
                base_size: (rect.width() as f32, rect.height() as f32),
                anchor: (0.0, 0.0),
            });
            cx.notify();
        } else if self.scenes.selected_source_id.is_some() {
            self.scenes.selected_source_id = None;
            self.source_drag = None;
            cx.notify();
        }
    }

    fn preview_mouse_move(&mut self, canvas: CanvasId, ev: &MouseMoveEvent, cx: &mut Context<Self>) {
        if ev.pressed_button != Some(MouseButton::Left) {
            return;
        }
        let Some(drag) = self.source_drag else {
            return;
        };
        if drag.canvas != canvas {
            return;
        }
        let Some((pos, scale)) = self.window_pos_to_canvas(canvas, ev.position) else {
            return;
        };
        let canvas_f32 = self.canvas_size_f32(canvas);
        let free_aspect = ev.modifiers.shift;
        let alt_crop = ev.modifiers.alt;
        let next = match drag.kind {
            SourceDragKind::Move => compute_layout_drag_move(
                drag.start_layout,
                (pos.0 - drag.start_mouse.0, pos.1 - drag.start_mouse.1),
                canvas_f32,
                CENTER_SNAP_PX * scale,
            ),
            SourceDragKind::Resize(handle) if alt_crop => {
                let canvas_u32 = self.canvas_size_u32(canvas);
                let desktop_size = self.state.active_desktop_size;
                if let Some(src) = self.scenes.active_scene().source(drag.source_id) {
                    let (nat_w, nat_h) = source_natural_size(
                        src,
                        desktop_size,
                        canvas_u32,
                        Some(&self.state.live_source_sizes),
                    );
                    let uncropped = compute_layer_rect(
                        nat_w,
                        nat_h,
                        canvas_u32.0,
                        canvas_u32.1,
                        drag.start_layout.mode,
                        false,
                        drag.start_layout.scale_x,
                        drag.start_layout.scale_y,
                        drag.start_layout.offset_x,
                        drag.start_layout.offset_y,
                    );
                    compute_layout_drag_crop(handle, pos, drag.start_layout, uncropped)
                } else {
                    drag.start_layout
                }
            }
            SourceDragKind::Resize(handle) => compute_layout_drag_resize(
                handle,
                pos,
                drag.anchor,
                drag.start_layout,
                drag.start_rect,
                drag.base_size,
                canvas_f32,
                free_aspect,
            ),
        };
        if let Some(layout_mut) = self.scenes.layout_mut(drag.source_id, canvas)
            && *layout_mut != next
        {
            *layout_mut = next;
            self.sync_layers_to_engine();
            cx.notify();
        }
    }

    fn preview_mouse_up(&mut self) {
        self.source_drag = None;
    }

    // --- Gestión de Escenas ---

    fn select_scene(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.scenes.select_scene(index) {
            self.source_drag = None;
            self.editing_source = None;
            self.sync_layers_to_engine();
            cx.notify();
        }
    }

    fn create_scene(&mut self, cx: &mut Context<Self>) {
        let name = format!("{} {}", tr("Escena", "Scene"), self.scenes.scenes.len() + 1);
        self.scenes.create_scene(name, self.state.selected_display_index());
        self.source_drag = None;
        self.editing_source = None;
        self.sync_layers_to_engine();
        cx.notify();
    }

    fn duplicate_scene(&mut self, cx: &mut Context<Self>) {
        self.scenes.duplicate_active_scene();
        self.source_drag = None;
        self.editing_source = None;
        self.sync_layers_to_engine();
        cx.notify();
    }

    fn delete_scene(&mut self, cx: &mut Context<Self>) {
        if self.scenes.delete_active_scene() {
            self.source_drag = None;
            self.editing_source = None;
            self.sync_layers_to_engine();
            cx.notify();
        }
    }

    fn open_rename_scene(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.scenes.active_scene().name.clone();
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(current)
                .placeholder(tr("Nombre de la escena", "Scene name"))
        });
        self.editing_scene_rename = Some(input);
        cx.notify();
    }

    fn confirm_rename_scene(&mut self, cx: &mut Context<Self>) {
        if let Some(input) = self.editing_scene_rename.take() {
            let next_name = input.read(cx).value().to_string();
            let _ = self.scenes.rename_active_scene(next_name);
            cx.notify();
        }
    }

    // --- Gestión de Fuentes ---

    fn select_source(&mut self, id: u64, cx: &mut Context<Self>) {
        self.scenes.selected_source_id = Some(id);
        self.source_drag = None;
        cx.notify();
    }

    fn refresh_cameras(&mut self) {
        if let Ok(cams) = enumerate_cameras() {
            self.available_cameras = cams;
        }
    }

    fn refresh_windows(&mut self) {
        if let Ok(wins) = enumerate_windows() {
            self.available_windows = wins;
        }
    }

    fn add_source(&mut self, preset: SourcePreset, window: &mut Window, cx: &mut Context<Self>) {
        let new_id = self.scenes.add_source(preset, self.state.selected_display_index());
        self.show_add_source_menu = false;

        let open_picker = match preset {
            SourcePreset::Camera => {
                self.refresh_cameras();
                if let Some(first) = self.available_cameras.first().cloned()
                    && let Some(src) = self.scenes.active_scene_mut().source_mut(new_id)
                    && let SourceKind::Camera { device_id, name } = &mut src.kind
                {
                    *device_id = first.id;
                    *name = first.name.clone();
                    src.name = first.name;
                }
                self.available_cameras.len() != 1
            }
            SourcePreset::Window => {
                self.refresh_windows();
                if let Some(first) = self.available_windows.first().cloned()
                    && let Some(src) = self.scenes.active_scene_mut().source_mut(new_id)
                    && let SourceKind::Window { hwnd_id, title } = &mut src.kind
                {
                    *hwnd_id = first.hwnd_id;
                    *title = first.title.clone();
                    src.name = first.title;
                }
                true
            }
            SourcePreset::Web => true,
            _ => false,
        };

        self.sync_layers_to_engine();
        if open_picker {
            self.open_source_editor(new_id, window, cx);
        } else {
            cx.notify();
        }
    }

    fn remove_source(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.scenes.remove_source(id) {
            if self.editing_source.as_ref().is_some_and(|e| e.source_id == id) {
                self.editing_source = None;
            }
            self.image_layer_cache.remove(&id);
            self.sync_layers_to_engine();
            cx.notify();
        }
    }

    fn toggle_source_visible(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.scenes.toggle_source_visible(id) {
            self.sync_layers_to_engine();
            cx.notify();
        }
    }

    fn toggle_source_locked(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.scenes.toggle_source_locked(id) {
            if self.source_drag.is_some_and(|d| d.source_id == id) {
                self.source_drag = None;
            }
            cx.notify();
        }
    }

    fn move_source_up(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.scenes.move_source_up(id) {
            self.sync_layers_to_engine();
            cx.notify();
        }
    }

    fn move_source_down(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.scenes.move_source_down(id) {
            self.sync_layers_to_engine();
            cx.notify();
        }
    }

    fn open_source_editor(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(src) = self.scenes.active_scene().source(id).cloned() else {
            return;
        };
        match &src.kind {
            SourceKind::Camera { .. } => self.refresh_cameras(),
            SourceKind::Window { .. } => self.refresh_windows(),
            _ => {}
        }
        let (val_a, ph_a, val_b, ph_b, val_c, ph_c) = match &src.kind {
            SourceKind::Web { url, width, height } => (
                url.clone(),
                tr(
                    "https://streamelements.com/overlay/...",
                    "https://streamelements.com/overlay/...",
                ),
                width.to_string(),
                "1280",
                height.to_string(),
                "720",
            ),
            SourceKind::Title(cfg) => (
                cfg.heading.clone(),
                tr("Título del banner", "Banner heading"),
                cfg.subtitle.clone(),
                tr("Subtítulo", "Subtitle"),
                String::new(),
                "",
            ),
            SourceKind::Checklist(cfg) => (
                cfg.heading.clone(),
                tr("Cabecera (ej. TODAY'S STREAM)", "Header (e.g. TODAY'S STREAM)"),
                String::new(),
                tr("Nuevo ítem de checklist...", "New checklist item..."),
                String::new(),
                "",
            ),
            SourceKind::Chat(_) => (
                "midudev".to_string(),
                tr("Usuario", "Author"),
                String::new(),
                tr("Mensaje de chat...", "Chat message..."),
                String::new(),
                "",
            ),
            _ => (String::new(), "", String::new(), "", String::new(), ""),
        };
        let initial_window_hwnd = match &src.kind {
            SourceKind::Window { hwnd_id, .. } => *hwnd_id,
            _ => 0,
        };
        let input_a = cx.new(|cx| InputState::new(window, cx).default_value(val_a).placeholder(ph_a));
        let input_b = cx.new(|cx| InputState::new(window, cx).default_value(val_b).placeholder(ph_b));
        let input_c = cx.new(|cx| InputState::new(window, cx).default_value(val_c).placeholder(ph_c));
        if let Some(prev) = self.editing_source.take()
            && let Some(old_img) = prev.window_preview_image
        {
            let _ = window.drop_image(old_img);
        }
        self.scenes.selected_source_id = Some(id);
        self.editing_source = Some(SourceEditorState {
            source_id: id,
            input_a,
            input_b,
            input_c,
            web_error: None,
            pending_window: None,
            window_preview_image: None,
            window_preview_loading: false,
            window_preview_error: None,
            window_preview_req_id: 0,
        });
        if initial_window_hwnd != 0 {
            self.request_window_thumbnail(initial_window_hwnd, window, cx);
        } else {
            cx.notify();
        }
    }

    fn close_source_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ed) = self.editing_source.take()
            && let Some(old_img) = ed.window_preview_image
        {
            let _ = window.drop_image(old_img);
        }
        cx.notify();
    }

    fn request_window_thumbnail(&mut self, hwnd_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ed) = self.editing_source.as_mut() else {
            return;
        };
        ed.window_preview_req_id = ed.window_preview_req_id.wrapping_add(1);
        let req_id = ed.window_preview_req_id;
        if hwnd_id == 0 {
            if let Some(old_img) = ed.window_preview_image.take() {
                let _ = window.drop_image(old_img);
            }
            ed.window_preview_loading = false;
            ed.window_preview_error = None;
            cx.notify();
            return;
        }
        ed.window_preview_loading = true;
        ed.window_preview_error = None;
        cx.notify();

        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { capture_window_thumbnail(hwnd_id, 460, 260) })
                .await;
            let _ = this.update_in(cx, |shell, window, cx| {
                let Some(ed) = shell.editing_source.as_mut() else {
                    return;
                };
                if ed.window_preview_req_id != req_id {
                    return;
                }
                ed.window_preview_loading = false;
                match result {
                    Ok((w, h, bytes)) => {
                        if let Some(render_img) = bgra_frame_to_render_image(w, h, bytes) {
                            if let Some(old_img) = ed.window_preview_image.replace(render_img) {
                                let _ = window.drop_image(old_img);
                            }
                            ed.window_preview_error = None;
                        } else {
                            if let Some(old_img) = ed.window_preview_image.take() {
                                let _ = window.drop_image(old_img);
                            }
                            ed.window_preview_error = Some("Invalid thumbnail frame".into());
                        }
                    }
                    Err(err) => {
                        if let Some(old_img) = ed.window_preview_image.take() {
                            let _ = window.drop_image(old_img);
                        }
                        ed.window_preview_error = Some(err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn browse_logo_file(&mut self, source_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(tr("Seleccionar logo (PNG, JPG, SVG)", "Select logo (PNG, JPG, SVG)").into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(path) = paths.into_iter().next()
            {
                let _ = this.update(cx, |shell, cx| {
                    if let Some(src) = shell.scenes.active_scene_mut().source_mut(source_id)
                        && let SourceKind::Logo(cfg) = &mut src.kind
                    {
                        cfg.path = Some(path);
                        src.mark_dirty();
                        shell.sync_layers_to_engine();
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn toggle_horizontal_canvas(&mut self, cx: &mut Context<Self>) {
        if self.show_horizontal && !self.show_vertical {
            return;
        }
        self.show_horizontal = !self.show_horizontal;
        if !self.show_horizontal {
            self.active_canvas = CanvasId::Vertical;
        } else {
            self.active_canvas = CanvasId::Horizontal;
        }
        cx.notify();
    }

    fn toggle_vertical_canvas(&mut self, cx: &mut Context<Self>) {
        if self.show_vertical && !self.show_horizontal {
            return;
        }
        self.show_vertical = !self.show_vertical;
        if self.show_vertical {
            self.active_canvas = CanvasId::Vertical;
        } else {
            self.active_canvas = CanvasId::Horizontal;
            self.preview_surface_v = None;
            self.preview_image_v = None;
            self.last_preview_v_seq = 0;
        }
        self.sync_layers_to_engine();
        cx.notify();
    }

    fn toggle_voice_processing(&mut self, cx: &mut Context<Self>) {
        let next = !self.state.voice_processing;
        self.state.voice_processing = next;
        self.send_cmd(EngineCommand::SetVoiceProcessing(next));
        persist_shell_config(&self.state, &self.destinations, self.language);
        cx.notify();
    }

    fn toggle_ai_noise_suppression(&mut self, cx: &mut Context<Self>) {
        let next = !self.state.ai_noise_suppression;
        self.state.ai_noise_suppression = next;
        self.send_cmd(EngineCommand::SetAiNoiseSuppression(next));
        persist_shell_config(&self.state, &self.destinations, self.language);
        cx.notify();
    }

    fn toggle_noise_gate(&mut self, cx: &mut Context<Self>) {
        let next = !self.state.noise_gate_enabled;
        self.state.set_noise_gate(next, self.state.noise_gate_threshold_db);
        self.send_cmd(EngineCommand::SetNoiseGate {
            enabled: self.state.noise_gate_enabled,
            threshold_db: self.state.noise_gate_threshold_db,
        });
        persist_shell_config(&self.state, &self.destinations, self.language);
        cx.notify();
    }

    fn set_noise_gate_threshold_db(&mut self, threshold_db: f32, cx: &mut Context<Self>) {
        self.state.set_noise_gate(self.state.noise_gate_enabled, threshold_db);
        self.send_cmd(EngineCommand::SetNoiseGate {
            enabled: self.state.noise_gate_enabled,
            threshold_db: self.state.noise_gate_threshold_db,
        });
        persist_shell_config(&self.state, &self.destinations, self.language);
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
            persist_shell_config(&self.state, &self.destinations, self.language);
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
                        persist_shell_config(&shell.state, &shell.destinations, shell.language);
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn open_settings_tab(&mut self, tab: SettingsTab, cx: &mut Context<Self>) {
        self.settings_tab = tab;
        self.show_settings = true;
        self.send_cmd(EngineCommand::RefreshAudioDevices);
        cx.notify();
    }

    fn toggle_settings(&mut self, cx: &mut Context<Self>) {
        self.show_settings = !self.show_settings;
        if !self.show_settings {
            self.capturing_hotkey = None;
            self.hotkey_capture_error = None;
        } else {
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

    fn toggle_recording_pause(&mut self, cx: &mut Context<Self>) {
        if self.state.phase != RecordingPhase::Recording {
            return;
        }
        let next = !self.state.recording_paused;
        self.state.recording_paused = next;
        self.send_cmd(EngineCommand::SetRecordingPaused(next));
        self.play_tone(if next {
            FeedbackTone::RecordingStopped
        } else {
            FeedbackTone::RecordingStarted
        });
        cx.notify();
    }

    fn toggle_streaming(&mut self, cx: &mut Context<Self>) {
        match self.state.stream_phase {
            StreamPhase::Idle => {
                let active_dests: Vec<Destination> = self
                    .destinations
                    .iter()
                    .filter(|d| d.enabled && d.is_configured())
                    .map(DestinationItem::to_config_dest)
                    .collect();
                if active_dests.is_empty() {
                    self.state.last_error = Some(
                        tr(
                            "Activa y configura al menos un destino en Ajustes → Destinos / Stream.",
                            "Enable and configure at least one destination in Settings → Destinations / Stream.",
                        )
                        .to_string(),
                    );
                    self.open_settings_tab(SettingsTab::Stream, cx);
                    return;
                }
                self.state.last_error = None;
                self.send_cmd(EngineCommand::StartStreaming(active_dests));
                cx.notify();
            }
            StreamPhase::Live => {
                self.send_cmd(EngineCommand::StopStreaming);
                cx.notify();
            }
            StreamPhase::Stopping => {}
        }
    }

    fn play_tone(&self, tone: FeedbackTone) {
        if self.state.hotkey_feedback_sound {
            play_feedback_tone(tone);
        }
    }

    fn hotkey_bindings(&self) -> Vec<(HotkeyAction, String)> {
        vec![
            (HotkeyAction::SaveReplay, self.state.hotkeys.save_replay.clone()),
            (
                HotkeyAction::ToggleRecording,
                self.state.hotkeys.toggle_recording.clone(),
            ),
            (
                HotkeyAction::ToggleMicMute,
                self.state.hotkeys.toggle_mic_mute.clone(),
            ),
            (
                HotkeyAction::ToggleStreaming,
                self.state.hotkeys.toggle_streaming.clone(),
            ),
        ]
    }

    fn hotkey_value(&self, action: HotkeyAction) -> &str {
        match action {
            HotkeyAction::SaveReplay => &self.state.hotkeys.save_replay,
            HotkeyAction::ToggleRecording => &self.state.hotkeys.toggle_recording,
            HotkeyAction::ToggleMicMute => &self.state.hotkeys.toggle_mic_mute,
            HotkeyAction::ToggleStreaming => &self.state.hotkeys.toggle_streaming,
        }
    }

    fn set_hotkey_value(&mut self, action: HotkeyAction, value: String, cx: &mut Context<Self>) {
        match action {
            HotkeyAction::SaveReplay => self.state.hotkeys.save_replay = value,
            HotkeyAction::ToggleRecording => self.state.hotkeys.toggle_recording = value,
            HotkeyAction::ToggleMicMute => self.state.hotkeys.toggle_mic_mute = value,
            HotkeyAction::ToggleStreaming => self.state.hotkeys.toggle_streaming = value,
        }
        self.hotkey_capture_error = None;
        self.apply_hotkeys(cx);
    }

    fn apply_hotkeys(&mut self, cx: &mut Context<Self>) {
        let bindings = self.hotkey_bindings();
        if let Some(mgr) = self.hotkey_manager.as_ref() {
            self.hotkey_status = mgr.update_bindings(&bindings);
        }
        persist_shell_config(&self.state, &self.destinations, self.language);
        cx.notify();
    }

    fn reset_default_hotkeys(&mut self, cx: &mut Context<Self>) {
        self.capturing_hotkey = None;
        self.hotkey_capture_error = None;
        self.state.hotkeys = HotkeySettings::default();
        self.apply_hotkeys(cx);
    }

    fn toggle_hotkey_feedback_sound(&mut self, cx: &mut Context<Self>) {
        self.state.hotkey_feedback_sound = !self.state.hotkey_feedback_sound;
        if self.state.hotkey_feedback_sound {
            play_feedback_tone(FeedbackTone::ClipSaved);
        }
        persist_shell_config(&self.state, &self.destinations, self.language);
        cx.notify();
    }

    fn duplicate_hotkey_actions(&self) -> Vec<HotkeyAction> {
        let parsed: Vec<(HotkeyAction, Option<HotkeyCombo>)> = HotkeyAction::ALL
            .into_iter()
            .map(|a| (a, HotkeyCombo::parse(self.hotkey_value(a)).ok().flatten()))
            .collect();
        let mut dups = Vec::new();
        for (i, (act_a, combo_a)) in parsed.iter().enumerate() {
            let Some(ca) = combo_a else { continue };
            for (j, (_, combo_b)) in parsed.iter().enumerate() {
                if i != j && combo_b.is_some_and(|cb| cb == *ca) {
                    dups.push(*act_a);
                    break;
                }
            }
        }
        dups
    }

    fn toggle_replay_buffer(&mut self, cx: &mut Context<Self>) {
        let next = !self.state.replay_buffer_enabled;
        let secs = sanitize_duration_secs(self.state.replay_buffer_secs);
        self.state.replay_buffer_enabled = next;
        self.state.replay_buffer_secs = secs;
        self.send_cmd(EngineCommand::SetReplayBuffer {
            enabled: next,
            secs,
        });
        persist_shell_config(&self.state, &self.destinations, self.language);
        cx.notify();
    }

    fn set_replay_buffer_secs(&mut self, secs: u32, cx: &mut Context<Self>) {
        let secs = sanitize_duration_secs(secs);
        if self.state.replay_buffer_secs == secs {
            return;
        }
        self.state.replay_buffer_secs = secs;
        self.send_cmd(EngineCommand::SetReplayBuffer {
            enabled: self.state.replay_buffer_enabled,
            secs,
        });
        persist_shell_config(&self.state, &self.destinations, self.language);
        cx.notify();
    }

    fn save_replay_clip(&mut self, cx: &mut Context<Self>) {
        if !self.state.replay_buffer_enabled && !self.state.replay_active {
            self.play_tone(FeedbackTone::Error);
            return;
        }
        self.send_cmd(EngineCommand::SaveReplayClip);
        cx.notify();
    }

    fn handle_global_hotkey(&mut self, action: HotkeyAction, cx: &mut Context<Self>) {
        match action {
            HotkeyAction::SaveReplay => {
                self.save_replay_clip(cx);
            }
            HotkeyAction::ToggleRecording => {
                let starting = self.state.phase == RecordingPhase::Idle;
                let stopping = self.state.phase == RecordingPhase::Recording;
                self.toggle_recording(cx);
                if starting {
                    self.play_tone(FeedbackTone::RecordingStarted);
                } else if stopping {
                    self.play_tone(FeedbackTone::RecordingStopped);
                }
            }
            HotkeyAction::ToggleMicMute => {
                let next_enabled = !self.state.mic_enabled;
                self.state.set_mic_enabled(next_enabled);
                self.send_cmd(EngineCommand::SetMicEnabled(next_enabled));
                persist_shell_config(&self.state, &self.destinations, self.language);
                self.play_tone(if next_enabled {
                    FeedbackTone::MicUnmuted
                } else {
                    FeedbackTone::MicMuted
                });
                cx.notify();
            }
            HotkeyAction::ToggleStreaming => {
                let starting = self.state.stream_phase == StreamPhase::Idle;
                let stopping = self.state.stream_phase == StreamPhase::Live;
                self.toggle_streaming(cx);
                if starting {
                    self.play_tone(FeedbackTone::StreamStarted);
                } else if stopping {
                    self.play_tone(FeedbackTone::StreamStopped);
                }
            }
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

/// Etiqueta en mayúsculas de `11px` semibold con tracking sutil (+0.55px) para paridad visual con macOS.
fn tracked_uppercase_label(text: &str, color: Hsla) -> Div {
    let upper = text.to_uppercase();
    h_flex()
        .items_center()
        .gap(px(4.))
        .text_size(px(11.))
        .font_semibold()
        .text_color(color)
        .children(upper.split_whitespace().map(|word| {
            h_flex()
                .items_center()
                .gap(px(0.55))
                .children(word.chars().map(|ch| div().child(ch.to_string())))
        }))
}

/// Contenedor de columna del dock con cabecera tipográfica fina en mayúsculas (1:1 con `src/ui/main_view.rs`).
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
                .pr_1()
                .justify_between()
                .items_center()
                .child(tracked_uppercase_label(
                    tr(title, title_en),
                    theme.muted_foreground,
                ))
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
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ui_scale = (self.state.ui_scale_percent.clamp(85, 135) as f32) / 100.0;
        window.set_rem_size(px(16.0 * ui_scale));
        let theme = cx.theme().clone();
        let is_recording = self.state.phase == RecordingPhase::Recording;
        let is_stopping = self.state.phase == RecordingPhase::Stopping;
        let locked = !self.state.can_change_capture_settings();
        let active_display = self.state.selected_display_label();
        let duration_text = format_duration_hms(self.state.elapsed_secs);
        let size_text = format_megabytes(self.state.bytes_written);
        let fps_text = format!("{:.1} fps", self.state.fps);
        let scene_name = self.scenes.active_scene().name.clone();

        // --- Barra superior (acabado 1:1 con `src/ui/main_view.rs`) ---
        let canvas_segment = |active: bool,
                              id: &'static str,
                              icon: AppIcon,
                              label: &'static str,
                              canvas: CanvasId| {
            let last_shown = active && (self.show_horizontal != self.show_vertical);
            h_flex()
                .id(id)
                .h(px(24.))
                .px_2p5()
                .gap_1p5()
                .items_center()
                .rounded(px(5.))
                .text_xs()
                .font_medium()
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
                .when(!last_shown, |el| el.cursor_pointer())
                .child(icon.icon().small())
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| match canvas {
                    CanvasId::Horizontal => this.toggle_horizontal_canvas(cx),
                    CanvasId::Vertical => this.toggle_vertical_canvas(cx),
                }))
        };

        let top_bar = TitleBar::new()
            .h(px(TOP_HEIGHT))
            .bg(theme.title_bar)
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .w_full()
                    .pl_3()
                    .pr_2()
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                h_flex()
                                    .id("titlebar-brand-about")
                                    .gap_2()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded(px(6.))
                                    .items_center()
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.secondary_hover))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.open_settings_tab(SettingsTab::About, cx);
                                    }))
                                    .child(
                                        img(VANTALIVE_ICON_PATH)
                                            .flex_none()
                                            .size(px(18.))
                                            .rounded(px(4.)),
                                    )
                                    .child(
                                        div()
                                            .font_semibold()
                                            .text_sm()
                                            .text_color(theme.foreground)
                                            .child("VantaLive"),
                                    ),
                            )
                            .child(div().text_xs().text_color(theme.muted_foreground).child("/"))
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(theme.muted_foreground)
                                    .child(scene_name),
                            ),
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
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .child(canvas_segment(
                                        self.show_horizontal,
                                        "canvas-horizontal",
                                        AppIcon::Monitor,
                                        "Horizontal",
                                        CanvasId::Horizontal,
                                    ))
                                    .child(canvas_segment(
                                        self.show_vertical,
                                        "canvas-vertical",
                                        AppIcon::Smartphone,
                                        "Vertical",
                                        CanvasId::Vertical,
                                    )),
                            )
                            .child({
                                let output_active = is_recording
                                    || self.state.is_streaming()
                                    || self.state.replay_active;
                                let live_while_gaming = output_active
                                    && self.state.pause_preview_on_record
                                    && !self.preview_paused_for_gaming;
                                let (btn_bg, btn_border, btn_fg) = if self.preview_paused_for_gaming {
                                    (
                                        palette::accent().opacity(0.18),
                                        palette::accent().opacity(0.45),
                                        theme.foreground,
                                    )
                                } else if live_while_gaming {
                                    (
                                        palette::warn().opacity(0.16),
                                        palette::warn().opacity(0.45),
                                        palette::warn(),
                                    )
                                } else {
                                    (theme.muted, theme.border, theme.muted_foreground)
                                };
                                h_flex()
                                    .id("top-preview-toggle")
                                    .flex_none()
                                    .h(px(24.))
                                    .px_2p5()
                                    .gap_1p5()
                                    .items_center()
                                    .rounded(px(7.))
                                    .bg(btn_bg)
                                    .border_1()
                                    .border_color(btn_border)
                                    .text_xs()
                                    .font_medium()
                                    .text_color(btn_fg)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.secondary_hover).text_color(theme.foreground))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_quick_preview_pause(cx);
                                    }))
                                    .child(
                                        if self.preview_paused_for_gaming {
                                            Icon::new(IconName::EyeOff)
                                        } else {
                                            Icon::new(IconName::Eye)
                                        }
                                        .xsmall(),
                                    )
                                    .child(if self.preview_paused_for_gaming {
                                        tr("Preview pausado", "Preview paused")
                                    } else {
                                        tr("Preview", "Preview")
                                    })
                            })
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

        // --- Preview / Stage (Horizontal 16:9, Vertical 9:16 o ambos lado a lado) ---
        #[derive(Clone)]
        enum CanvasPreviewSource {
            DxgiSurface(WindowsDxgiSurface),
            CpuImage(Arc<RenderImage>),
        }

        let build_canvas_pane = |canvas_id: CanvasId, cx: &mut Context<Self>| -> Div {
            let is_vert = canvas_id == CanvasId::Vertical;
            let preview_src_opt = if is_vert {
                self.preview_surface_v
                    .map(CanvasPreviewSource::DxgiSurface)
                    .or_else(|| self.preview_image_v.clone().map(CanvasPreviewSource::CpuImage))
            } else {
                self.preview_surface_h
                    .map(CanvasPreviewSource::DxgiSurface)
                    .or_else(|| self.preview_image.clone().map(CanvasPreviewSource::CpuImage))
            };
            let bounds_cell = if is_vert {
                self.preview_bounds_v.clone()
            } else {
                self.preview_bounds_h.clone()
            };
            let target_size_atomic = self.engine.as_ref().map(|e| {
                if is_vert {
                    Arc::clone(&e.preview_v_target_size)
                } else {
                    Arc::clone(&e.preview_target_size)
                }
            });
            let (canvas_w, canvas_h) = self.canvas_size_f32(canvas_id);
            let (max_w, max_h) = if is_vert {
                (VERTICAL_PREVIEW_WIDTH, VERTICAL_PREVIEW_HEIGHT)
            } else {
                (PREVIEW_WIDTH, PREVIEW_HEIGHT)
            };
            let selected_overlay = self.selected_source_rect_on(canvas_id);
            let accent = palette::accent();
            let locked_color = palette::warn();
            let canvas_active = self.active_canvas == canvas_id;
            let canvas_label = if is_vert { "Vertical" } else { "Horizontal" };
            let fg_color = theme.foreground;
            let muted_color = theme.muted_foreground;
            let canvas_border = if !is_vert && is_recording {
                palette::live().opacity(0.85)
            } else if canvas_active && self.show_horizontal && self.show_vertical {
                palette::accent().opacity(0.65)
            } else {
                theme.border.opacity(0.7)
            };

            let pane_id = if is_vert {
                "preview-interactive-canvas-v"
            } else {
                "preview-interactive-canvas-h"
            };

            if let Some(preview_src_paint) = preview_src_opt {
                let interactive_canvas = div()
                    .id(pane_id)
                    .relative()
                    .size_full()
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                            this.preview_mouse_down(canvas_id, ev, window, cx);
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                            this.preview_right_click(canvas_id, ev, window, cx);
                        }),
                    )
                    .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, _, cx| {
                        this.preview_mouse_move(canvas_id, ev, cx);
                    }))
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseUpEvent, _, _| this.preview_mouse_up()),
                    )
                    .on_mouse_up_out(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseUpEvent, _, _| this.preview_mouse_up()),
                    )
                    .child(
                        canvas(
                            move |bounds, window, _| {
                                bounds_cell.set(Some(bounds));
                                let canvas_rect = fit_aspect_rect(bounds, canvas_w, canvas_h);
                                if let Some(target_atomic) = target_size_atomic.as_ref() {
                                    let sf = window.scale_factor();
                                    let pw = ((f32::from(canvas_rect.size.width) * sf).round() as u32)
                                        .clamp(180, max_w)
                                        & !1;
                                    let ph = ((f32::from(canvas_rect.size.height) * sf).round() as u32)
                                        .clamp(180, max_h)
                                        & !1;
                                    target_atomic.store(
                                        pack_preview_size(pw.max(2), ph.max(2)),
                                        Ordering::Relaxed,
                                    );
                                }
                                canvas_rect
                            },
                            move |_, canvas_rect, window, cx| {
                                paint_canvas_label(
                                    canvas_label,
                                    canvas_rect,
                                    canvas_active,
                                    fg_color,
                                    muted_color,
                                    window,
                                    cx,
                                );
                                let quad = |x: Pixels, y: Pixels, w: Pixels, h: Pixels| Bounds {
                                    origin: point(x, y),
                                    size: size(w, h),
                                };
                                match &preview_src_paint {
                                    CanvasPreviewSource::DxgiSurface(surface) => {
                                        window.paint_surface(canvas_rect, *surface);
                                    }
                                    CanvasPreviewSource::CpuImage(img) => {
                                        let _ = window.paint_image(
                                            canvas_rect,
                                            canvas_rect,
                                            Corners::default(),
                                            img.clone(),
                                            0,
                                            false,
                                        );
                                    }
                                }
                                let ct = px(1.0);
                                let cl = canvas_rect.origin.x;
                                let cr_top = canvas_rect.origin.y;
                                let cw_px = canvas_rect.size.width;
                                let ch_px = canvas_rect.size.height;
                                for edge in [
                                    quad(cl, cr_top, cw_px, ct),
                                    quad(cl, cr_top + ch_px - ct, cw_px, ct),
                                    quad(cl, cr_top, ct, ch_px),
                                    quad(cl + cw_px - ct, cr_top, ct, ch_px),
                                ] {
                                    window.paint_quad(fill(edge, canvas_border));
                                }
                                let Some((_, is_locked, source_rect)) = selected_overlay else {
                                    return;
                                };
                                let k = f32::from(canvas_rect.size.width) / canvas_w.max(1.0);
                                let left = canvas_rect.origin.x + px(source_rect.left as f32 * k);
                                let top = canvas_rect.origin.y + px(source_rect.top as f32 * k);
                                let bw = px(source_rect.width() as f32 * k);
                                let bh = px(source_rect.height() as f32 * k);
                                let border_t = px(2.0);
                                let sel_color = if is_locked { locked_color } else { accent };
                                for edge in [
                                    quad(left, top, bw, border_t),
                                    quad(left, top + bh - border_t, bw, border_t),
                                    quad(left, top, border_t, bh),
                                    quad(left + bw - border_t, top, border_t, bh),
                                ] {
                                    window.paint_quad(fill(edge, sel_color));
                                }
                                if is_locked {
                                    return;
                                }
                                let hs = px(HANDLE_SIZE);
                                let inset = px(1.5);
                                for (handle, (cx_px, cy_px)) in handle_points(source_rect) {
                                    let (hw, hh) = if handle.is_corner() {
                                        (hs, hs)
                                    } else if matches!(handle, ResizeHandle::Top | ResizeHandle::Bottom) {
                                        (hs * 1.6, hs * 0.7)
                                    } else {
                                        (hs * 0.7, hs * 1.6)
                                    };
                                    let hx = canvas_rect.origin.x + px(cx_px * k);
                                    let hy = canvas_rect.origin.y + px(cy_px * k);
                                    let outer = quad(hx - hw / 2., hy - hh / 2., hw, hh);
                                    let inner = quad(
                                        hx - hw / 2. + inset,
                                        hy - hh / 2. + inset,
                                        hw - inset * 2.,
                                        hh - inset * 2.,
                                    );
                                    window.paint_quad(fill(outer, gpui_kit::white()));
                                    window.paint_quad(fill(inner, accent));
                                }
                            },
                        )
                        .absolute()
                        .inset_0()
                        .size_full(),
                    );

                div()
                    .relative()
                    .size_full()
                    .bg(palette::stage())
                    .child(interactive_canvas)
                    .when(self.preview_paused_for_gaming, |el| {
                        el.child(
                            div()
                                .absolute()
                                .inset_0()
                                .bg(rgba(0x0B0C10B8))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    v_flex()
                                        .px_4()
                                        .py_3()
                                        .gap_1()
                                        .items_center()
                                        .rounded(theme.radius_lg)
                                        .bg(rgba(0x14171FE6))
                                        .border_1()
                                        .border_color(palette::accent().opacity(0.45))
                                        .child(
                                            h_flex()
                                                .gap_2()
                                                .items_center()
                                                .child(
                                                    AppIcon::Pause
                                                        .icon()
                                                        .small()
                                                        .text_color(palette::accent()),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(13.5))
                                                        .font_semibold()
                                                        .text_color(theme.foreground)
                                                        .child(tr(
                                                            "Preview pausado para máximo rendimiento en juego",
                                                            "Preview paused for maximum in-game performance",
                                                        )),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child({
                                                    let codec = if self.state.video.hevc {
                                                        "HEVC HW"
                                                    } else {
                                                        "H.264 HW"
                                                    };
                                                    trf!(
                                                        "Captura activa 100% en VRAM (DXGI → D3D11 → {codec})",
                                                        "Capture active 100% in VRAM (DXGI → D3D11 → {codec})"
                                                    )
                                                }),
                                        )
                                        .child(
                                            div()
                                                .pt_1p5()
                                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                    cx.stop_propagation();
                                                })
                                                .child(
                                                    Button::new("resume-preview-overlay")
                                                        .small()
                                                        .outline()
                                                        .icon(IconName::Eye)
                                                        .label(tr("Mostrar preview", "Show preview"))
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.toggle_quick_preview_pause(cx);
                                                        })),
                                                ),
                                        ),
                                ),
                        )
                    })
            } else {
                v_flex()
                    .relative()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .bg(palette::stage())
                    .child(
                        if is_vert {
                            AppIcon::Smartphone.icon()
                        } else {
                            AppIcon::Monitor.icon()
                        }
                        .size(px(28.))
                        .text_color(theme.muted_foreground),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .text_color(theme.foreground)
                            .child(if is_vert {
                                "Vertical · 9:16".to_string()
                            } else {
                                format!("Horizontal · {active_display}")
                            }),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(tr(
                                "Componiendo primer frame GPU...",
                                "Compositing first GPU frame...",
                            )),
                    )
            }
        };

        let preview_content = if self.show_horizontal && self.show_vertical {
            h_flex()
                .size_full()
                .gap_4()
                .bg(palette::stage())
                .child(div().flex_1().h_full().min_w_0().child(build_canvas_pane(CanvasId::Horizontal, cx)))
                .child(div().w(px(340.)).h_full().flex_none().child(build_canvas_pane(CanvasId::Vertical, cx)))
        } else if self.show_vertical {
            div()
                .size_full()
                .bg(palette::stage())
                .child(build_canvas_pane(CanvasId::Vertical, cx))
        } else {
            div()
                .size_full()
                .bg(palette::stage())
                .child(build_canvas_pane(CanvasId::Horizontal, cx))
        };

        let settings_modal = self.show_settings.then(|| {
            let active_tab = self.settings_tab;
            let video = self.state.video;
            let native_w = (self.state.active_desktop_size.0.clamp(640, 3840) & !1).max(640);
            let native_h = (self.state.active_desktop_size.1.clamp(360, 2160) & !1).max(360);
            let output_dir_for_open = self.state.output_dir.clone();
            let encoding_summary = self.state.encoding_summary();

            let settings_group = |title: &'static str, content: Div| {
                v_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_semibold()
                            .text_color(theme.muted_foreground)
                            .child(title.to_uppercase()),
                    )
                    .child(
                        v_flex()
                            .p_3()
                            .gap_3()
                            .rounded(theme.radius_lg)
                            .bg(theme.muted)
                            .border_1()
                            .border_color(theme.border)
                            .child(content),
                    )
            };

            let tab_body: Div = match active_tab {
                SettingsTab::Video => {
                    let res_rows = VIDEO_RESOLUTIONS
                        .iter()
                        .enumerate()
                        .map(|(i, &(w, h, label))| {
                            let selected =
                                !video.use_native_resolution && video.width == w && video.height == h;
                            h_flex()
                                .id(SharedString::from(format!("settings-res-{i}")))
                                .w_full()
                                .px_3()
                                .py_2()
                                .justify_between()
                                .items_center()
                                .rounded(theme.radius)
                                .border_1()
                                .border_color(if selected {
                                    palette::accent()
                                } else {
                                    theme.border
                                })
                                .bg(if selected {
                                    palette::row_selected()
                                } else {
                                    palette::panel()
                                })
                                .when(!locked && !selected, |el| {
                                    el.cursor_pointer().hover(|s| s.bg(palette::row_hover()))
                                })
                                .when(locked, |el| el.opacity(0.6))
                                .child(
                                    div()
                                        .text_size(px(13.5))
                                        .font_medium()
                                        .font_features(tabular_figures())
                                        .text_color(if selected {
                                            theme.foreground
                                        } else {
                                            theme.muted_foreground
                                        })
                                        .child(label),
                                )
                                .when(selected, |el| {
                                    el.child(
                                        Icon::new(IconName::Check)
                                            .small()
                                            .text_color(palette::accent()),
                                    )
                                })
                                .when(!locked, |el| {
                                    el.on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_video_resolution(w, h, false, cx);
                                    }))
                                })
                        });

                    let native_selected = video.use_native_resolution;
                    let native_row = h_flex()
                        .id("settings-res-native")
                        .w_full()
                        .px_3()
                        .py_2()
                        .justify_between()
                        .items_center()
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(if native_selected {
                            palette::accent()
                        } else {
                            theme.border
                        })
                        .bg(if native_selected {
                            palette::row_selected()
                        } else {
                            palette::panel()
                        })
                        .when(!locked && !native_selected, |el| {
                            el.cursor_pointer().hover(|s| s.bg(palette::row_hover()))
                        })
                        .when(locked, |el| el.opacity(0.6))
                        .child(
                            div()
                                .text_size(px(13.5))
                                .font_medium()
                                .font_features(tabular_figures())
                                .text_color(if native_selected {
                                    theme.foreground
                                } else {
                                    theme.muted_foreground
                                })
                                .child(format!(
                                    "{} ({native_w}×{native_h})",
                                    tr("Resolución nativa del monitor", "Native display resolution")
                                )),
                        )
                        .when(native_selected, |el| {
                            el.child(
                                Icon::new(IconName::Check)
                                    .small()
                                    .text_color(palette::accent()),
                            )
                        })
                        .when(!locked, |el| {
                            el.on_click(cx.listener(move |this, _, _, cx| {
                                this.set_video_resolution(native_w, native_h, true, cx);
                            }))
                        });

                    let fps_pills = VIDEO_FPS_OPTIONS.iter().map(|&fps| {
                        let selected = video.fps == fps;
                        div()
                            .id(SharedString::from(format!("settings-fps-{fps}")))
                            .flex_1()
                            .h(px(34.))
                            .rounded(theme.radius)
                            .border_1()
                            .border_color(if selected {
                                palette::accent()
                            } else {
                                theme.border
                            })
                            .bg(if selected {
                                palette::row_selected()
                            } else {
                                palette::panel()
                            })
                            .when(!locked && !selected, |el| {
                                el.cursor_pointer().hover(|s| s.bg(palette::row_hover()))
                            })
                            .when(locked, |el| el.opacity(0.6))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(13.5))
                            .font_semibold()
                            .font_features(tabular_figures())
                            .text_color(if selected {
                                theme.foreground
                            } else {
                                theme.muted_foreground
                            })
                            .child(format!("{fps} fps"))
                            .when(!locked, |el| {
                                el.on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_video_fps(fps, cx);
                                }))
                            })
                    });

                    v_flex()
                        .gap_4()
                        .when(locked, |el| {
                            el.child(
                                h_flex()
                                    .px_3()
                                    .py_2()
                                    .gap_2()
                                    .items_center()
                                    .rounded(theme.radius)
                                    .bg(palette::warn().opacity(0.12))
                                    .border_1()
                                    .border_color(palette::warn().opacity(0.35))
                                    .text_xs()
                                    .text_color(palette::warn())
                                    .child(Icon::new(IconName::TriangleAlert).small())
                                    .child(tr(
                                        "Detén la grabación para cambiar la resolución o los FPS.",
                                        "Stop recording to change resolution or FPS.",
                                    )),
                            )
                        })
                        .child(settings_group(
                            tr("Resolución del lienzo", "Canvas resolution"),
                            v_flex().gap_1p5().children(res_rows).child(native_row),
                        ))
                        .child(settings_group(
                            tr("Fotogramas por segundo (FPS)", "Frames per second (FPS)"),
                            h_flex().gap_2().children(fps_pills),
                        ))
                }
                SettingsTab::Stream => {
                    let is_streaming_now = self.state.stream_phase != StreamPhase::Idle;
                    let selected_ix = self
                        .selected_stream_dest
                        .min(self.destinations.len().saturating_sub(1));

                    // Barra compacta horizontal de plataformas (sin tener que hacer scroll por 6 tarjetas).
                    let platform_tabs = self.destinations.iter().enumerate().map(|(ix, dest)| {
                        let is_selected = ix == selected_ix;
                        let ready = dest.enabled && dest.is_configured();
                        let short_name = if dest.platform == Platform::Custom {
                            "Custom"
                        } else {
                            dest.name
                        };
                        h_flex()
                            .id(SharedString::from(format!("stream-tab-{ix}")))
                            .px_2p5()
                            .py_1p5()
                            .gap_1p5()
                            .items_center()
                            .rounded(theme.radius)
                            .border_1()
                            .border_color(if is_selected {
                                theme.foreground.opacity(0.28)
                            } else {
                                theme.border
                            })
                            .bg(if is_selected {
                                theme.muted
                            } else {
                                palette::panel()
                            })
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.muted))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.selected_stream_dest = ix;
                                cx.notify();
                            }))
                            .child(img(dest.logo_path).flex_none().size(px(15.)))
                            .child(
                                div()
                                    .text_xs()
                                    .font_medium()
                                    .text_color(if is_selected {
                                        theme.foreground
                                    } else {
                                        theme.muted_foreground
                                    })
                                    .child(short_name),
                            )
                            .when(ready, |el| {
                                el.child(
                                    div()
                                        .w(px(6.))
                                        .h(px(6.))
                                        .rounded_full()
                                        .bg(palette::ok()),
                                )
                            })
                    });

                    // Una sola tarjeta limpia para el destino seleccionado.
                    let active_card = self.destinations.get(selected_ix).map(|dest| {
                        let dest_id = dest.id;
                        let enabled = dest.enabled;
                        let configured = dest.is_configured();
                        let bw_test = dest.bandwidth_test;
                        let is_twitch = dest.platform == Platform::Twitch;
                        let is_youtube = dest.platform == Platform::YouTube;
                        let live = self
                            .state
                            .dest_statuses
                            .iter()
                            .find(|s| s.dest_id == dest.dest_id);
                        let (badge_text, badge_color) = if let Some(st) = live {
                            match &st.state {
                                DestState::Connecting => {
                                    (tr("Conectando...", "Connecting...").to_string(), palette::warn())
                                }
                                DestState::Live => (
                                    format!("{} · {} kbps", tr("En vivo", "Live"), st.kbps),
                                    palette::live(),
                                ),
                                DestState::Reconnecting { attempt, .. } => (
                                    format!("{} #{attempt}", tr("Reconectando", "Reconnecting")),
                                    palette::warn(),
                                ),
                                DestState::Failed(_) => {
                                    (tr("Error", "Failed").to_string(), palette::live())
                                }
                                DestState::Stopped => {
                                    (tr("Detenido", "Stopped").to_string(), theme.muted_foreground)
                                }
                            }
                        } else if configured {
                            (tr("Listo", "Ready").to_string(), palette::ok())
                        } else {
                            (
                                tr("Falta clave", "Key missing").to_string(),
                                theme.muted_foreground,
                            )
                        };

                        let server_input = self.dest_server_inputs.get(dest_id).cloned();
                        let key_input = self.dest_key_inputs.get(dest_id).cloned();

                        v_flex()
                            .p_4()
                            .gap_3()
                            .rounded(theme.radius_lg)
                            .bg(palette::panel())
                            .border_1()
                            .border_color(theme.border)
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        h_flex()
                                            .gap_2p5()
                                            .items_center()
                                            .child(img(dest.logo_path).flex_none().size(px(20.)))
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_semibold()
                                                    .text_color(theme.foreground)
                                                    .child(if dest.platform == Platform::Custom {
                                                        tr("RTMP personalizado", "Custom RTMP")
                                                    } else {
                                                        dest.name
                                                    }),
                                            )
                                            .when(dest.vertical, |el| {
                                                el.child(
                                                    div()
                                                        .px_1p5()
                                                        .py(px(1.))
                                                        .rounded(px(4.))
                                                        .bg(palette::accent().opacity(0.18))
                                                        .text_color(palette::accent())
                                                        .text_size(px(10.5))
                                                        .font_semibold()
                                                        .child("Vertical"),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .px_1p5()
                                                    .py(px(1.))
                                                    .rounded(px(4.))
                                                    .bg(badge_color.opacity(0.16))
                                                    .text_color(badge_color)
                                                    .text_size(px(10.5))
                                                    .font_semibold()
                                                    .font_features(tabular_figures())
                                                    .child(badge_text),
                                            ),
                                    )
                                    .child(
                                        Switch::new(SharedString::from(format!(
                                            "settings-dest-switch-{selected_ix}"
                                        )))
                                        .small()
                                        .checked(enabled)
                                        .on_change(cx.listener(move |this, on: &bool, _, cx| {
                                            this.toggle_destination(dest_id, *on, cx);
                                        })),
                                    ),
                            )
                            .when_some(key_input, |el, inp| {
                                el.child(
                                    v_flex()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_medium()
                                                .text_color(theme.muted_foreground)
                                                .child(tr("Clave de emisión (Stream Key)", "Stream key")),
                                        )
                                        .child(
                                            Input::new(&inp)
                                                .small()
                                                .mask_toggle()
                                                .disabled(is_streaming_now),
                                        ),
                                )
                            })
                            .when_some(server_input, |el, inp| {
                                el.child(
                                    v_flex()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_medium()
                                                .text_color(theme.muted_foreground)
                                                .child(tr("Servidor RTMP / RTMPS", "RTMP / RTMPS server")),
                                        )
                                        .child(Input::new(&inp).small().disabled(is_streaming_now)),
                                )
                            })
                            .when(is_twitch, |el| {
                                el.child(
                                    h_flex()
                                        .pt_1()
                                        .justify_between()
                                        .items_center()
                                        .gap_3()
                                        .child(
                                            v_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .gap_0p5()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_medium()
                                                        .text_color(theme.foreground)
                                                        .child(tr(
                                                            "Modo prueba de ancho de banda (sin salir en vivo)",
                                                            "Bandwidth test mode (without going live)",
                                                        )),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(11.5))
                                                        .text_color(theme.muted_foreground)
                                                        .child(tr(
                                                            "Prueba tu bitrate real en inspector.twitch.tv sin notificar a nadie.",
                                                            "Test real bitrate on inspector.twitch.tv without notifying followers.",
                                                        )),
                                                ),
                                        )
                                        .child(
                                            Switch::new("twitch-bandwidth-test")
                                                .small()
                                                .checked(bw_test)
                                                .disabled(is_streaming_now)
                                                .on_change(cx.listener(|this, on: &bool, _, cx| {
                                                    if let Some(d) = this
                                                        .destinations
                                                        .iter_mut()
                                                        .find(|d| d.platform == Platform::Twitch)
                                                    {
                                                        d.bandwidth_test = *on;
                                                        persist_shell_config(
                                                            &this.state,
                                                            &this.destinations,
                                                            this.language,
                                                        );
                                                        cx.notify();
                                                    }
                                                })),
                                        ),
                                )
                            })
                            .when(is_youtube, |el| {
                                el.child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(theme.muted_foreground)
                                        .child(tr(
                                            "Tip: para probar sin salir público, pon tu emisión como Privada u Oculta en YouTube Studio.",
                                            "Tip: to test privately, set your broadcast visibility to Private or Unlisted in YouTube Studio.",
                                        )),
                                )
                            })
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(theme.muted_foreground)
                                    .child(dest.platform.hint()),
                            )
                    });

                    let active_cfg_dests: Vec<Destination> = self
                        .destinations
                        .iter()
                        .map(DestinationItem::to_config_dest)
                        .collect();
                    let requested_stream_kbps = self
                        .state
                        .stream_bitrate_kbps
                        .unwrap_or(self.state.video.video_bitrate_kbps);
                    let effective_kbps =
                        effective_stream_bitrate_kbps(requested_stream_kbps, &active_cfg_dests);
                    let platform_cap = stream_bitrate_cap_kbps(&active_cfg_dests);
                    let capped_by_platform = platform_cap.is_some_and(|c| requested_stream_kbps > c);
                    let stream_uses_hevc = self.state.video.hevc
                        && active_cfg_dests
                            .iter()
                            .filter(|d| d.enabled && d.is_configured())
                            .all(|d| d.platform.supports_hevc());
                    let stream_codec_label = if stream_uses_hevc { "HEVC" } else { "H.264" };
                    let effective_line = if capped_by_platform {
                        format!(
                            "{}: {} kbps · {} ({})",
                            tr("Salida real", "Effective output"),
                            effective_kbps,
                            stream_codec_label,
                            tr(
                                "tope automático para mantener el directo estable",
                                "auto-capped to keep stream stable",
                            )
                        )
                    } else if self.state.stream_bitrate_kbps.is_some() {
                        format!(
                            "{}: {} kbps · {} ({})",
                            tr("Salida real", "Effective output"),
                            effective_kbps,
                            stream_codec_label,
                            tr(
                                "independiente de tu grabación",
                                "independent from recording",
                            )
                        )
                    } else {
                        format!(
                            "{}: {} kbps · {} ({})",
                            tr("Salida real", "Effective output"),
                            effective_kbps,
                            stream_codec_label,
                            tr("automático según grabación y destinos", "auto from recording & destinations")
                        )
                    };

                    let separate_enc = self.state.separate_stream_encoder;
                    let can_change_enc = self.state.can_change_capture_settings();
                    let bitrate_pills = STREAM_BITRATE_PRESETS.iter().enumerate().map(|(ix, &(val, label))| {
                        let active = self.state.stream_bitrate_kbps == val;
                        div()
                            .id(SharedString::from(format!("stream-bitrate-pill-{ix}")))
                            .px_2p5()
                            .py_1()
                            .rounded(theme.radius)
                            .border_1()
                            .border_color(if active {
                                palette::accent()
                            } else {
                                theme.border
                            })
                            .bg(if active {
                                palette::accent().opacity(0.18)
                            } else {
                                palette::panel()
                            })
                            .text_xs()
                            .font_medium()
                            .font_features(tabular_figures())
                            .text_color(if active {
                                theme.foreground
                            } else {
                                theme.muted_foreground
                            })
                            .when(!is_streaming_now, |el| {
                                el.cursor_pointer()
                                    .hover(|s| s.bg(theme.muted))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_stream_bitrate(val, cx);
                                    }))
                            })
                            .when(is_streaming_now, |el| el.opacity(0.5))
                            .child(label)
                    });

                    v_flex()
                        .gap_3p5()
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap_1p5()
                                .children(platform_tabs),
                        )
                        .children(active_card)
                        .child(
                            v_flex()
                                .p_4()
                                .gap_3()
                                .rounded(theme.radius_lg)
                                .bg(palette::panel())
                                .border_1()
                                .border_color(theme.border)
                                .child(
                                    v_flex()
                                        .gap_1p5()
                                        .child(
                                            h_flex()
                                                .justify_between()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_semibold()
                                                        .text_color(theme.foreground)
                                                        .child(tr(
                                                            "Bitrate de Stream (kbps)",
                                                            "Stream bitrate (kbps)",
                                                        )),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(11.))
                                                        .text_color(theme.muted_foreground)
                                                        .font_features(tabular_figures())
                                                        .child(format!(
                                                            "{}: {} kbps",
                                                            tr("Grabación", "Recording"),
                                                            self.state.video.video_bitrate_kbps
                                                        )),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .flex_wrap()
                                                .gap_1p5()
                                                .children(bitrate_pills),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.5))
                                                .text_color(if capped_by_platform {
                                                    palette::warn()
                                                } else {
                                                    theme.muted_foreground
                                                })
                                                .child(effective_line),
                                        ),
                                )
                                .child(div().h(px(1.)).bg(theme.border))
                                .child(
                                    v_flex()
                                        .gap_1p5()
                                        .child(
                                            h_flex()
                                                .justify_between()
                                                .items_center()
                                                .gap_3()
                                                .child(
                                                    h_flex()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .gap_2()
                                                        .items_center()
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .font_semibold()
                                                                .text_color(theme.foreground)
                                                                .child(tr(
                                                                    "Encoder separado al grabar + streamear",
                                                                    "Separate encoder when recording + streaming",
                                                                )),
                                                        )
                                                        .child(
                                                            div()
                                                                .px_1p5()
                                                                .py(px(1.))
                                                                .rounded(px(4.))
                                                                .bg(if separate_enc {
                                                                    palette::warn().opacity(0.16)
                                                                } else {
                                                                    palette::ok().opacity(0.16)
                                                                })
                                                                .text_color(if separate_enc {
                                                                    palette::warn()
                                                                } else {
                                                                    palette::ok()
                                                                })
                                                                .text_size(px(10.5))
                                                                .font_semibold()
                                                                .child(if separate_enc {
                                                                    tr("2 encoders · ~1–3% GPU", "2 encoders · ~1–3% GPU")
                                                                } else {
                                                                    tr("1 encoder · 0% FPS", "1 encoder · 0% FPS")
                                                                }),
                                                        ),
                                                )
                                                .child(
                                                    Switch::new("stream-separate-encoder")
                                                        .small()
                                                        .checked(separate_enc)
                                                        .disabled(!can_change_enc)
                                                        .on_change(cx.listener(|this, on: &bool, _, cx| {
                                                            this.set_separate_stream_encoder(*on, cx);
                                                        })),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.5))
                                                .text_color(theme.muted_foreground)
                                                .child(if separate_enc {
                                                    tr(
                                                        "Activo: al grabar y streamear a la vez, tu MP4 se guarda con tu calidad/códec de Grabación (ej. HEVC) mientras el directo sale aparte en H.264 al bitrate de Stream.",
                                                        "Enabled: when recording and streaming together, your MP4 uses your Recording quality/codec (e.g. HEVC) while the live stream runs separately in H.264 at Stream bitrate.",
                                                    )
                                                } else {
                                                    tr(
                                                        "Recomendado: un solo encode en tu GPU alimenta YouTube, Twitch y el MP4 a la vez (~0% pérdida de FPS). Si solo grabas usa Grabación; si solo streameas usa Stream; si haces ambos comparten 1 encoder.",
                                                        "Recommended: one GPU encode feeds YouTube, Twitch, and MP4 at once (~0% FPS loss). Recording alone uses Recording settings; streaming alone uses Stream settings; both together share 1 encoder.",
                                                    )
                                                }),
                                        ),
                                ),
                        )
                }
                SettingsTab::Recording => {
                    let is_simple = self.settings_mode == SettingsMode::Simple;
                    let pause_on_rec = self.state.pause_preview_on_record;

                    let mode_pill = |id: &'static str,
                                     label: &'static str,
                                     mode: SettingsMode,
                                     active: bool| {
                        div()
                            .id(id)
                            .flex_1()
                            .h(px(32.))
                            .rounded(theme.radius)
                            .border_1()
                            .border_color(if active {
                                palette::accent()
                            } else {
                                gpui_kit::transparent_black()
                            })
                            .bg(if active {
                                palette::row_selected()
                            } else {
                                gpui_kit::transparent_black()
                            })
                            .cursor_pointer()
                            .when(!active, |el| el.hover(|s| s.bg(palette::row_hover())))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(13.))
                            .font_semibold()
                            .text_color(if active {
                                theme.foreground
                            } else {
                                theme.muted_foreground
                            })
                            .child(label)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.settings_mode = mode;
                                cx.notify();
                            }))
                    };

                    let mode_switcher = h_flex()
                        .w_full()
                        .p(px(3.))
                        .gap_1()
                        .rounded(theme.radius_lg)
                        .bg(theme.muted)
                        .border_1()
                        .border_color(theme.border)
                        .child(mode_pill(
                            "settings-mode-simple",
                            tr("Simple (Presets)", "Simple (Presets)"),
                            SettingsMode::Simple,
                            is_simple,
                        ))
                        .child(mode_pill(
                            "settings-mode-advanced",
                            tr("Avanzado", "Advanced"),
                            SettingsMode::Advanced,
                            !is_simple,
                        ));

                    let make_replay_buffer_card = || {
                        let replay_on = self.state.replay_buffer_enabled;
                        let replay_secs = sanitize_duration_secs(self.state.replay_buffer_secs);
                        let est_mb = estimated_ram_mb(
                            replay_secs,
                            video.video_bitrate_kbps,
                            video.audio_bitrate_kbps,
                        );
                        let save_key = self.state.hotkeys.save_replay.trim();
                        let save_hint = if save_key.is_empty() {
                            tr(
                                "0 escrituras a disco hasta que guardes el clip en «clips/».",
                                "0 disk writes until you save a clip to 'clips/'.",
                            )
                            .to_string()
                        } else if i18n::is_english() {
                            format!(
                                "0 disk writes until you press {save_key} — clips save to 'clips/'."
                            )
                        } else {
                            format!(
                                "0 escrituras a disco hasta pulsar {save_key} — los clips se guardan en «clips/»."
                            )
                        };

                        let dur_pills = REPLAY_BUFFER_DURATIONS.into_iter().map(|secs| {
                            let selected = replay_secs == secs;
                            div()
                                .id(SharedString::from(format!("replay-dur-{secs}")))
                                .flex_1()
                                .h(px(32.))
                                .rounded(theme.radius)
                                .border_1()
                                .border_color(if selected {
                                    palette::accent()
                                } else {
                                    theme.border
                                })
                                .bg(if selected {
                                    palette::row_selected()
                                } else {
                                    palette::panel()
                                })
                                .cursor_pointer()
                                .when(!selected, |el| el.hover(|s| s.bg(palette::row_hover())))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(13.))
                                .font_semibold()
                                .font_features(tabular_figures())
                                .text_color(if selected {
                                    theme.foreground
                                } else {
                                    theme.muted_foreground
                                })
                                .child(format!("{secs} s"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_replay_buffer_secs(secs, cx);
                                }))
                        });

                        settings_group(
                            tr(
                                "Replay Buffer (Clips rápidos)",
                                "Replay Buffer (Instant Clips)",
                            ),
                            v_flex()
                                .gap_2p5()
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .gap_3()
                                        .child(
                                            v_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .gap_0p5()
                                                .child(
                                                    div()
                                                        .text_size(px(13.5))
                                                        .font_medium()
                                                        .text_color(theme.foreground)
                                                        .child(tr(
                                                            "Mantener los últimos segundos en RAM",
                                                            "Keep the last seconds in RAM",
                                                        )),
                                                )
                                                .child(
                                                    div()
                                                        .min_w_0()
                                                        .text_xs()
                                                        .text_color(theme.muted_foreground)
                                                        .child(save_hint),
                                                ),
                                        )
                                        .child(
                                            Switch::new("toggle-replay-buffer")
                                                .checked(replay_on)
                                                .on_change(cx.listener(|this, _, _, cx| {
                                                    this.toggle_replay_buffer(cx);
                                                })),
                                        ),
                                )
                                .child(h_flex().gap_2().children(dur_pills))
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(tr(
                                                    "Comparte el mismo encoder hardware (0% pérdida extra de FPS).",
                                                    "Shares the same hardware encoder (0% extra FPS loss).",
                                                )),
                                        )
                                        .child(
                                            div()
                                                .flex_none()
                                                .px_2()
                                                .py_0p5()
                                                .rounded(theme.radius)
                                                .bg(palette::panel())
                                                .border_1()
                                                .border_color(theme.border)
                                                .text_xs()
                                                .font_semibold()
                                                .font_features(tabular_figures())
                                                .text_color(theme.foreground)
                                                .child(format!("~{est_mb} MB RAM")),
                                        ),
                                ),
                        )
                    };

                    let gaming_mode_card = settings_group(
                        tr("Modo Gaming (Valorant / competitivo)", "Gaming Mode (Valorant / competitive)"),
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_3()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_size(px(13.5))
                                            .font_medium()
                                            .text_color(theme.foreground)
                                            .child(tr(
                                                "Modo Gaming (pausar preview al minimizar o grabar)",
                                                "Gaming Mode (pause preview when minimized or recording)",
                                            )),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(tr(
                                                "Suspende la copia GPU→CPU del preview para mantener el 100% del vídeo en VRAM (0% pérdida de FPS).",
                                                "Suspends GPU→CPU preview readback to keep 100% of video in VRAM (0% FPS loss).",
                                            )),
                                    ),
                            )
                            .child(
                                Switch::new("toggle-gaming-pause-preview")
                                    .checked(pause_on_rec)
                                    .on_change(cx.listener(|this, _, _, cx| {
                                        this.toggle_pause_preview_on_record(cx);
                                    })),
                            ),
                    );

                    let codec_card = settings_group(
                        tr("Códec de vídeo (GPU)", "Video codec (GPU)"),
                        v_flex()
                            .gap_2()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        div()
                                            .id("settings-codec-h264")
                                            .flex_1()
                                            .h(px(34.))
                                            .rounded(theme.radius)
                                            .border_1()
                                            .border_color(if !video.hevc {
                                                palette::accent()
                                            } else {
                                                theme.border
                                            })
                                            .bg(if !video.hevc {
                                                palette::row_selected()
                                            } else {
                                                palette::panel()
                                            })
                                            .when(!locked && video.hevc, |el| {
                                                el.cursor_pointer()
                                                    .hover(|s| s.bg(palette::row_hover()))
                                            })
                                            .when(locked, |el| el.opacity(0.6))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_size(px(13.5))
                                            .font_semibold()
                                            .text_color(if !video.hevc {
                                                theme.foreground
                                            } else {
                                                theme.muted_foreground
                                            })
                                            .child("H.264")
                                            .when(!locked, |el| {
                                                el.on_click(cx.listener(|this, _, _, cx| {
                                                    this.set_video_hevc(false, cx);
                                                }))
                                            }),
                                    )
                                    .child(
                                        div()
                                            .id("settings-codec-hevc")
                                            .flex_1()
                                            .h(px(34.))
                                            .rounded(theme.radius)
                                            .border_1()
                                            .border_color(if video.hevc {
                                                palette::accent()
                                            } else {
                                                theme.border
                                            })
                                            .bg(if video.hevc {
                                                palette::row_selected()
                                            } else {
                                                palette::panel()
                                            })
                                            .when(!locked && !video.hevc, |el| {
                                                el.cursor_pointer()
                                                    .hover(|s| s.bg(palette::row_hover()))
                                            })
                                            .when(locked, |el| el.opacity(0.6))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .gap_1p5()
                                            .text_size(px(13.5))
                                            .font_semibold()
                                            .text_color(if video.hevc {
                                                theme.foreground
                                            } else {
                                                theme.muted_foreground
                                            })
                                            .child("HEVC (H.265)")
                                            .when(!locked, |el| {
                                                el.on_click(cx.listener(|this, _, _, cx| {
                                                    this.set_video_hevc(true, cx);
                                                }))
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(tr(
                                        "Recomendado: HEVC (H.265) ahorra ~40–50% de espacio en disco con la misma calidad (fallback automático a H.264 si tu GPU no lo soporta).",
                                        "Recommended: HEVC (H.265) saves ~40–50% disk space at the same quality (automatic fallback to H.264 if unsupported).",
                                    )),
                            ),
                    );

                    let multitrack_card = settings_group(
                        tr("Audio multipista en MP4", "Multi-track MP4 audio"),
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_3()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_size(px(13.5))
                                            .font_medium()
                                            .text_color(theme.foreground)
                                            .child(tr(
                                                "Pistas de audio separadas (Mezcla + Juego + Micrófono)",
                                                "Separate audio tracks (Mix + Game + Microphone)",
                                            )),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(tr(
                                                "Graba 3 pistas AAC independientes en el MP4 para editar voz y juego por separado.",
                                                "Records 3 independent AAC tracks in the MP4 to edit voice and game audio separately.",
                                            )),
                                    ),
                            )
                            .child(
                                Switch::new("toggle-multitrack-audio")
                                    .checked(self.state.multitrack_audio)
                                    .disabled(locked)
                                    .on_change(cx.listener(|this, _, _, cx| {
                                        this.toggle_multitrack_audio(cx);
                                    })),
                            ),
                    );

                    let make_vertical_record_card = || {
                        settings_group(
                            tr("Grabación Vertical (9:16)", "Vertical Recording (9:16)"),
                            h_flex()
                                .justify_between()
                                .items_center()
                                .gap_3()
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_0p5()
                                        .child(
                                            div()
                                                .text_size(px(13.5))
                                                .font_medium()
                                                .text_color(theme.foreground)
                                                .child(tr(
                                                    "Grabar también MP4 Vertical (1080×1920)",
                                                    "Also record Vertical MP4 (1080×1920)",
                                                )),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(tr(
                                                    "Guarda un segundo clip 9:16 en «vertical/» si el lienzo Vertical está activo (listo para TikTok, Reels y Shorts).",
                                                    "Saves a second 9:16 clip in 'vertical/' when the Vertical canvas is active (for TikTok, Reels & Shorts).",
                                                )),
                                        ),
                                )
                                .child(
                                    Switch::new("toggle-record-vertical")
                                        .checked(self.state.record_vertical)
                                        .disabled(locked)
                                        .on_change(cx.listener(|this, _, _, cx| {
                                            this.toggle_record_vertical(cx);
                                        })),
                                ),
                        )
                    };

                    let output_dir_card = settings_group(
                        tr("Carpeta de salida", "Output folder"),
                        v_flex()
                            .gap_2()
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
                                            .bg(palette::panel())
                                            .border_1()
                                            .border_color(theme.border)
                                            .text_size(px(13.))
                                            .text_color(theme.foreground)
                                            .truncate()
                                            .child(self.state.output_dir.clone()),
                                    )
                                    .child(
                                        Button::new("settings-browse-dir")
                                            .outline()
                                            .small()
                                            .disabled(locked)
                                            .label(tr("Elegir...", "Browse..."))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.browse_output_dir(window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("settings-open-dir")
                                            .ghost()
                                            .small()
                                            .icon(IconName::FolderOpen)
                                            .tooltip(tr("Abrir carpeta", "Open folder"))
                                            .on_click(move |_, _, _| {
                                                open_folder_in_explorer(&output_dir_for_open);
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .font_features(tabular_figures())
                                    .child(format!(
                                        "{}: {}",
                                        tr("Espacio libre en disco", "Free disk space"),
                                        format_free_gb(self.state.free_space_bytes)
                                    )),
                            ),
                    );

                    if is_simple {
                        let preset_cards = SimpleOutputPreset::ALL.into_iter().map(|preset| {
                            let selected = preset.matches(video, pause_on_rec);
                            h_flex()
                                .id(SharedString::from(format!("simple-preset-{preset:?}")))
                                .w_full()
                                .px_3()
                                .py_2p5()
                                .gap_3()
                                .justify_between()
                                .items_center()
                                .rounded(theme.radius)
                                .border_1()
                                .border_color(if selected {
                                    palette::accent()
                                } else {
                                    theme.border
                                })
                                .bg(if selected {
                                    palette::row_selected()
                                } else {
                                    palette::panel()
                                })
                                .when(!locked && !selected, |el| {
                                    el.cursor_pointer().hover(|s| s.bg(palette::row_hover()))
                                })
                                .when(locked, |el| el.opacity(0.6))
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_0p5()
                                        .child(
                                            h_flex()
                                                .gap_2()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .text_size(px(13.5))
                                                        .font_semibold()
                                                        .text_color(theme.foreground)
                                                        .child(preset.title()),
                                                )
                                                .when_some(preset.badge(), |el, badge_txt| {
                                                    el.child(
                                                        div()
                                                            .px_1p5()
                                                            .py(px(1.))
                                                            .rounded(px(4.))
                                                            .bg(palette::ok().opacity(0.16))
                                                            .text_size(px(10.5))
                                                            .font_semibold()
                                                            .text_color(palette::ok())
                                                            .child(badge_txt),
                                                    )
                                                }),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_features(tabular_figures())
                                                .text_color(theme.muted_foreground)
                                                .child(preset.subtitle()),
                                        ),
                                )
                                .when(selected, |el| {
                                    el.child(
                                        Icon::new(IconName::Check)
                                            .small()
                                            .text_color(palette::accent()),
                                    )
                                })
                                .when(!locked, |el| {
                                    el.on_click(cx.listener(move |this, _, window, cx| {
                                        this.apply_simple_preset(preset, window, cx);
                                    }))
                                })
                        });

                        v_flex()
                            .gap_4()
                            .child(mode_switcher)
                            .when(locked, |el| {
                                el.child(
                                    h_flex()
                                        .px_3()
                                        .py_2()
                                        .gap_2()
                                        .items_center()
                                        .rounded(theme.radius)
                                        .bg(palette::warn().opacity(0.12))
                                        .border_1()
                                        .border_color(palette::warn().opacity(0.35))
                                        .text_xs()
                                        .text_color(palette::warn())
                                        .child(Icon::new(IconName::TriangleAlert).small())
                                        .child(tr(
                                            "Detén la grabación para cambiar el preset de salida.",
                                            "Stop recording to change the output preset.",
                                        )),
                                )
                            })
                            .child(settings_group(
                                tr("Presets rápidos (1 clic)", "Quick presets (1 click)"),
                                v_flex().gap_2().children(preset_cards),
                            ))
                            .child(codec_card)
                            .child(make_replay_buffer_card())
                            .child(multitrack_card)
                            .child(make_vertical_record_card())
                            .child(gaming_mode_card)
                            .child(output_dir_card)
                    } else {
                        let adv_res_pills = VIDEO_RESOLUTIONS.iter().enumerate().map(|(i, &(w, h, _))| {
                            let selected = !video.use_native_resolution && video.width == w && video.height == h;
                            let short_label = match h {
                                720 => "720p",
                                1080 => "1080p",
                                1440 => "1440p",
                                2160 => "4K",
                                _ => "Custom",
                            };
                            div()
                                .id(SharedString::from(format!("adv-res-{i}")))
                                .flex_1()
                                .h(px(34.))
                                .rounded(theme.radius)
                                .border_1()
                                .border_color(if selected {
                                    palette::accent()
                                } else {
                                    theme.border
                                })
                                .bg(if selected {
                                    palette::row_selected()
                                } else {
                                    palette::panel()
                                })
                                .when(!locked && !selected, |el| {
                                    el.cursor_pointer().hover(|s| s.bg(palette::row_hover()))
                                })
                                .when(locked, |el| el.opacity(0.6))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(13.5))
                                .font_semibold()
                                .font_features(tabular_figures())
                                .text_color(if selected {
                                    theme.foreground
                                } else {
                                    theme.muted_foreground
                                })
                                .child(short_label)
                                .when(!locked, |el| {
                                    el.on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_video_resolution(w, h, false, cx);
                                    }))
                                })
                        });

                        let adv_fps_pills = VIDEO_FPS_OPTIONS.iter().map(|&fps| {
                            let selected = video.fps == fps;
                            div()
                                .id(SharedString::from(format!("adv-fps-{fps}")))
                                .flex_1()
                                .h(px(34.))
                                .rounded(theme.radius)
                                .border_1()
                                .border_color(if selected {
                                    palette::accent()
                                } else {
                                    theme.border
                                })
                                .bg(if selected {
                                    palette::row_selected()
                                } else {
                                    palette::panel()
                                })
                                .when(!locked && !selected, |el| {
                                    el.cursor_pointer().hover(|s| s.bg(palette::row_hover()))
                                })
                                .when(locked, |el| el.opacity(0.6))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(13.5))
                                .font_semibold()
                                .font_features(tabular_figures())
                                .text_color(if selected {
                                    theme.foreground
                                } else {
                                    theme.muted_foreground
                                })
                                .child(format!("{fps} fps"))
                                .when(!locked, |el| {
                                    el.on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_video_fps(fps, cx);
                                    }))
                                })
                        });

                        let bitrate_presets = BITRATE_PRESETS.iter().map(|&(kbps, label)| {
                            let selected = video.video_bitrate_kbps == kbps;
                            div()
                                .id(SharedString::from(format!("settings-br-{kbps}")))
                                .px_2p5()
                                .h(px(28.))
                                .rounded(theme.radius)
                                .border_1()
                                .border_color(if selected {
                                    palette::accent()
                                } else {
                                    theme.border
                                })
                                .bg(if selected {
                                    palette::row_selected()
                                } else {
                                    palette::panel()
                                })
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
                                .text_color(if selected {
                                    theme.foreground
                                } else {
                                    theme.muted_foreground
                                })
                                .child(label)
                                .when(!locked, |el| {
                                    el.on_click(cx.listener(move |this, _, window, cx| {
                                        this.apply_bitrate_preset(kbps, window, cx);
                                    }))
                                })
                        });

                        let aac_pills = AUDIO_BITRATE_OPTIONS.iter().map(|&kbps| {
                            let selected = video.audio_bitrate_kbps == kbps;
                            div()
                                .id(SharedString::from(format!("settings-aac-{kbps}")))
                                .flex_1()
                                .h(px(34.))
                                .rounded(theme.radius)
                                .border_1()
                                .border_color(if selected {
                                    palette::accent()
                                } else {
                                    theme.border
                                })
                                .bg(if selected {
                                    palette::row_selected()
                                } else {
                                    palette::panel()
                                })
                                .when(!locked && !selected, |el| {
                                    el.cursor_pointer().hover(|s| s.bg(palette::row_hover()))
                                })
                                .when(locked, |el| el.opacity(0.6))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(13.5))
                                .font_semibold()
                                .font_features(tabular_figures())
                                .text_color(if selected {
                                    theme.foreground
                                } else {
                                    theme.muted_foreground
                                })
                                .child(format!("{kbps} kbps"))
                                .when(!locked, |el| {
                                    el.on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_audio_bitrate_kbps(kbps, cx);
                                    }))
                                })
                        });

                        let adv_sys_rows = std::iter::once((
                            "adv-sys-default".to_string(),
                            None,
                            tr("Predeterminado del sistema", "System default").to_string(),
                            self.state.selected_system_device_id.is_none(),
                        ))
                        .chain(self.state.system_devices.iter().enumerate().map(|(i, dev)| {
                            let selected = self.state.selected_system_device_id.as_deref()
                                == Some(dev.id.as_str());
                            (format!("adv-sys-{i}"), Some(dev.id.clone()), dev.name.clone(), selected)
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
                                .border_color(if selected {
                                    palette::accent()
                                } else {
                                    theme.border
                                })
                                .bg(if selected {
                                    palette::row_selected()
                                } else {
                                    palette::panel()
                                })
                                .cursor_pointer()
                                .when(!selected, |el| el.hover(|s| s.bg(palette::row_hover())))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_xs()
                                        .text_color(if selected {
                                            theme.foreground
                                        } else {
                                            theme.muted_foreground
                                        })
                                        .child(label),
                                )
                                .when(selected, |el| {
                                    el.child(
                                        Icon::new(IconName::Check)
                                            .xsmall()
                                            .text_color(palette::accent()),
                                    )
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.select_system_device(dev_id.clone(), cx);
                                }))
                        });

                        let adv_mic_rows = std::iter::once((
                            "adv-mic-default".to_string(),
                            None,
                            tr("Predeterminado del sistema", "System default").to_string(),
                            self.state.selected_mic_device_id.is_none(),
                        ))
                        .chain(self.state.mic_devices.iter().enumerate().map(|(i, dev)| {
                            let selected = self.state.selected_mic_device_id.as_deref()
                                == Some(dev.id.as_str());
                            (format!("adv-mic-{i}"), Some(dev.id.clone()), dev.name.clone(), selected)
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
                                .border_color(if selected {
                                    palette::accent()
                                } else {
                                    theme.border
                                })
                                .bg(if selected {
                                    palette::row_selected()
                                } else {
                                    palette::panel()
                                })
                                .cursor_pointer()
                                .when(!selected, |el| el.hover(|s| s.bg(palette::row_hover())))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_xs()
                                        .text_color(if selected {
                                            theme.foreground
                                        } else {
                                            theme.muted_foreground
                                        })
                                        .child(label),
                                )
                                .when(selected, |el| {
                                    el.child(
                                        Icon::new(IconName::Check)
                                            .xsmall()
                                            .text_color(palette::accent()),
                                    )
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.select_mic_device(dev_id.clone(), cx);
                                }))
                        });

                        v_flex()
                            .gap_4()
                            .child(mode_switcher)
                            .child(settings_group(
                                tr("Resolución y FPS", "Resolution & FPS"),
                                v_flex()
                                    .gap_2p5()
                                    .child(h_flex().gap_2().children(adv_res_pills))
                                    .child(h_flex().gap_2().children(adv_fps_pills)),
                            ))
                            .child(codec_card)
                            .child(settings_group(
                                if video.hevc {
                                    tr("Bitrate de vídeo (HEVC HW)", "Video bitrate (HEVC HW)")
                                } else {
                                    tr("Bitrate de vídeo (H.264 HW)", "Video bitrate (H.264 HW)")
                                },
                                v_flex()
                                    .gap_2p5()
                                    .child(
                                        h_flex()
                                            .justify_between()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_size(px(13.))
                                                    .text_color(theme.muted_foreground)
                                                    .child(tr(
                                                        "Rango: 2,000 – 50,000 kbps",
                                                        "Range: 2,000 – 50,000 kbps",
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .px_2p5()
                                                    .py_0p5()
                                                    .rounded(theme.radius)
                                                    .bg(palette::accent().opacity(0.18))
                                                    .text_size(px(13.5))
                                                    .font_semibold()
                                                    .font_features(tabular_figures())
                                                    .text_color(palette::accent())
                                                    .child(format!("{} kbps", video.video_bitrate_kbps)),
                                            ),
                                    )
                                    .child(Slider::new(&self.bitrate_slider).disabled(locked))
                                    .child(
                                        h_flex()
                                            .flex_wrap()
                                            .gap_1p5()
                                            .children(bitrate_presets),
                                    ),
                            ))
                            .child(settings_group(
                                tr("Bitrate de audio (AAC-LC)", "Audio bitrate (AAC-LC)"),
                                h_flex().gap_2().children(aac_pills),
                            ))
                            .child(make_replay_buffer_card())
                            .child(multitrack_card)
                            .child(make_vertical_record_card())
                            .child(gaming_mode_card)
                            .child(output_dir_card)
                            .child(settings_group(
                                tr("Dispositivos WASAPI y VoiceChain", "WASAPI devices & VoiceChain"),
                                v_flex()
                                    .gap_2p5()
                                    .child(
                                        h_flex()
                                            .justify_between()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_semibold()
                                                    .text_color(theme.muted_foreground)
                                                    .child(tr("Audio del sistema", "System audio")),
                                            )
                                            .child(
                                                Button::new("adv-refresh-audio")
                                                    .outline()
                                                    .xsmall()
                                                    .icon(AppIcon::RotateCcw.icon())
                                                    .label(tr("Actualizar", "Refresh"))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.refresh_audio_devices(cx);
                                                    })),
                                            ),
                                    )
                                    .child(v_flex().gap_1().children(adv_sys_rows))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .text_color(theme.muted_foreground)
                                            .child(tr("Micrófono", "Microphone")),
                                    )
                                    .child(v_flex().gap_1().children(adv_mic_rows))
                                    .child(div().h(px(1.)).bg(theme.border))
                                    .child(
                                        h_flex()
                                            .justify_between()
                                            .items_center()
                                            .gap_3()
                                            .child(
                                                v_flex()
                                                    .flex_1()
                                                    .gap_0p5()
                                                    .child(
                                                        div()
                                                            .text_size(px(13.))
                                                            .font_medium()
                                                            .text_color(theme.foreground)
                                                            .child(tr(
                                                                "VoiceChain (filtro de voz)",
                                                                "VoiceChain (voice filter)",
                                                            )),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(theme.muted_foreground)
                                                            .child(tr(
                                                                "Paso alto 80 Hz + compresor + puerta de ruido.",
                                                                "80 Hz high-pass + compressor + noise gate.",
                                                            )),
                                                    ),
                                            )
                                            .child(
                                                Switch::new("adv-toggle-voice-proc")
                                                    .checked(self.state.voice_processing)
                                                    .on_change(cx.listener(|this, _, _, cx| {
                                                        this.toggle_voice_processing(cx);
                                                    })),
                                            ),
                                    ),
                            ))
                    }
                }
                SettingsTab::Audio => {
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
                        let selected =
                            self.state.selected_system_device_id.as_deref() == Some(dev.id.as_str());
                        (format!("sys-dev-{i}"), Some(dev.id.clone()), label, selected)
                    }))
                    .map(|(id, dev_id, label, selected)| {
                        h_flex()
                            .id(SharedString::from(id))
                            .w_full()
                            .px_3()
                            .py_2()
                            .gap_2()
                            .justify_between()
                            .items_center()
                            .rounded(theme.radius)
                            .border_1()
                            .border_color(if selected {
                                palette::accent()
                            } else {
                                theme.border
                            })
                            .bg(if selected {
                                palette::row_selected()
                            } else {
                                palette::panel()
                            })
                            .cursor_pointer()
                            .when(!selected, |el| el.hover(|s| s.bg(palette::row_hover())))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(13.))
                                    .text_color(if selected {
                                        theme.foreground
                                    } else {
                                        theme.muted_foreground
                                    })
                                    .child(label),
                            )
                            .when(selected, |el| {
                                el.child(
                                    Icon::new(IconName::Check)
                                        .small()
                                        .text_color(palette::accent()),
                                )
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
                        let selected =
                            self.state.selected_mic_device_id.as_deref() == Some(dev.id.as_str());
                        (format!("mic-dev-{i}"), Some(dev.id.clone()), label, selected)
                    }))
                    .map(|(id, dev_id, label, selected)| {
                        h_flex()
                            .id(SharedString::from(id))
                            .w_full()
                            .px_3()
                            .py_2()
                            .gap_2()
                            .justify_between()
                            .items_center()
                            .rounded(theme.radius)
                            .border_1()
                            .border_color(if selected {
                                palette::accent()
                            } else {
                                theme.border
                            })
                            .bg(if selected {
                                palette::row_selected()
                            } else {
                                palette::panel()
                            })
                            .cursor_pointer()
                            .when(!selected, |el| el.hover(|s| s.bg(palette::row_hover())))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(13.))
                                    .text_color(if selected {
                                        theme.foreground
                                    } else {
                                        theme.muted_foreground
                                    })
                                    .child(label),
                            )
                            .when(selected, |el| {
                                el.child(
                                    Icon::new(IconName::Check)
                                        .small()
                                        .text_color(palette::accent()),
                                )
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.select_mic_device(dev_id.clone(), cx);
                            }))
                    });

                    v_flex()
                        .gap_4()
                        .child(
                            h_flex().justify_end().child(
                                Button::new("settings-refresh-audio")
                                    .outline()
                                    .small()
                                    .icon(AppIcon::RotateCcw.icon())
                                    .label(tr("Actualizar dispositivos", "Refresh devices"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.refresh_audio_devices(cx);
                                    })),
                            ),
                        )
                        .child(settings_group(
                            tr("Audio del sistema (WASAPI loopback)", "System audio (WASAPI loopback)"),
                            v_flex().gap_1p5().children(sys_device_rows),
                        ))
                        .child(settings_group(
                            tr("Micrófono", "Microphone"),
                            v_flex().gap_1p5().children(mic_device_rows),
                        ))
                        .child(settings_group(
                            tr("Procesado de voz (VoiceChain)", "Voice processing (VoiceChain)"),
                            v_flex()
                                .gap_3()
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .gap_3()
                                        .child(
                                            v_flex()
                                                .flex_1()
                                                .gap_0p5()
                                                .child(
                                                    div()
                                                        .text_size(px(13.5))
                                                        .font_medium()
                                                        .text_color(theme.foreground)
                                                        .child(tr(
                                                            "Activar filtro de voz en micrófono",
                                                            "Enable microphone voice filter",
                                                        )),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.muted_foreground)
                                                        .child(tr(
                                                            "Filtro paso alto (80 Hz) + compresor suave + limitador anti-clipping.",
                                                            "High-pass filter (80 Hz) + soft compressor + anti-clipping limiter.",
                                                        )),
                                                ),
                                        )
                                        .child(
                                            Switch::new("toggle-voice-proc")
                                                .checked(self.state.voice_processing)
                                                .on_change(cx.listener(|this, _, _, cx| {
                                                    this.toggle_voice_processing(cx);
                                                })),
                                        ),
                                )
                                .child(div().h(px(1.)).bg(theme.border))
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .gap_3()
                                        .child(
                                            v_flex()
                                                .flex_1()
                                                .gap_0p5()
                                                .child(
                                                    div()
                                                        .text_size(px(13.5))
                                                        .font_medium()
                                                        .text_color(theme.foreground)
                                                        .child(tr(
                                                            "Supresión de ruido IA (RNNoise)",
                                                            "AI Noise Suppression (RNNoise)",
                                                        )),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.muted_foreground)
                                                        .child(tr(
                                                            "Red neuronal en tiempo real a 48 kHz (~1% CPU, 0% GPU). Elimina ventiladores, estática y teclado incluso mientras hablas.",
                                                            "Real-time 48 kHz neural denoiser (~1% CPU, 0% GPU). Removes fans, static, and keyboard even while speaking.",
                                                        )),
                                                ),
                                        )
                                        .child(
                                            Switch::new("toggle-ai-noise-suppression")
                                                .checked(self.state.ai_noise_suppression)
                                                .disabled(!self.state.voice_processing)
                                                .on_change(cx.listener(|this, _, _, cx| {
                                                    this.toggle_ai_noise_suppression(cx);
                                                })),
                                        ),
                                )
                                .child(div().h(px(1.)).bg(theme.border))
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .gap_3()
                                        .child(
                                            v_flex()
                                                .flex_1()
                                                .gap_0p5()
                                                .child(
                                                    div()
                                                        .text_size(px(13.5))
                                                        .font_medium()
                                                        .text_color(theme.foreground)
                                                        .child(tr(
                                                            "Puerta de ruido (Noise Gate)",
                                                            "Noise Gate",
                                                        )),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.muted_foreground)
                                                        .child(tr(
                                                            "Atenúa ventiladores y ruido de fondo por debajo del umbral (~0% CPU).",
                                                            "Attenuates fans and background noise below threshold (~0% CPU).",
                                                        )),
                                                ),
                                        )
                                        .child(
                                            Switch::new("toggle-noise-gate")
                                                .checked(self.state.noise_gate_enabled)
                                                .disabled(!self.state.voice_processing)
                                                .on_change(cx.listener(|this, _, _, cx| {
                                                    this.toggle_noise_gate(cx);
                                                })),
                                        ),
                                )
                                .child(
                                    v_flex()
                                        .gap_1p5()
                                        .when(
                                            !self.state.voice_processing
                                                || !self.state.noise_gate_enabled,
                                            |el| el.opacity(0.5),
                                        )
                                        .child(
                                            h_flex()
                                                .justify_between()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.muted_foreground)
                                                        .child(tr(
                                                            "Umbral del Noise Gate (−70 a −10 dB)",
                                                            "Noise Gate threshold (−70 to −10 dB)",
                                                        )),
                                                )
                                                .child(
                                                    div()
                                                        .px_2()
                                                        .py_0p5()
                                                        .rounded(theme.radius)
                                                        .bg(palette::accent().opacity(0.16))
                                                        .text_xs()
                                                        .font_semibold()
                                                        .font_features(tabular_figures())
                                                        .text_color(palette::accent())
                                                        .child(format!(
                                                            "{:.0} dB",
                                                            self.state.noise_gate_threshold_db
                                                        )),
                                                ),
                                        )
                                        .child(
                                            Slider::new(&self.noise_gate_slider).disabled(
                                                !self.state.voice_processing
                                                    || !self.state.noise_gate_enabled,
                                            ),
                                        ),
                                ),
                        ))
                }
                SettingsTab::Hotkeys => {
                    let duplicates = self.duplicate_hotkey_actions();
                    let capturing = self.capturing_hotkey;
                    let sound_on = self.state.hotkey_feedback_sound;

                    let action_meta = |action: HotkeyAction| -> (&'static str, &'static str) {
                        match action {
                            HotkeyAction::SaveReplay => (
                                tr("Guardar clip (Replay Buffer)", "Save clip (Replay Buffer)"),
                                tr(
                                    "Vuelca los últimos segundos en RAM a «clips/» sin salir del juego.",
                                    "Dumps the last seconds in RAM to 'clips/' without leaving your game.",
                                ),
                            ),
                            HotkeyAction::ToggleRecording => (
                                tr("Iniciar / detener grabación", "Start / stop recording"),
                                tr(
                                    "Alterna la grabación MP4 local en cualquier momento.",
                                    "Toggles local MP4 recording at any time.",
                                ),
                            ),
                            HotkeyAction::ToggleMicMute => (
                                tr("Silenciar / activar micrófono", "Mute / unmute microphone"),
                                tr(
                                    "Silencia o reactiva el micrófono globalmente.",
                                    "Mutes or unmutes your microphone globally.",
                                ),
                            ),
                            HotkeyAction::ToggleStreaming => (
                                tr("Iniciar / detener transmisión", "Start / stop streaming"),
                                tr(
                                    "Alterna la emisión en directo a los destinos activos.",
                                    "Toggles live streaming to enabled destinations.",
                                ),
                            ),
                        }
                    };

                    let hotkey_rows = HotkeyAction::ALL.into_iter().map(|action| {
                        let (title, desc) = action_meta(action);
                        let current_val = self.hotkey_value(action).trim().to_string();
                        let is_capturing = capturing == Some(action);
                        let is_dup = duplicates.contains(&action);
                        let has_os_err = self
                            .hotkey_status
                            .failed
                            .iter()
                            .any(|(a, _)| *a == action);
                        let btn_label = if is_capturing {
                            tr(
                                "Pulsa una combinación… · Esc para cancelar",
                                "Press a key combo… · Esc to cancel",
                            )
                            .to_string()
                        } else if current_val.is_empty() {
                            tr("Sin asignar", "Unassigned").to_string()
                        } else {
                            current_val.clone()
                        };

                        h_flex()
                            .w_full()
                            .px_3()
                            .py_2p5()
                            .gap_3()
                            .justify_between()
                            .items_center()
                            .rounded(theme.radius)
                            .bg(palette::panel())
                            .border_1()
                            .border_color(if is_capturing {
                                palette::accent()
                            } else if is_dup || has_os_err {
                                palette::warn().opacity(0.65)
                            } else {
                                theme.border
                            })
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_size(px(13.5))
                                            .font_medium()
                                            .text_color(theme.foreground)
                                            .child(title),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(desc),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .flex_none()
                                    .gap_1p5()
                                    .items_center()
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "hotkey-bind-{action:?}"
                                        )))
                                        .small()
                                        .when(is_capturing, |b| b.primary())
                                        .when(!is_capturing, |b| b.outline())
                                        .label(btn_label)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.hotkey_capture_error = None;
                                            if this.capturing_hotkey == Some(action) {
                                                this.capturing_hotkey = None;
                                            } else {
                                                this.capturing_hotkey = Some(action);
                                                this.focus_handle.focus(window, cx);
                                            }
                                            cx.notify();
                                        })),
                                    )
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "hotkey-clear-{action:?}"
                                        )))
                                        .small()
                                        .ghost()
                                        .disabled(current_val.is_empty() && !is_capturing)
                                        .label("×")
                                        .tooltip(tr("Borrar atajo", "Clear hotkey"))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.capturing_hotkey = None;
                                            this.set_hotkey_value(action, String::new(), cx);
                                        })),
                                    ),
                            )
                    });

                    let os_failures: Vec<String> = self
                        .hotkey_status
                        .failed
                        .iter()
                        .map(|(act, msg)| format!("{}: {msg}", action_meta(*act).0))
                        .collect();

                    v_flex()
                        .gap_4()
                        .when(!duplicates.is_empty(), |el| {
                            el.child(
                                h_flex()
                                    .px_3()
                                    .py_2()
                                    .gap_2()
                                    .items_center()
                                    .rounded(theme.radius)
                                    .bg(palette::warn().opacity(0.14))
                                    .border_1()
                                    .border_color(palette::warn().opacity(0.45))
                                    .text_xs()
                                    .text_color(palette::warn())
                                    .child(Icon::new(IconName::TriangleAlert).small())
                                    .child(
                                        div().flex_1().min_w_0().child(tr(
                                            "Hay dos acciones con la misma combinación de teclas. Cambia una para evitar conflictos.",
                                            "Two actions share the same key combination. Change one to avoid conflicts.",
                                        )),
                                    ),
                            )
                        })
                        .when(!os_failures.is_empty(), |el| {
                            el.child(
                                h_flex()
                                    .px_3()
                                    .py_2()
                                    .gap_2()
                                    .items_center()
                                    .rounded(theme.radius)
                                    .bg(palette::live().opacity(0.12))
                                    .border_1()
                                    .border_color(palette::live().opacity(0.4))
                                    .text_xs()
                                    .text_color(palette::live())
                                    .child(Icon::new(IconName::TriangleAlert).small())
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .child(format!(
                                                "{}: {}",
                                                tr(
                                                    "Windows no pudo registrar",
                                                    "Windows could not register",
                                                ),
                                                os_failures.join(" · ")
                                            )),
                                    ),
                            )
                        })
                        .when_some(self.hotkey_capture_error.clone(), |el, err| {
                            el.child(
                                h_flex()
                                    .px_3()
                                    .py_2()
                                    .gap_2()
                                    .items_center()
                                    .rounded(theme.radius)
                                    .bg(palette::warn().opacity(0.12))
                                    .border_1()
                                    .border_color(palette::warn().opacity(0.35))
                                    .text_xs()
                                    .text_color(palette::warn())
                                    .child(Icon::new(IconName::TriangleAlert).small())
                                    .child(div().flex_1().min_w_0().child(err)),
                            )
                        })
                        .child(settings_group(
                            tr("Atajos globales (Windows)", "Global hotkeys (Windows)"),
                            v_flex()
                                .gap_2()
                                .children(hotkey_rows)
                                .child(
                                    h_flex()
                                        .pt_1()
                                        .justify_between()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(tr(
                                                    "Haz clic en un atajo y pulsa la nueva combinación (ej. Alt+F10, Ctrl+Shift+M).",
                                                    "Click a shortcut and press a new key combo (e.g. Alt+F10, Ctrl+Shift+M).",
                                                )),
                                        )
                                        .child(
                                            Button::new("hotkeys-reset-defaults")
                                                .small()
                                                .outline()
                                                .label(tr(
                                                    "Restablecer predeterminados",
                                                    "Reset defaults",
                                                ))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.reset_default_hotkeys(cx);
                                                })),
                                        ),
                                ),
                        ))
                        .child(settings_group(
                            tr("Confirmación sonora", "Audio feedback"),
                            h_flex()
                                .justify_between()
                                .items_center()
                                .gap_3()
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_0p5()
                                        .child(
                                            div()
                                                .text_size(px(13.5))
                                                .font_medium()
                                                .text_color(theme.foreground)
                                                .child(tr(
                                                    "Sonido de confirmación",
                                                    "Confirmation sound",
                                                )),
                                        )
                                        .child(
                                            div()
                                                .min_w_0()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(tr(
                                                    "Emite tonos cortos y sutiles al guardar un clip, iniciar/detener grabación o silenciar el micro sin salir del juego.",
                                                    "Plays short subtle tones when saving a clip, starting/stopping recording, or muting mic without Alt+Tab.",
                                                )),
                                        ),
                                )
                                .child(
                                    Switch::new("toggle-hotkey-feedback-sound")
                                        .checked(sound_on)
                                        .on_change(cx.listener(|this, _, _, cx| {
                                            this.toggle_hotkey_feedback_sound(cx);
                                        })),
                                ),
                        ))
                }
                SettingsTab::General => {
                    let is_en = i18n::is_english();
                    let lang_btn = |id: &'static str, label: &'static str, lang: Language, active: bool| {
                        div()
                            .id(id)
                            .flex_1()
                            .h(px(36.))
                            .rounded(theme.radius)
                            .border_1()
                            .border_color(if active {
                                palette::accent()
                            } else {
                                theme.border
                            })
                            .bg(if active {
                                palette::row_selected()
                            } else {
                                palette::panel()
                            })
                            .cursor_pointer()
                            .when(!active, |el| el.hover(|s| s.bg(palette::row_hover())))
                            .flex()
                            .items_center()
                            .justify_center()
                            .gap_2()
                            .text_size(px(13.5))
                            .font_semibold()
                            .text_color(if active {
                                theme.foreground
                            } else {
                                theme.muted_foreground
                            })
                            .child(label)
                            .when(active, |el| {
                                el.child(
                                    Icon::new(IconName::Check)
                                        .small()
                                        .text_color(palette::accent()),
                                )
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_language(lang, cx);
                            }))
                    };

                    let cur_settings_size = self.state.settings_size.min(2);
                    let cur_ui_scale = self.state.ui_scale_percent.clamp(85, 135);
                    let scale_btn = |id: &'static str, label: &'static str, pct: u16, active: bool| {
                        div()
                            .id(id)
                            .flex_1()
                            .min_w_0()
                            .h(px(34.))
                            .px_2p5()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(theme.radius)
                            .border_1()
                            .border_color(if active {
                                palette::accent()
                            } else {
                                theme.border
                            })
                            .bg(if active {
                                palette::accent().opacity(0.16)
                            } else {
                                theme.secondary
                            })
                            .text_size(px(13.))
                            .font_medium()
                            .text_color(if active {
                                theme.foreground
                            } else {
                                theme.muted_foreground
                            })
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.secondary_hover))
                            .child(label)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.state.ui_scale_percent = pct;
                                persist_shell_config(&this.state, &this.destinations, this.language);
                                cx.notify();
                            }))
                    };
                    let size_btn = |id: &'static str, label: &'static str, sz: u8, active: bool| {
                        div()
                            .id(id)
                            .flex_1()
                            .h(px(34.))
                            .rounded(theme.radius)
                            .border_1()
                            .border_color(if active {
                                palette::accent()
                            } else {
                                theme.border
                            })
                            .bg(if active {
                                palette::row_selected()
                            } else {
                                palette::panel()
                            })
                            .cursor_pointer()
                            .when(!active, |el| el.hover(|s| s.bg(palette::row_hover())))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(13.))
                            .font_semibold()
                            .text_color(if active {
                                theme.foreground
                            } else {
                                theme.muted_foreground
                            })
                            .child(label)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.state.settings_size = sz;
                                persist_shell_config(&this.state, &this.destinations, this.language);
                                cx.notify();
                            }))
                    };

                    v_flex()
                        .gap_4()
                        .child(settings_group(
                            tr("Idioma de la interfaz", "Interface language"),
                            h_flex()
                                .gap_2()
                                .child(lang_btn("settings-lang-es", "Español", Language::Spanish, !is_en))
                                .child(lang_btn("settings-lang-en", "English", Language::English, is_en)),
                        ))
                        .child(settings_group(
                            tr("Tamaño de ventana de Ajustes", "Settings window size"),
                            h_flex()
                                .gap_2()
                                .child(size_btn("settings-sz-0", tr("Compacto", "Compact"), 0, cur_settings_size == 0))
                                .child(size_btn("settings-sz-1", tr("Normal", "Normal"), 1, cur_settings_size == 1))
                                .child(size_btn("settings-sz-2", tr("Grande", "Large"), 2, cur_settings_size == 2)),
                        ))
                        .child(settings_group(
                            tr("Tamaño de texto e interfaz", "Interface & text size"),
                            h_flex()
                                .gap_2()
                                .child(scale_btn("ui-scale-92", tr("Compacto (92%)", "Compact (92%)"), 92, cur_ui_scale <= 95))
                                .child(scale_btn("ui-scale-100", tr("Normal (100%)", "Normal (100%)"), 100, (96..=106).contains(&cur_ui_scale)))
                                .child(scale_btn("ui-scale-112", tr("Grande (112%)", "Large (112%)"), 112, (107..=118).contains(&cur_ui_scale)))
                                .child(scale_btn("ui-scale-125", "XL (125%)", 125, cur_ui_scale >= 119)),
                        ))
                        .child(settings_group(
                            tr("Encuadre del lienzo", "Canvas framing"),
                            v_flex()
                                .gap_2p5()
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .text_color(theme.muted_foreground)
                                        .child(tr(
                                            "Devuelve la posición, escala y recorte de las fuentes desbloqueadas a su encuadre original. Tip: mantén Alt y arrastra cualquier borde o esquina para recortar una fuente.",
                                            "Resets position, scale, and crop of unlocked sources back to their default framing. Tip: hold Alt while dragging any edge or corner to crop a source.",
                                        )),
                                )
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .child(
                                            Button::new("settings-reset-selected")
                                                .outline()
                                                .small()
                                                .disabled(self.scenes.selected_source_id.is_none())
                                                .icon(AppIcon::RotateCcw.icon())
                                                .label(tr("Restablecer fuente seleccionada", "Reset selected source"))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.reset_selected_source_layout(cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("settings-reset-all")
                                                .outline()
                                                .small()
                                                .icon(AppIcon::RotateCcw.icon())
                                                .label(tr("Restablecer toda la escena", "Reset entire scene"))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.reset_all_scene_layouts(cx);
                                                })),
                                        ),
                                ),
                        ))
                        .child(settings_group(
                            tr("Bandeja del sistema y acceso directo", "System Tray & Desktop Shortcut"),
                            v_flex()
                                .gap_2p5()
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .gap_3()
                                        .child(
                                            v_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .gap_0p5()
                                                .child(
                                                    div()
                                                        .text_size(px(13.5))
                                                        .font_medium()
                                                        .text_color(theme.foreground)
                                                        .child(tr(
                                                            "Ocultar a la bandeja al pulsar × (en vez de cerrar)",
                                                            "Minimize to system tray on × (instead of quitting)",
                                                        )),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.muted_foreground)
                                                        .child(tr(
                                                            "Deja VantaLive corriendo en segundo plano junto al reloj (Replay Buffer y atajos activos). Para cerrar del todo: clic derecho en el icono → Salir.",
                                                            "Keeps VantaLive running in the background near the clock (Replay Buffer & hotkeys active). To quit completely: right-click tray icon → Quit.",
                                                        )),
                                                ),
                                        )
                                        .child(
                                            Switch::new("toggle-minimize-to-tray")
                                                .checked(self.state.minimize_to_tray)
                                                .on_change(cx.listener(|this, on: &bool, _, cx| {
                                                    this.state.minimize_to_tray = *on;
                                                    persist_shell_config(
                                                        &this.state,
                                                        &this.destinations,
                                                        this.language,
                                                    );
                                                    cx.notify();
                                                })),
                                        ),
                                )
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .flex_wrap()
                                        .child(
                                            Button::new("settings-hide-to-tray")
                                                .outline()
                                                .small()
                                                .disabled(self.tray_manager.is_none())
                                                .label(tr("Ocultar a la bandeja", "Hide to system tray"))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    if let Some(tray) = this.tray_manager.as_ref() {
                                                        this.show_settings = false;
                                                        tray.set_main_window_visible(false);
                                                        cx.notify();
                                                    }
                                                })),
                                        )
                                        .child(
                                            Button::new("settings-create-shortcut")
                                                .outline()
                                                .small()
                                                .label(tr("Crear acceso directo en el Escritorio", "Create Desktop shortcut"))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.shortcut_status = Some(match create_val_live_desktop_shortcut() {
                                                        Ok(path) => format!(
                                                            "{}: {}",
                                                            tr("Acceso directo creado en", "Shortcut created at"),
                                                            path.display()
                                                        ),
                                                        Err(err) => err,
                                                    });
                                                    cx.notify();
                                                })),
                                        ),
                                )
                                .when_some(self.shortcut_status.clone(), |el, msg| {
                                    el.child(
                                        div()
                                            .min_w_0()
                                            .text_xs()
                                            .text_color(palette::ok())
                                            .child(msg),
                                    )
                                }),
                        ))
                }
                SettingsTab::About => {
                    v_flex()
                        .gap_4()
                        .child(
                            h_flex()
                                .p_4()
                                .gap_3p5()
                                .items_center()
                                .rounded(theme.radius_lg)
                                .bg(palette::panel())
                                .border_1()
                                .border_color(theme.border)
                                .child(
                                    img(VANTALIVE_ICON_PATH)
                                        .flex_none()
                                        .size(px(52.))
                                        .rounded(px(12.)),
                                )
                                .child(
                                    v_flex()
                                        .gap_1()
                                        .child(
                                            h_flex()
                                                .gap_2()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .text_size(px(17.))
                                                        .font_semibold()
                                                        .text_color(theme.foreground)
                                                        .child("VantaLive"),
                                                )
                                                .child(
                                                    div()
                                                        .px_2()
                                                        .py_0p5()
                                                        .rounded(px(999.))
                                                        .bg(palette::row_selected())
                                                        .text_xs()
                                                        .font_semibold()
                                                        .text_color(palette::accent())
                                                        .font_features(tabular_figures())
                                                        .child(concat!("v", env!("CARGO_PKG_VERSION"))),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(12.5))
                                                .text_color(theme.muted_foreground)
                                                .child(tr(
                                                    "Port independiente para Windows · Direct3D 11 · Media Foundation · WASAPI · GPUI",
                                                    "Independent Windows port · Direct3D 11 · Media Foundation · WASAPI · GPUI",
                                                )),
                                        ),
                                ),
                        )
                        .child(settings_group(
                            tr("Atribución (NOTICE.md § 7b)", "Attribution (NOTICE.md § 7b)"),
                            v_flex()
                                .gap_2()
                                .child(
                                    div()
                                        .px_3()
                                        .py_2()
                                        .rounded(theme.radius)
                                        .bg(palette::panel())
                                        .border_1()
                                        .border_color(palette::accent().opacity(0.45))
                                        .text_size(px(13.))
                                        .font_semibold()
                                        .text_color(theme.foreground)
                                        .child(ATTRIBUTION_NOTICE),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .text_color(theme.muted_foreground)
                                        .child(tr(
                                            "VantaLive es un fork independiente para Windows; no es una versión oficial ni está afiliado o respaldado por midudev.",
                                            "VantaLive is an independent fork for Windows; it is not official and is not affiliated with or endorsed by midudev.",
                                        )),
                                ),
                        ))
                        .child(settings_group(
                            tr("Licencia", "License"),
                            v_flex()
                                .gap_1p5()
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .font_semibold()
                                        .text_color(theme.foreground)
                                        .child("GNU General Public License v3 (GNU GPL v3)"),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .text_color(theme.muted_foreground)
                                        .child(tr(
                                            "Software libre bajo GNU GPL v3 con términos adicionales de la sección 7. Consulta LICENSE, NOTICE.md, TRADEMARKS.md y THIRD_PARTY_LICENSES.md incluidos en el repositorio.",
                                            "Free software under GNU GPL v3 with section 7 additional terms. See LICENSE, NOTICE.md, TRADEMARKS.md, and THIRD_PARTY_LICENSES.md included in the repository.",
                                        )),
                                ),
                        ))
                }
            };

            let nav_items = SettingsTab::ALL.into_iter().map(|tab| {
                let on = tab == active_tab;
                h_flex()
                    .id(SharedString::from(format!("settings-nav-{tab:?}")))
                    .h(px(36.))
                    .px_2p5()
                    .gap_2p5()
                    .items_center()
                    .rounded(theme.radius)
                    .text_size(px(13.5))
                    .cursor_pointer()
                    .map(|el| {
                        if on {
                            el.bg(palette::row_selected())
                                .text_color(theme.foreground)
                                .font_semibold()
                        } else {
                            el.text_color(theme.muted_foreground)
                                .hover(|s| s.bg(palette::row_hover()).text_color(theme.foreground))
                        }
                    })
                    .child(tab.icon().size(px(16.)).text_color(if on {
                        palette::accent()
                    } else {
                        theme.muted_foreground
                    }))
                    .child(div().flex_1().child(tab.label()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.settings_tab = tab;
                        cx.notify();
                    }))
            });

            div()
                .id("settings-backdrop")
                .absolute()
                .inset_0()
                .bg(rgba(0x050609B8))
                .flex()
                .items_center()
                .justify_center()
                .p_6()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, _, cx| this.toggle_settings(cx)))
                .child({
                    let vp = window.viewport_size();
                    let (base_w, base_h) = match self.state.settings_size {
                        0 => (760.0f32, 560.0f32),
                        2 => (980.0f32, 720.0f32),
                        _ => (880.0f32, 650.0f32),
                    };
                    let modal_w = base_w.min((f32::from(vp.width) - 48.0).max(620.0));
                    let modal_h = base_h.min((f32::from(vp.height) - 48.0).max(460.0));
                    h_flex()
                        .id("settings-modal-card")
                        .w(px(modal_w))
                        .h(px(modal_h))
                        .rounded(theme.radius_lg)
                        .bg(theme.popover)
                        .border_1()
                        .border_color(theme.border)
                        .shadow_lg()
                        .overflow_hidden()
                        .on_click(|_, _, cx| cx.stop_propagation())
                        // Barra lateral de navegación (estilo src/ui/settings.rs)
                        .child(
                            v_flex()
                                .flex_none()
                                .w(px(196.))
                                .h_full()
                                .px_3()
                                .pt_5()
                                .pb_4()
                                .gap_1()
                                .bg(theme.title_bar)
                                .border_r_1()
                                .border_color(theme.border)
                                .child(
                                    div()
                                        .px_2()
                                        .pb_3()
                                        .text_size(px(17.))
                                        .font_semibold()
                                        .text_color(theme.foreground)
                                        .child(tr("Ajustes", "Settings")),
                                )
                                .children(nav_items)
                                .child(div().flex_1())
                                .child(
                                    h_flex()
                                        .id("settings-sidebar-version")
                                        .px_2()
                                        .py_1()
                                        .gap_1p5()
                                        .items_center()
                                        .rounded(theme.radius)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(palette::row_hover()))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.settings_tab = SettingsTab::About;
                                            cx.notify();
                                        }))
                                        .child(
                                            img(VANTALIVE_ICON_PATH)
                                                .flex_none()
                                                .size(px(14.))
                                                .rounded(px(3.)),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(concat!("VantaLive ", env!("CARGO_PKG_VERSION"))),
                                        ),
                                ),
                        )
                        // Cuerpo derecho con cabecera, contenido scrollable y pie
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .child(
                                    h_flex()
                                        .flex_none()
                                        .px_6()
                                        .pt_5()
                                        .pb_3p5()
                                        .justify_between()
                                        .items_start()
                                        .border_b_1()
                                        .border_color(theme.border)
                                        .child(
                                            v_flex()
                                                .gap_0p5()
                                                .child(
                                                    div()
                                                        .text_size(px(18.))
                                                        .font_semibold()
                                                        .text_color(theme.foreground)
                                                        .child(active_tab.label()),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(13.))
                                                        .text_color(theme.muted_foreground)
                                                        .child(active_tab.lead()),
                                                ),
                                        )
                                        .child(
                                            Button::new("close-settings")
                                                .ghost()
                                                .small()
                                                .icon(IconName::Close)
                                                .tooltip(tr("Cerrar ajustes", "Close settings"))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.toggle_settings(cx);
                                                })),
                                        ),
                                )
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_h_0()
                                        .overflow_y_scrollbar()
                                        .px_6()
                                        .py_4()
                                        .child(tab_body),
                                )
                                .child(
                                    h_flex()
                                        .flex_none()
                                        .px_6()
                                        .py_3()
                                        .justify_between()
                                        .items_center()
                                        .border_t_1()
                                        .border_color(theme.border)
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_features(tabular_figures())
                                                .text_color(theme.muted_foreground)
                                                .child(encoding_summary),
                                        )
                                        .child(
                                            Button::new("settings-done")
                                                .primary()
                                                .small()
                                                .label(tr("Listo", "Done"))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.toggle_settings(cx);
                                                })),
                                        ),
                                ),
                        )
                })
        });

        // --- Columna 1: ESCENAS ---
        let can_delete_scene = self.scenes.scenes.len() > 1;
        let scene_rows: Vec<Div> = self
            .scenes
            .scenes
            .iter()
            .enumerate()
            .map(|(idx, sc)| {
                let active = idx == self.scenes.active_scene;
                let src_count = sc.sources.len();
                h_flex()
                    .id(SharedString::from(format!("scene-row-{}", sc.id)))
                    .h(px(30.))
                    .px_2()
                    .gap_2()
                    .items_center()
                    .rounded(theme.radius)
                    .cursor_pointer()
                    .bg(if active {
                        palette::row_selected()
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .when(!active, |el| el.hover(|s| s.bg(palette::row_hover())))
                    .child(div().size(px(6.)).rounded_full().bg(if active {
                        palette::accent()
                    } else {
                        theme.muted_foreground.opacity(0.35)
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(13.5))
                            .when(active, |d| d.font_medium())
                            .text_color(if active {
                                theme.foreground
                            } else {
                                theme.muted_foreground
                            })
                            .child(sc.name.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .font_features(tabular_figures())
                            .child(format!("{src_count}")),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.select_scene(idx, cx)))
                    .into_any_element()
            })
            .map(|el| div().child(el))
            .collect();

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
                        .tooltip(tr("Nueva escena", "New scene"))
                        .on_click(cx.listener(|this, _, _, cx| this.create_scene(cx))),
                )
                .child(
                    Button::new("scene-dup")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Copy)
                        .tooltip(tr("Duplicar escena", "Duplicate scene"))
                        .on_click(cx.listener(|this, _, _, cx| this.duplicate_scene(cx))),
                )
                .child(
                    Button::new("scene-rename")
                        .ghost()
                        .xsmall()
                        .icon(AppIcon::Pencil.icon())
                        .tooltip(tr("Renombrar escena", "Rename scene"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_rename_scene(window, cx);
                        })),
                )
                .child(
                    Button::new("scene-delete")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Delete)
                        .disabled(!can_delete_scene)
                        .tooltip(tr("Eliminar escena", "Delete scene"))
                        .on_click(cx.listener(|this, _, _, cx| this.delete_scene(cx))),
                ),
            v_flex()
                .size_full()
                .overflow_y_scrollbar()
                .p_1()
                .gap_0p5()
                .children(scene_rows),
            &theme,
        );

        // --- Columna 2: FUENTES (limpieza 1:1 con src/ui/main_view.rs: 2 iconos por fila) ---
        let selected_source_id = self.scenes.selected_source_id;
        let source_count = self.scenes.active_scene().sources.len();
        let selected_source_idx = selected_source_id.and_then(|sel| {
            self.scenes
                .active_scene()
                .sources
                .iter()
                .position(|s| s.id == sel)
        });
        let can_sel_up = selected_source_idx.is_some_and(|i| i > 0);
        let can_sel_down = selected_source_idx.is_some_and(|i| i + 1 < source_count);
        let has_sel = selected_source_id.is_some();

        let source_rows: Vec<Div> = self
            .scenes
            .active_scene()
            .sources
            .iter()
            .map(|src| {
                let id = src.id;
                let selected = selected_source_id == Some(id);
                let visible = src.visible;
                let locked_src = src.locked;
                let icon = source_kind_icon(&src.kind);
                let name = src.name.clone();
                let name_color = if visible {
                    theme.foreground
                } else {
                    theme.muted_foreground
                };

                div().child(
                    h_flex()
                        .id(SharedString::from(format!("source-row-{id}")))
                        .h(px(30.))
                        .pl_2()
                        .pr_1()
                        .gap_2()
                        .items_center()
                        .rounded(theme.radius)
                        .bg(if selected {
                            palette::row_selected()
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .when(!selected, |el| el.hover(|s| s.bg(palette::row_hover())))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                            window.focus(&this.focus_handle, cx);
                            this.select_source(id, cx);
                            if ev.click_count() >= 2 {
                                this.open_source_editor(id, window, cx);
                            }
                        }))
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                                window.focus(&this.focus_handle, cx);
                                this.show_add_source_menu = false;
                                this.scenes.selected_source_id = Some(id);
                                this.context_menu = Some(SourceContextMenu {
                                    source_id: id,
                                    position: ev.position,
                                });
                                cx.notify();
                            }),
                        )
                        .child(icon.icon().small().text_color(if selected {
                            palette::accent()
                        } else {
                            theme.muted_foreground
                        }))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(13.5))
                                .when(selected, |d| d.font_medium())
                                .text_color(name_color)
                                .child(name),
                        )
                        .child(
                            Button::new(SharedString::from(format!("src-lock-{id}")))
                                .ghost()
                                .xsmall()
                                .icon(if locked_src {
                                    AppIcon::Lock.icon()
                                } else {
                                    AppIcon::Unlock.icon()
                                })
                                .when(locked_src, |b| b.text_color(palette::warn()))
                                .tooltip(if locked_src {
                                    tr("Desbloquear", "Unlock")
                                } else {
                                    tr("Bloquear posición", "Lock position")
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.toggle_source_locked(id, cx);
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("src-vis-{id}")))
                                .ghost()
                                .xsmall()
                                .icon(if visible {
                                    Icon::new(IconName::Eye)
                                } else {
                                    Icon::new(IconName::EyeOff)
                                })
                                .tooltip(if visible {
                                    tr("Ocultar", "Hide")
                                } else {
                                    tr("Mostrar", "Show")
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.toggle_source_visible(id, cx);
                                })),
                        ),
                )
            })
            .collect();

        let add_source_modal = self.show_add_source_menu.then(|| {
            let capture_presets = [
                SourcePreset::Display,
                SourcePreset::Window,
                SourcePreset::Camera,
                SourcePreset::Web,
            ];
            let overlay_presets = [
                SourcePreset::Logo,
                SourcePreset::Title,
                SourcePreset::Checklist,
                SourcePreset::Chat,
                SourcePreset::Background,
            ];

            let make_row = |preset: SourcePreset| {
                h_flex()
                    .id(SharedString::from(format!("add-preset-{preset:?}")))
                    .w_full()
                    .h(px(34.))
                    .px_3()
                    .gap_2p5()
                    .items_center()
                    .rounded(theme.radius)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.muted))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.add_source(preset, window, cx);
                    }))
                    .child(
                        source_preset_icon(preset)
                            .icon()
                            .small()
                            .text_color(theme.muted_foreground),
                    )
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_medium()
                            .text_color(theme.foreground)
                            .child(source_preset_label(preset)),
                    )
            };

            div()
                .id("add-source-backdrop")
                .absolute()
                .inset_0()
                .bg(rgba(0x05060988))
                .flex()
                .items_center()
                .justify_center()
                .p_6()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, _, cx| {
                    this.show_add_source_menu = false;
                    cx.notify();
                }))
                .child(
                    v_flex()
                        .id("add-source-card")
                        .w(px(250.))
                        .rounded(theme.radius_lg)
                        .bg(theme.popover)
                        .border_1()
                        .border_color(theme.border)
                        .shadow_lg()
                        .p_2()
                        .gap_1()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(
                            h_flex()
                                .px_2()
                                .py_1p5()
                                .justify_between()
                                .items_center()
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .font_semibold()
                                        .text_color(theme.muted_foreground)
                                        .child(tr("AÑADIR FUENTE", "ADD SOURCE")),
                                )
                                .child(
                                    Button::new("close-add-source-modal")
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Close)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.show_add_source_menu = false;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .children(capture_presets.into_iter().map(make_row))
                        .child(div().my_1().mx_2().h(px(1.)).bg(theme.border.opacity(0.6)))
                        .children(overlay_presets.into_iter().map(make_row)),
                )
        });

        let sources_panel = dock_panel(
            "Fuentes",
            "Sources",
            h_flex()
                .gap_0p5()
                .child(
                    Button::new("source-add-toggle")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Plus)
                        .tooltip(tr("Añadir fuente", "Add source"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_add_source_menu = !this.show_add_source_menu;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("source-sel-up")
                        .ghost()
                        .xsmall()
                        .icon(IconName::ArrowUp)
                        .disabled(!can_sel_up)
                        .tooltip(tr("Traer adelante", "Bring forward"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(id) = this.scenes.selected_source_id {
                                this.move_source_up(id, cx);
                            }
                        })),
                )
                .child(
                    Button::new("source-sel-down")
                        .ghost()
                        .xsmall()
                        .icon(IconName::ArrowDown)
                        .disabled(!can_sel_down)
                        .tooltip(tr("Enviar atrás", "Send backward"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(id) = this.scenes.selected_source_id {
                                this.move_source_down(id, cx);
                            }
                        })),
                )
                .child(
                    Button::new("source-sel-edit")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Settings2)
                        .disabled(!has_sel)
                        .tooltip(tr("Propiedades", "Properties"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            if let Some(id) = this.scenes.selected_source_id {
                                this.open_source_editor(id, window, cx);
                            }
                        })),
                )
                .child(
                    Button::new("source-sel-del")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Delete)
                        .disabled(!has_sel)
                        .tooltip(tr("Eliminar fuente", "Delete source"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(id) = this.scenes.selected_source_id {
                                this.remove_source(id, cx);
                            }
                        })),
                ),
            v_flex()
                .size_full()
                .overflow_y_scrollbar()
                .pl_1()
                .pr_3()
                .py_1()
                .gap_0p5()
                .children(source_rows),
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
                    .gap_1()
                    .pl_3()
                    .pr_3()
                    .py_1p5()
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
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_settings_tab(SettingsTab::Audio, cx);
                            })),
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
                    .gap_1()
                    .pl_3()
                    .pr_3()
                    .py_1p5()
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
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_settings_tab(SettingsTab::Audio, cx);
                            })),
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
                    .gap_1()
                    .pl_3()
                    .pr_3()
                    .py_1p5()
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(tr("Salida (máster)", "Output (master)")),
                    )
                    .child(stereo_vu_meter([self.meter_db[4], self.meter_db[5]], true, &theme)),
            );

        let mixer_panel = dock_panel("Mezclador de audio", "Audio mixer", div(), mixer_body, &theme);

        // --- Columna 4: DESTINOS (limpio 1:1 con src/ui/main_view.rs) ---
        let dest_rows = self.destinations.iter().enumerate().map(|(ix, dest)| {
            let dest_id = dest.id;
            let enabled = dest.enabled;
            let configured = dest.is_configured();
            let live_st = self
                .state
                .dest_statuses
                .iter()
                .find(|s| s.dest_id == dest.dest_id);
            let (status_text, status_color) = if let Some(st) = live_st {
                match &st.state {
                    DestState::Connecting => (
                        tr("Conectando...", "Connecting...").to_string(),
                        palette::warn(),
                    ),
                    DestState::Live => (
                        format!("{} · {} kbps", tr("En vivo", "Live"), st.kbps),
                        palette::live(),
                    ),
                    DestState::Reconnecting { attempt, .. } => (
                        format!("{} #{attempt}", tr("Reconectando", "Reconnecting")),
                        palette::warn(),
                    ),
                    DestState::Failed(err) => (
                        format!("{}: {err}", tr("Error", "Failed")),
                        palette::live(),
                    ),
                    DestState::Stopped => (
                        tr("Detenido", "Stopped").to_string(),
                        theme.muted_foreground,
                    ),
                }
            } else if configured {
                (
                    tr("Listo", "Ready").to_string(),
                    if enabled {
                        palette::ok()
                    } else {
                        theme.muted_foreground
                    },
                )
            } else {
                (
                    tr("Falta la clave de emisión", "Stream key missing").to_string(),
                    theme.muted_foreground,
                )
            };
            let display_name = if dest.platform == Platform::Custom {
                tr("RTMP personalizado", "Custom RTMP")
            } else {
                dest.name
            };

            h_flex()
                .id(SharedString::from(format!("dest-row-{ix}")))
                .h(px(38.))
                .flex_none()
                .px_2()
                .gap_2()
                .items_center()
                .rounded(theme.radius)
                .hover(|s| s.bg(palette::row_hover()))
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_2()
                        .items_center()
                        .when(!enabled, |el| el.opacity(0.48))
                        .child(img(dest.logo_path).flex_none().size(px(18.)))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .items_center()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_size(px(13.5))
                                                .font_medium()
                                                .truncate()
                                                .text_color(theme.foreground)
                                                .child(display_name),
                                        )
                                        .when(dest.vertical, |el| {
                                            el.child(
                                                div()
                                                    .flex_none()
                                                    .px_1p5()
                                                    .py(px(1.))
                                                    .rounded(px(4.))
                                                    .bg(palette::accent().opacity(0.18))
                                                    .text_color(palette::accent())
                                                    .text_size(px(10.5))
                                                    .font_semibold()
                                                    .child("Vertical"),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .truncate()
                                        .font_features(tabular_figures())
                                        .text_color(status_color)
                                        .child(status_text),
                                ),
                        ),
                )
                .child(
                    Switch::new(SharedString::from(format!("dest-switch-{ix}")))
                        .small()
                        .checked(enabled)
                        .on_change(cx.listener(move |this, on: &bool, _, cx| {
                            this.toggle_destination(dest_id, *on, cx);
                        })),
                )
        });

        let dest_panel = dock_panel(
            "Destinos",
            "Destinations",
            h_flex()
                .gap_0p5()
                .child(
                    Button::new("dest-config")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Settings2)
                        .tooltip(tr("Configurar destinos y claves RTMP", "Configure destinations & RTMP keys"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.open_settings_tab(SettingsTab::Stream, cx);
                        })),
                ),
            v_flex()
                .size_full()
                .p_1p5()
                .gap_0p5()
                .overflow_y_scrollbar()
                .children(dest_rows),
            &theme,
        );

        // --- Columna 5: CONTROLES (1:1 con src/ui/main_view.rs) ---
        let is_streaming = self.state.stream_phase == StreamPhase::Live;
        let is_stream_stopping = self.state.stream_phase == StreamPhase::Stopping;
        let stream_btn = if is_streaming {
            Button::new("toggle-stream")
                .w_full()
                .danger()
                .icon(Icon::new(IconName::Square))
                .label(tr("Detener transmisión", "Stop streaming"))
        } else if is_stream_stopping {
            Button::new("toggle-stream")
                .w_full()
                .outline()
                .disabled(true)
                .icon(AppIcon::Radio.icon())
                .label(tr("Deteniendo...", "Stopping..."))
        } else {
            Button::new("toggle-stream")
                .w_full()
                .primary()
                .icon(AppIcon::Radio.icon())
                .label(tr("Iniciar transmisión", "Start streaming"))
        }
        .on_click(cx.listener(|this, _, _, cx| this.toggle_streaming(cx)));

        let is_rec_paused = self.state.recording_paused;
        let record_btn = if is_recording {
            h_flex()
                .w_full()
                .gap_1p5()
                .child(
                    Button::new("toggle-record")
                        .flex_1()
                        .danger()
                        .icon(Icon::new(IconName::Square))
                        .label(tr("Detener", "Stop"))
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_recording(cx))),
                )
                .child(
                    Button::new("toggle-record-pause")
                        .outline()
                        .label(if is_rec_paused {
                            tr("Reanudar", "Resume")
                        } else {
                            tr("Pausar", "Pause")
                        })
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_recording_pause(cx))),
                )
                .into_any_element()
        } else if is_stopping {
            Button::new("toggle-record")
                .w_full()
                .outline()
                .disabled(true)
                .icon(AppIcon::Record.icon())
                .label(tr("Deteniendo...", "Stopping..."))
                .into_any_element()
        } else {
            Button::new("toggle-record")
                .w_full()
                .outline()
                .icon(AppIcon::Record.icon())
                .label(tr("Iniciar grabación", "Start recording"))
                .on_click(cx.listener(|this, _, _, cx| this.toggle_recording(cx)))
                .into_any_element()
        };

        let replay_enabled = self.state.replay_buffer_enabled || self.state.replay_active;
        let replay_save_hotkey = self.state.hotkeys.save_replay.trim();
        let replay_btn_label = if self.state.replay_saving {
            tr("Guardando clip...", "Saving clip...").to_string()
        } else if replay_save_hotkey.is_empty() {
            tr("Guardar clip", "Save clip").to_string()
        } else {
            format!("{} ({replay_save_hotkey})", tr("Guardar clip", "Save clip"))
        };

        let replay_status_row = if let Some((ref clip_name, _)) = self.replay_toast {
            Some(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_center()
                    .gap_1p5()
                    .text_xs()
                    .text_color(palette::ok())
                    .child(Icon::new(IconName::Check).xsmall())
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .child(format!("{}: {clip_name}", tr("Guardado", "Saved"))),
                    ),
            )
        } else if let Some(ref err) = self.state.last_replay_error {
            Some(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_center()
                    .gap_1p5()
                    .text_xs()
                    .text_color(palette::warn())
                    .child(Icon::new(IconName::TriangleAlert).xsmall())
                    .child(div().min_w_0().truncate().child(err.clone())),
            )
        } else if replay_enabled {
            Some(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_center()
                    .gap_1p5()
                    .text_xs()
                    .font_features(tabular_figures())
                    .text_color(theme.muted_foreground)
                    .child(
                        div()
                            .size(px(6.))
                            .rounded_full()
                            .bg(if self.state.replay_active {
                                palette::ok()
                            } else {
                                theme.muted_foreground
                            }),
                    )
                    .child(format!(
                        "Replay · {}s",
                        sanitize_duration_secs(self.state.replay_buffer_secs)
                    )),
            )
        } else {
            None
        };

        let controls_body = v_flex()
            .size_full()
            .px(px(14.))
            .py_3()
            .gap_2p5()
            .child(stream_btn)
            .child(record_btn)
            .when(replay_enabled, |el| {
                el.child(
                    Button::new("save-replay-clip")
                        .w_full()
                        .small()
                        .outline()
                        .disabled(self.state.replay_saving)
                        .label(replay_btn_label)
                        .on_click(cx.listener(|this, _, _, cx| this.save_replay_clip(cx))),
                )
            })
            .when_some(replay_status_row, |el, row| el.child(row))
            .child(div().flex_1())
            .child(
                v_flex()
                    .w_full()
                    .gap_2()
                    .pt_1()
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .truncate()
                            .text_center()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .font_features(tabular_figures())
                            .child(self.state.encoding_summary()),
                    )
                    .child(
                        Button::new("controls-settings")
                            .ghost()
                            .small()
                            .w_full()
                            .icon(IconName::Settings)
                            .label(tr("Ajustes", "Settings"))
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_settings(cx))),
                    ),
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

        let stream_duration_text = format_duration_hms(self.state.stream_elapsed_secs);
        let status_left = if let Some(err) = self.state.last_error.as_ref() {
            status_item(
                Icon::new(IconName::TriangleAlert),
                div().child(format!("Error: {err}")).into_any_element(),
                palette::live(),
            )
        } else if is_streaming && is_recording {
            h_flex()
                .gap_3()
                .items_center()
                .child(status_item(
                    AppIcon::Radio.icon(),
                    steady(
                        format!(
                            "LIVE {stream_duration_text} · {} kbps · {} drop",
                            self.state.stream_kbps, self.state.stream_dropped_frames
                        ),
                        "LIVE 00:00:00 · 00000 kbps · 000 drop",
                    )
                    .into_any_element(),
                    palette::live(),
                ))
                .child(status_item(
                    AppIcon::Record.icon(),
                    steady(
                        format!("REC {duration_text} · {size_text}"),
                        "REC 00:00:00 · 000.0 MB",
                    )
                    .into_any_element(),
                    palette::accent(),
                ))
        } else if is_streaming {
            status_item(
                AppIcon::Radio.icon(),
                steady(
                    format!(
                        "LIVE {stream_duration_text} · {} kbps · {} drop",
                        self.state.stream_kbps, self.state.stream_dropped_frames
                    ),
                    "LIVE 00:00:00 · 00000 kbps · 000 drop",
                )
                .into_any_element(),
                palette::live(),
            )
        } else if is_stream_stopping {
            status_item(
                AppIcon::Radio.icon(),
                div()
                    .child(tr("Cerrando transmisión RTMP...", "Closing RTMP stream..."))
                    .into_any_element(),
                palette::accent(),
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
                .unwrap_or("VantaLive.mp4");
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

        // --- Modal: Renombrar Escena ---
        let rename_scene_modal = self.editing_scene_rename.as_ref().map(|input_entity| {
            let input_ref = input_entity.clone();
            div()
                .id("rename-scene-backdrop")
                .absolute()
                .inset_0()
                .bg(rgba(0x050609B8))
                .flex()
                .items_center()
                .justify_center()
                .p_6()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, _, cx| {
                    this.editing_scene_rename = None;
                    cx.notify();
                }))
                .child(
                    v_flex()
                        .id("rename-scene-card")
                        .w(px(360.))
                        .p_4()
                        .gap_3()
                        .rounded(theme.radius_lg)
                        .bg(theme.popover)
                        .border_1()
                        .border_color(theme.border)
                        .shadow_lg()
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(
                            div()
                                .text_sm()
                                .font_semibold()
                                .text_color(theme.foreground)
                                .child(tr("Renombrar escena", "Rename scene")),
                        )
                        .child(Input::new(&input_ref))
                        .child(
                            h_flex()
                                .justify_end()
                                .gap_2()
                                .child(
                                    Button::new("rename-cancel")
                                        .ghost()
                                        .small()
                                        .label(tr("Cancelar", "Cancel"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.editing_scene_rename = None;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("rename-save")
                                        .primary()
                                        .small()
                                        .label(tr("Guardar", "Save"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.confirm_rename_scene(cx);
                                        })),
                                ),
                        ),
                )
        });

        // --- Modal: Editor rápido de Fuente ---
        let source_editor_modal = self.editing_source.as_ref().and_then(|ed| {
            let src = self.scenes.active_scene().source(ed.source_id)?.clone();
            let src_id = src.id;
            let input_a = ed.input_a.clone();
            let input_b = ed.input_b.clone();
            let input_c = ed.input_c.clone();
            let web_error = ed.web_error.clone();

            let body: Div = match &src.kind {
                SourceKind::Background(bg) => {
                    let cur_idx = bg.preset_index;
                    v_flex()
                        .gap_3()
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(theme.muted_foreground)
                                .child(tr("COLOR / GRADIENTE", "COLOR / GRADIENT")),
                        )
                        .child(
                            v_flex()
                                .p_1p5()
                                .gap_1()
                                .rounded(theme.radius)
                                .bg(palette::panel())
                                .border_1()
                                .border_color(theme.border.opacity(0.55))
                                .children(BACKGROUND_PRESETS.iter().enumerate().map(
                                |(p_idx, preset)| {
                                    let selected = cur_idx == p_idx;
                                    let c0 = rgba(
                                        ((preset.top_left[0] * 255.0) as u32) << 24
                                            | ((preset.top_left[1] * 255.0) as u32) << 16
                                            | ((preset.top_left[2] * 255.0) as u32) << 8
                                            | 0xFF,
                                    );
                                    h_flex()
                                        .id(SharedString::from(format!("bg-preset-{p_idx}")))
                                        .px_3p5()
                                        .py_2p5()
                                        .gap_3()
                                        .items_center()
                                        .rounded(px(6.))
                                        .border_1()
                                        .border_color(if selected {
                                            rgba(0xFFFFFF1A).into()
                                        } else {
                                            gpui_kit::transparent_black()
                                        })
                                        .bg(if selected {
                                            rgba(0xFFFFFF0F).into()
                                        } else {
                                            gpui_kit::transparent_black()
                                        })
                                        .when(!selected, |el| {
                                            el.hover(|s| s.bg(palette::row_hover()))
                                        })
                                        .cursor_pointer()
                                        .child(
                                            div()
                                                .size(px(16.))
                                                .rounded(px(4.))
                                                .bg(c0)
                                                .border_1()
                                                .border_color(rgba(0xFFFFFF1F)),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .text_size(px(13.5))
                                                .font_medium()
                                                .text_color(theme.foreground)
                                                .child(preset.name),
                                        )
                                        .when(selected, |el| {
                                            el.child(
                                                Icon::new(IconName::Check)
                                                    .xsmall()
                                                    .text_color(theme.foreground),
                                            )
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Some(s) =
                                                this.scenes.active_scene_mut().source_mut(src_id)
                                                && let SourceKind::Background(b) = &mut s.kind
                                            {
                                                *b = crate::overlay_raster::BackgroundStyle::from_preset(p_idx);
                                                this.sync_layers_to_engine();
                                                cx.notify();
                                            }
                                        }))
                                },
                            )),
                        )
                }
                SourceKind::Display { .. } => {
                    let cur_layout = src.layout(self.active_canvas);
                    let is_fill = cur_layout.mode == CaptureScaleMode::Fill;
                    v_flex()
                        .gap_3()
                        .child(
                            v_flex()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(theme.muted_foreground)
                                        .child(tr("MONITOR ACTIVO", "ACTIVE DISPLAY")),
                                )
                                .child(
                                    div()
                                        .px_3()
                                        .py_2()
                                        .rounded(theme.radius)
                                        .bg(theme.muted)
                                        .border_1()
                                        .border_color(theme.border)
                                        .text_size(px(13.5))
                                        .font_medium()
                                        .text_color(theme.foreground)
                                        .child(active_display),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .child(
                                    Button::new("ed-switch-display")
                                        .outline()
                                        .small()
                                        .disabled(locked || self.state.displays.len() <= 1)
                                        .icon(AppIcon::MonitorUp.icon())
                                        .label(tr("Cambiar monitor", "Switch display"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.cycle_display(cx);
                                        })),
                                )
                                .child(
                                    Button::new("ed-toggle-fit-fill")
                                        .outline()
                                        .small()
                                        .label(if is_fill { "Fill" } else { "Fit" })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let canvas = this.active_canvas;
                                            if let Some(layout) =
                                                this.scenes.layout_mut(src_id, canvas)
                                            {
                                                layout.mode = if layout.mode == CaptureScaleMode::Fill
                                                {
                                                    CaptureScaleMode::Fit
                                                } else {
                                                    CaptureScaleMode::Fill
                                                };
                                                this.sync_layers_to_engine();
                                                cx.notify();
                                            }
                                        })),
                                ),
                        )
                }
                SourceKind::Camera {
                    device_id: active_cam_id,
                    name: active_cam_name,
                } => {
                    let cur_layout = src.layout(self.active_canvas);
                    let is_fill = cur_layout.mode == CaptureScaleMode::Fill;
                    let cameras = self.available_cameras.clone();
                    let active_id = active_cam_id.clone();
                    let active_label = if active_cam_name.is_empty() {
                        tr("Sin cámara seleccionada", "No camera selected").to_string()
                    } else {
                        active_cam_name.clone()
                    };
                    v_flex()
                        .gap_2()
                        .child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(theme.muted_foreground)
                                        .child(tr("CÁMARA WEB", "WEBCAM")),
                                )
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .child(
                                            Button::new("ed-cam-fit-fill")
                                                .outline()
                                                .small()
                                                .label(if is_fill { "Fill" } else { "Fit" })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    let canvas = this.active_canvas;
                                                    if let Some(layout) =
                                                        this.scenes.layout_mut(src_id, canvas)
                                                    {
                                                        layout.mode = if layout.mode
                                                            == CaptureScaleMode::Fill
                                                        {
                                                            CaptureScaleMode::Fit
                                                        } else {
                                                            CaptureScaleMode::Fill
                                                        };
                                                        this.sync_layers_to_engine();
                                                        cx.notify();
                                                    }
                                                })),
                                        )
                                        .child(
                                            Button::new("ed-cam-refresh")
                                                .outline()
                                                .small()
                                                .icon(AppIcon::RotateCcw.icon())
                                                .label(tr("Actualizar", "Refresh"))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.refresh_cameras();
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format!(
                                    "{}: {}",
                                    tr("Activa", "Active"),
                                    active_label
                                )),
                        )
                        .child(if cameras.is_empty() {
                            div()
                                .px_3()
                                .py_2p5()
                                .rounded(theme.radius)
                                .bg(theme.muted)
                                .text_size(px(13.5))
                                .text_color(theme.muted_foreground)
                                .child(tr(
                                    "No se detectaron cámaras conectadas. Conecta una webcam y pulsa Actualizar.",
                                    "No connected cameras detected. Plug in a webcam and click Refresh.",
                                ))
                                .into_any_element()
                        } else {
                            v_flex()
                                .p_1p5()
                                .gap_1()
                                .max_h(px(230.))
                                .overflow_y_scrollbar()
                                .pr_3()
                                .rounded(theme.radius)
                                .bg(palette::panel())
                                .border_1()
                                .border_color(theme.border.opacity(0.55))
                                .children(cameras.into_iter().enumerate().map(|(idx, cam)| {
                                    let selected = cam.id == active_id;
                                    let cam_id = cam.id.clone();
                                    let cam_name = cam.name.clone();
                                    h_flex()
                                        .id(SharedString::from(format!("ed-cam-{idx}")))
                                        .px_3p5()
                                        .py_2p5()
                                        .gap_3()
                                        .items_center()
                                        .rounded(px(6.))
                                        .border_1()
                                        .border_color(if selected {
                                            rgba(0xFFFFFF1A).into()
                                        } else {
                                            gpui_kit::transparent_black()
                                        })
                                        .bg(if selected {
                                            rgba(0xFFFFFF0F).into()
                                        } else {
                                            gpui_kit::transparent_black()
                                        })
                                        .when(!selected, |el| {
                                            el.hover(|s| s.bg(palette::row_hover()))
                                        })
                                        .cursor_pointer()
                                        .child(
                                            AppIcon::Camera
                                                .icon()
                                                .xsmall()
                                                .text_color(theme.muted_foreground),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .text_size(px(13.5))
                                                .font_medium()
                                                .text_color(theme.foreground)
                                                .truncate()
                                                .child(cam.name),
                                        )
                                        .when(selected, |el| {
                                            el.child(
                                                Icon::new(IconName::Check)
                                                    .xsmall()
                                                    .text_color(theme.foreground),
                                            )
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Some(s) =
                                                this.scenes.active_scene_mut().source_mut(src_id)
                                                && let SourceKind::Camera { device_id, name } =
                                                    &mut s.kind
                                            {
                                                *device_id = cam_id.clone();
                                                *name = cam_name.clone();
                                                s.name = cam_name.clone();
                                                this.sync_layers_to_engine();
                                                cx.notify();
                                            }
                                        }))
                                }))
                                .into_any_element()
                        })
                }
                SourceKind::Window {
                    hwnd_id: active_hwnd,
                    title: active_title,
                } => {
                    let cur_layout = src.layout(self.active_canvas);
                    let is_fill = cur_layout.mode == CaptureScaleMode::Fill;
                    let windows = self.available_windows.clone();
                    let cur_hwnd = *active_hwnd;
                    let effective_hwnd = ed
                        .pending_window
                        .as_ref()
                        .map(|(h, _)| *h)
                        .unwrap_or(cur_hwnd);
                    let active_label = if active_title.is_empty() {
                        tr("Sin ventana seleccionada", "No window selected").to_string()
                    } else {
                        active_title.clone()
                    };
                    let win_preview_img = ed.window_preview_image.clone();
                    let win_preview_loading = ed.window_preview_loading;
                    let win_preview_has_err = ed.window_preview_error.is_some();

                    let preview_box = div()
                        .w_full()
                        .h(px(258.))
                        .flex_none()
                        .rounded(theme.radius)
                        .bg(palette::stage())
                        .border_1()
                        .border_color(theme.border.opacity(0.6))
                        .overflow_hidden()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(if let Some(thumb) = win_preview_img {
                            img(thumb)
                                .size_full()
                                .object_fit(ObjectFit::Contain)
                                .when(win_preview_loading, |el| el.opacity(0.65))
                                .into_any_element()
                        } else if win_preview_loading {
                            v_flex()
                                .items_center()
                                .gap_1p5()
                                .text_color(theme.muted_foreground)
                                .child(AppIcon::Window.icon().small())
                                .child(
                                    div()
                                        .text_xs()
                                        .child(tr(
                                            "Capturando vista previa…",
                                            "Capturing preview…",
                                        )),
                                )
                                .into_any_element()
                        } else if win_preview_has_err {
                            v_flex()
                                .items_center()
                                .px_4()
                                .gap_1p5()
                                .text_color(theme.muted_foreground)
                                .child(AppIcon::Window.icon().small())
                                .child(
                                    div()
                                        .text_xs()
                                        .text_center()
                                        .child(tr(
                                            "Vista previa no disponible (ventana minimizada o protegida)",
                                            "Preview unavailable (window minimized or protected)",
                                        )),
                                )
                                .into_any_element()
                        } else {
                            v_flex()
                                .items_center()
                                .gap_1p5()
                                .text_color(theme.muted_foreground)
                                .child(AppIcon::Window.icon().small())
                                .child(
                                    div()
                                        .text_xs()
                                        .child(tr(
                                            "Selecciona una ventana para previsualizar",
                                            "Select a window to preview",
                                        )),
                                )
                                .into_any_element()
                        });

                    v_flex()
                        .gap_3p5()
                        .child(
                            v_flex()
                                .gap_1()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_semibold()
                                                .text_color(theme.muted_foreground)
                                                .child(tr("VENTANA A CAPTURAR", "WINDOW TO CAPTURE")),
                                        )
                                        .child(
                                            h_flex()
                                                .gap_1p5()
                                                .child(
                                                    Button::new("ed-win-fit-fill")
                                                        .outline()
                                                        .small()
                                                        .label(if is_fill { "Fill" } else { "Fit" })
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            let canvas = this.active_canvas;
                                                            if let Some(layout) =
                                                                this.scenes.layout_mut(src_id, canvas)
                                                            {
                                                                layout.mode = if layout.mode
                                                                    == CaptureScaleMode::Fill
                                                                {
                                                                    CaptureScaleMode::Fit
                                                                } else {
                                                                    CaptureScaleMode::Fill
                                                                };
                                                                this.sync_layers_to_engine();
                                                                cx.notify();
                                                            }
                                                        })),
                                                )
                                                .child(
                                                    Button::new("ed-win-refresh")
                                                        .outline()
                                                        .small()
                                                        .icon(AppIcon::RotateCcw.icon())
                                                        .label(tr("Actualizar", "Refresh"))
                                                        .on_click(cx.listener(move |this, _, window, cx| {
                                                            this.refresh_windows();
                                                            let target = this
                                                                .editing_source
                                                                .as_ref()
                                                                .and_then(|ed| {
                                                                    ed.pending_window.as_ref().map(|(h, _)| *h)
                                                                })
                                                                .unwrap_or(cur_hwnd);
                                                            if target != 0 {
                                                                this.request_window_thumbnail(
                                                                    target, window, cx,
                                                                );
                                                            } else {
                                                                cx.notify();
                                                            }
                                                        })),
                                                ),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .truncate()
                                        .child(format!(
                                            "{}: {}",
                                            tr("Activa", "Active"),
                                            active_label
                                        )),
                                ),
                        )
                        .child(preview_box)
                        .child(if windows.is_empty() {
                            div()
                                .px_3p5()
                                .py_3()
                                .rounded(theme.radius)
                                .bg(palette::panel())
                                .border_1()
                                .border_color(theme.border.opacity(0.55))
                                .text_size(px(13.5))
                                .text_color(theme.muted_foreground)
                                .child(tr(
                                    "No hay otras ventanas visibles disponibles. Abre una app y pulsa Actualizar.",
                                    "No other visible windows found. Open an app and click Refresh.",
                                ))
                                .into_any_element()
                        } else {
                            v_flex()
                                .mt_1()
                                .p_1p5()
                                .gap_1()
                                .max_h(px(235.))
                                .overflow_y_scrollbar()
                                .pr_3()
                                .rounded(theme.radius)
                                .bg(palette::panel())
                                .border_1()
                                .border_color(theme.border.opacity(0.55))
                                .children(windows.into_iter().enumerate().map(|(idx, win)| {
                                    let selected = win.hwnd_id == effective_hwnd;
                                    let win_hwnd = win.hwnd_id;
                                    let win_title = win.title.clone();
                                    let dims = format!("{}×{}", win.width, win.height);
                                    h_flex()
                                        .id(SharedString::from(format!("ed-win-{idx}")))
                                        .px_3p5()
                                        .py_2p5()
                                        .gap_3()
                                        .items_center()
                                        .rounded(px(6.))
                                        .border_1()
                                        .border_color(if selected {
                                            rgba(0xFFFFFF1A).into()
                                        } else {
                                            gpui_kit::transparent_black()
                                        })
                                        .bg(if selected {
                                            rgba(0xFFFFFF0F).into()
                                        } else {
                                            gpui_kit::transparent_black()
                                        })
                                        .when(!selected, |el| {
                                            el.hover(|s| s.bg(palette::row_hover()))
                                        })
                                        .cursor_pointer()
                                        .child(
                                            AppIcon::Window
                                                .icon()
                                                .xsmall()
                                                .text_color(if selected {
                                                    theme.foreground
                                                } else {
                                                    theme.muted_foreground
                                                }),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .text_size(px(13.5))
                                                .font_medium()
                                                .text_color(theme.foreground)
                                                .truncate()
                                                .child(win.title),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_features(tabular_figures())
                                                .text_color(theme.muted_foreground)
                                                .child(dims),
                                        )
                                        .when(selected, |el| {
                                            el.child(
                                                Icon::new(IconName::Check)
                                                    .xsmall()
                                                    .text_color(theme.foreground),
                                            )
                                        })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            if let Some(ed) = this.editing_source.as_mut() {
                                                ed.pending_window =
                                                    Some((win_hwnd, win_title.clone()));
                                            }
                                            this.request_window_thumbnail(win_hwnd, window, cx);
                                        }))
                                }))
                                .into_any_element()
                        })
                }
                SourceKind::Web {
                    url: active_url,
                    width: active_w,
                    height: active_h,
                } => {
                    let cur_layout = src.layout(self.active_canvas);
                    let is_fill = cur_layout.mode == CaptureScaleMode::Fill;
                    let webview_ok = is_webview2_available();
                    let cur_w = *active_w;
                    let cur_h = *active_h;
                    let has_url = !active_url.trim().is_empty();
                    let size_presets: [(u32, u32, &str); 4] = [
                        (1280, 720, "1280×720"),
                        (800, 600, "800×600"),
                        (1920, 1080, "1920×1080"),
                        (400, 600, "400×600"),
                    ];
                    v_flex()
                        .min_w_0()
                        .gap_2p5()
                        .when(!webview_ok, |el| {
                            el.child(
                                div()
                                    .min_w_0()
                                    .px_3()
                                    .py_2()
                                    .rounded(theme.radius)
                                    .bg(rgba(0xFBBF2418))
                                    .border_1()
                                    .border_color(palette::warn().opacity(0.45))
                                    .text_xs()
                                    .text_color(palette::warn())
                                    .child(tr(
                                        "WebView2 Runtime no está instalado en este equipo. Instálalo para renderizar fuentes web.",
                                        "WebView2 Runtime is not installed on this machine. Install it to render browser sources.",
                                    )),
                            )
                        })
                        .child(
                            h_flex()
                                .min_w_0()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .min_w_0()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(theme.muted_foreground)
                                        .child(tr("NAVEGADOR / WEBVIEW2", "BROWSER / WEBVIEW2")),
                                )
                                .child(
                                    Button::new("ed-web-fit-fill")
                                        .outline()
                                        .small()
                                        .label(if is_fill { "Fill" } else { "Fit" })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let canvas = this.active_canvas;
                                            if let Some(layout) =
                                                this.scenes.layout_mut(src_id, canvas)
                                            {
                                                layout.mode =
                                                    if layout.mode == CaptureScaleMode::Fill {
                                                        CaptureScaleMode::Fit
                                                    } else {
                                                        CaptureScaleMode::Fill
                                                    };
                                                this.sync_layers_to_engine();
                                                cx.notify();
                                            }
                                        })),
                                ),
                        )
                        .child(
                            v_flex()
                                .min_w_0()
                                .gap_1()
                                .child(
                                    div()
                                        .min_w_0()
                                        .text_size(px(13.5))
                                        .font_medium()
                                        .text_color(theme.muted_foreground)
                                        .child("URL"),
                                )
                                .child(div().min_w_0().child(Input::new(&input_a)))
                                .child(
                                    div()
                                        .min_w_0()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(tr(
                                            "Alertas de StreamElements, chat de Twitch o widgets HTML con fondo transparente.",
                                            "StreamElements alerts, Twitch chat, or HTML widgets with transparent background.",
                                        )),
                                ),
                        )
                        .child(
                            h_flex()
                                .min_w_0()
                                .gap_2p5()
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_1()
                                        .child(
                                            div()
                                                .min_w_0()
                                                .text_xs()
                                                .font_medium()
                                                .text_color(theme.muted_foreground)
                                                .child(tr("Ancho (px)", "Width (px)")),
                                        )
                                        .child(div().min_w_0().child(Input::new(&input_b))),
                                )
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_1()
                                        .child(
                                            div()
                                                .min_w_0()
                                                .text_xs()
                                                .font_medium()
                                                .text_color(theme.muted_foreground)
                                                .child(tr("Alto (px)", "Height (px)")),
                                        )
                                        .child(div().min_w_0().child(Input::new(&input_c))),
                                ),
                        )
                        .child(
                            h_flex()
                                .min_w_0()
                                .gap_1p5()
                                .flex_wrap()
                                .children(size_presets.into_iter().map(|(pw, ph, label)| {
                                    let active = cur_w == pw && cur_h == ph;
                                    let ib_p = input_b.clone();
                                    let ic_p = input_c.clone();
                                    Button::new(SharedString::from(format!("ed-web-sz-{pw}x{ph}")))
                                        .small()
                                        .map(|b| if active { b.primary() } else { b.outline() })
                                        .label(label)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            ib_p.update(cx, |st, cx| {
                                                st.set_value(pw.to_string(), window, cx);
                                            });
                                            ic_p.update(cx, |st, cx| {
                                                st.set_value(ph.to_string(), window, cx);
                                            });
                                            if let Some(s) =
                                                this.scenes.active_scene_mut().source_mut(src_id)
                                                && let SourceKind::Web { width, height, .. } =
                                                    &mut s.kind
                                            {
                                                *width = pw;
                                                *height = ph;
                                                this.sync_layers_to_engine();
                                                cx.notify();
                                            }
                                        }))
                                })),
                        )
                        .when_some(web_error, |el, err_msg| {
                            el.child(
                                div()
                                    .min_w_0()
                                    .px_3()
                                    .py_1p5()
                                    .rounded(theme.radius)
                                    .bg(rgba(0xFF3B4E18))
                                    .border_1()
                                    .border_color(palette::live().opacity(0.45))
                                    .text_xs()
                                    .text_color(palette::live())
                                    .child(err_msg),
                            )
                        })
                        .child(
                            h_flex()
                                .min_w_0()
                                .pt_1()
                                .items_center()
                                .justify_start()
                                .gap_2()
                                .child(
                                    Button::new("ed-web-reload")
                                        .outline()
                                        .small()
                                        .disabled(!has_url)
                                        .icon(AppIcon::RotateCcw.icon())
                                        .label(tr("Recargar", "Reload"))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Some(s) =
                                                this.scenes.active_scene_mut().source_mut(src_id)
                                            {
                                                s.mark_dirty();
                                                this.sync_layers_to_engine();
                                                cx.notify();
                                            }
                                        })),
                                ),
                        )
                }
                SourceKind::Logo(cfg) => {
                    let path_label = cfg
                        .path
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| {
                            tr("Ícono VantaLive por defecto (SVG)", "Default VantaLive icon (SVG)")
                                .to_string()
                        });
                    v_flex()
                        .gap_3()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.muted_foreground)
                                .child(tr("Imagen actual", "Current image")),
                        )
                        .child(
                            div()
                                .px_3()
                                .py_2()
                                .rounded(theme.radius)
                                .bg(theme.muted)
                                .border_1()
                                .border_color(theme.border)
                                .text_size(px(13.5))
                                .font_medium()
                                .text_color(theme.foreground)
                                .truncate()
                                .child(path_label),
                        )
                        .child(
                            h_flex()
                                .gap_2p5()
                                .pt_1()
                                .child(
                                    Button::new("ed-logo-browse")
                                        .primary()
                                        .small()
                                        .icon(AppIcon::Image.icon())
                                        .label(tr("Elegir archivo…", "Choose file…"))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.browse_logo_file(src_id, window, cx);
                                        })),
                                )
                                .child(
                                    Button::new("ed-logo-default")
                                        .outline()
                                        .small()
                                        .label(tr("Usar ícono VantaLive", "Use VantaLive icon"))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Some(s) =
                                                this.scenes.active_scene_mut().source_mut(src_id)
                                                && let SourceKind::Logo(l) = &mut s.kind
                                            {
                                                l.path = None;
                                                s.mark_dirty();
                                                this.sync_layers_to_engine();
                                                cx.notify();
                                            }
                                        })),
                                ),
                        )
                }
                SourceKind::Title(cfg) => {
                    let live_on = cfg.show_live_badge;
                    let ia = input_a.clone();
                    let ib = input_b.clone();
                    v_flex()
                        .gap_2p5()
                        .child(
                            div()
                                .text_size(px(13.5))
                                .font_medium()
                                .text_color(theme.muted_foreground)
                                .child(tr("Título", "Heading")),
                        )
                        .child(Input::new(&input_a))
                        .child(
                            div()
                                .text_size(px(13.5))
                                .font_medium()
                                .text_color(theme.muted_foreground)
                                .child(tr("Subtítulo", "Subtitle")),
                        )
                        .child(Input::new(&input_b))
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .child(
                                    Button::new("ed-title-live")
                                        .small()
                                        .map(|b| if live_on { b.danger() } else { b.outline() })
                                        .label(if live_on {
                                            "● LIVE: ON"
                                        } else {
                                            "● LIVE: OFF"
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Some(s) =
                                                this.scenes.active_scene_mut().source_mut(src_id)
                                                && let SourceKind::Title(t) = &mut s.kind
                                            {
                                                t.show_live_badge = !t.show_live_badge;
                                                s.mark_dirty();
                                                this.sync_layers_to_engine();
                                                cx.notify();
                                            }
                                        })),
                                )
                                .child(
                                    Button::new("ed-title-apply")
                                        .primary()
                                        .small()
                                        .label(tr("Aplicar texto", "Apply text"))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let h = ia.read(cx).value().to_string();
                                            let sub = ib.read(cx).value().to_string();
                                            if let Some(s) =
                                                this.scenes.active_scene_mut().source_mut(src_id)
                                                && let SourceKind::Title(t) = &mut s.kind
                                            {
                                                t.heading = h;
                                                t.subtitle = sub;
                                                s.mark_dirty();
                                                this.sync_layers_to_engine();
                                                cx.notify();
                                            }
                                        })),
                                ),
                        )
                }
                SourceKind::Checklist(cfg) => {
                    let ia = input_a.clone();
                    let ib = input_b.clone();
                    let item_rows = cfg.items.iter().enumerate().map(|(i, item)| {
                        let done = item.done;
                        let text = item.text.clone();
                        h_flex()
                            .id(SharedString::from(format!("chk-item-{i}")))
                            .px_3()
                            .py_1p5()
                            .gap_2p5()
                            .items_center()
                            .rounded(theme.radius)
                            .bg(theme.muted)
                            .border_1()
                            .border_color(theme.border)
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(s) = this.scenes.active_scene_mut().source_mut(src_id)
                                    && let SourceKind::Checklist(c) = &mut s.kind
                                    && let Some(it) = c.items.get_mut(i)
                                {
                                    it.done = !it.done;
                                    s.mark_dirty();
                                    this.sync_layers_to_engine();
                                    cx.notify();
                                }
                            }))
                            .child(
                                div()
                                    .size(px(14.))
                                    .rounded(px(3.))
                                    .border_1()
                                    .border_color(if done {
                                        palette::ok()
                                    } else {
                                        theme.muted_foreground
                                    })
                                    .bg(if done {
                                        palette::ok()
                                    } else {
                                        gpui_kit::transparent_black()
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .when(done, |el| {
                                        el.child(
                                            Icon::new(IconName::Check)
                                                .xsmall()
                                                .text_color(gpui_kit::black()),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(13.5))
                                    .font_medium()
                                    .text_color(if done {
                                        theme.muted_foreground
                                    } else {
                                        theme.foreground
                                    })
                                    .child(text),
                            )
                            .child(
                                Button::new(SharedString::from(format!("chk-del-{i}")))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Close)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        if let Some(s) =
                                            this.scenes.active_scene_mut().source_mut(src_id)
                                            && let SourceKind::Checklist(c) = &mut s.kind
                                            && i < c.items.len()
                                        {
                                            c.items.remove(i);
                                            s.mark_dirty();
                                            this.sync_layers_to_engine();
                                            cx.notify();
                                        }
                                    })),
                            )
                    });
                    v_flex()
                        .gap_2()
                        .child(
                            h_flex()
                                .gap_2()
                                .child(div().flex_1().child(Input::new(&input_a)))
                                .child(
                                    Button::new("chk-hdr-save")
                                        .outline()
                                        .small()
                                        .label(tr("Cabecera", "Header"))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let h = ia.read(cx).value().to_string();
                                            if let Some(s) =
                                                this.scenes.active_scene_mut().source_mut(src_id)
                                                && let SourceKind::Checklist(c) = &mut s.kind
                                                && !h.trim().is_empty()
                                            {
                                                c.heading = h;
                                                s.mark_dirty();
                                                this.sync_layers_to_engine();
                                                cx.notify();
                                            }
                                        })),
                                ),
                        )
                        .child(v_flex().gap_1().children(item_rows))
                        .child(
                            h_flex()
                                .gap_2()
                                .child(div().flex_1().child(Input::new(&input_b)))
                                .child(
                                    Button::new("chk-item-add")
                                        .primary()
                                        .small()
                                        .icon(IconName::Plus)
                                        .label(tr("Añadir", "Add"))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let txt = ib.read(cx).value().trim().to_string();
                                            if !txt.is_empty()
                                                && let Some(s) = this
                                                    .scenes
                                                    .active_scene_mut()
                                                    .source_mut(src_id)
                                                && let SourceKind::Checklist(c) = &mut s.kind
                                            {
                                                c.items.push(ChecklistItem {
                                                    text: txt,
                                                    done: false,
                                                });
                                                s.mark_dirty();
                                                this.sync_layers_to_engine();
                                                cx.notify();
                                            }
                                        })),
                                ),
                        )
                }
                SourceKind::Chat(cfg) => {
                    let ia = input_a.clone();
                    let ib = input_b.clone();
                    let msg_rows = cfg.messages.iter().enumerate().map(|(i, m)| {
                        h_flex()
                            .px_3()
                            .py_1p5()
                            .gap_2()
                            .items_center()
                            .rounded(theme.radius)
                            .bg(theme.muted)
                            .border_1()
                            .border_color(theme.border)
                            .child(
                                div()
                                    .text_size(px(13.5))
                                    .font_semibold()
                                    .text_color(palette::accent())
                                    .child(format!("{}:", m.author)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(13.5))
                                    .font_medium()
                                    .text_color(theme.foreground)
                                    .child(m.text.clone()),
                            )
                            .child(
                                Button::new(SharedString::from(format!("chat-del-{i}")))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Close)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(s) =
                                            this.scenes.active_scene_mut().source_mut(src_id)
                                            && let SourceKind::Chat(c) = &mut s.kind
                                            && i < c.messages.len()
                                        {
                                            c.messages.remove(i);
                                            s.mark_dirty();
                                            this.sync_layers_to_engine();
                                            cx.notify();
                                        }
                                    })),
                            )
                    });
                    v_flex()
                        .gap_2()
                        .child(v_flex().gap_1().children(msg_rows))
                        .child(
                            h_flex()
                                .gap_1p5()
                                .child(div().w(px(110.)).child(Input::new(&input_a)))
                                .child(div().flex_1().child(Input::new(&input_b)))
                                .child(
                                    Button::new("chat-msg-add")
                                        .primary()
                                        .small()
                                        .icon(IconName::Plus)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let author = ia.read(cx).value().trim().to_string();
                                            let text = ib.read(cx).value().trim().to_string();
                                            if !text.is_empty()
                                                && let Some(s) = this
                                                    .scenes
                                                    .active_scene_mut()
                                                    .source_mut(src_id)
                                                && let SourceKind::Chat(c) = &mut s.kind
                                            {
                                                c.messages.push(ChatMessage {
                                                    author: if author.is_empty() {
                                                        "viewer".to_string()
                                                    } else {
                                                        author
                                                    },
                                                    color: [167, 139, 250, 255],
                                                    text,
                                                });
                                                s.mark_dirty();
                                                this.sync_layers_to_engine();
                                                cx.notify();
                                            }
                                        })),
                                ),
                        )
                }
            };

            Some(
                div()
                    .id("source-editor-backdrop")
                    .absolute()
                    .inset_0()
                    .bg(rgba(0x050609B8))
                    .flex()
                    .items_center()
                    .justify_center()
                    .p_6()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.close_source_editor(window, cx);
                    }))
                    .child(
                        v_flex()
                            .id("source-editor-card")
                            .w(px(500.))
                            .max_h(px(680.))
                            .rounded(theme.radius_lg)
                            .bg(theme.popover)
                            .border_1()
                            .border_color(theme.border)
                            .shadow_lg()
                            .on_click(|_, _, cx| cx.stop_propagation())
                            .child(
                                h_flex()
                                    .flex_none()
                                    .px_5()
                                    .py_3p5()
                                    .justify_between()
                                    .items_center()
                                    .border_b_1()
                                    .border_color(theme.border)
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                source_kind_icon(&src.kind)
                                                    .icon()
                                                    .small()
                                                    .text_color(palette::accent()),
                                            )
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_semibold()
                                                    .text_color(theme.foreground)
                                                    .child(src.name.clone()),
                                            ),
                                    )
                                    .child(
                                        Button::new("close-source-editor")
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::Close)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.close_source_editor(window, cx);
                                            })),
                                    ),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_y_scrollbar()
                                    .p_5()
                                    .child(body),
                            )
                            .child(
                                h_flex()
                                    .flex_none()
                                    .px_5()
                                    .py_3()
                                    .gap_2()
                                    .justify_end()
                                    .border_t_1()
                                    .border_color(theme.border)
                                    .child(
                                        Button::new("source-editor-cancel")
                                            .outline()
                                            .small()
                                            .label(tr("Cancelar", "Cancel"))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.close_source_editor(window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("source-editor-done")
                                            .primary()
                                            .small()
                                            .label(tr("Aceptar", "Apply"))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                let web_apply = this.editing_source.as_ref().and_then(|ed| {
                                                    let src = this.scenes.active_scene().source(ed.source_id)?;
                                                    if let SourceKind::Web { width, height, .. } = src.kind {
                                                        Some((
                                                            ed.source_id,
                                                            ed.input_a.read(cx).value().to_string(),
                                                            ed.input_b.read(cx).value().trim().parse::<u32>().unwrap_or(width),
                                                            ed.input_c.read(cx).value().trim().parse::<u32>().unwrap_or(height),
                                                        ))
                                                    } else {
                                                        None
                                                    }
                                                });
                                                if let Some((web_id, raw_url, w, h)) = web_apply {
                                                    let (san_w, san_h) = sanitize_web_dimensions(w, h);
                                                    match normalize_web_url(&raw_url) {
                                                        Ok(clean_url) => {
                                                            if let Some(s) = this
                                                                .scenes
                                                                .active_scene_mut()
                                                                .source_mut(web_id)
                                                                && let SourceKind::Web {
                                                                    url,
                                                                    width,
                                                                    height,
                                                                } = &mut s.kind
                                                            {
                                                                *url = clean_url;
                                                                *width = san_w;
                                                                *height = san_h;
                                                                s.mark_dirty();
                                                                this.sync_layers_to_engine();
                                                            }
                                                        }
                                                        Err(err) => {
                                                            if let Some(ed) = this.editing_source.as_mut() {
                                                                ed.web_error = Some(err);
                                                            }
                                                            cx.notify();
                                                            return;
                                                        }
                                                    }
                                                }
                                                if let Some(ed) = this.editing_source.take() {
                                                    if let Some(old_img) = ed.window_preview_image {
                                                        let _ = window.drop_image(old_img);
                                                    }
                                                    if let Some((win_hwnd, win_title)) =
                                                        ed.pending_window
                                                        && let Some(s) = this
                                                            .scenes
                                                            .active_scene_mut()
                                                            .source_mut(ed.source_id)
                                                        && let SourceKind::Window {
                                                            hwnd_id,
                                                            title,
                                                        } = &mut s.kind
                                                    {
                                                        *hwnd_id = win_hwnd;
                                                        *title = win_title.clone();
                                                        s.name = win_title;
                                                        this.sync_layers_to_engine();
                                                    }
                                                }
                                                window.focus(&this.focus_handle, cx);
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    ),
            )
        });

        // --- Menú contextual flotante (clic derecho sobre una fuente) ---
        let context_menu_modal = self.context_menu.as_ref().and_then(|menu| {
            let src_id = menu.source_id;
            let src = self.scenes.active_scene().source(src_id)?;
            let is_bg = matches!(src.kind, SourceKind::Background(_));
            let vp = window.viewport_size();
            let menu_w = 216.0f32;
            let menu_h = 228.0f32;
            let max_x = (f32::from(vp.width) - menu_w - 8.0).max(8.0);
            let max_y = (f32::from(vp.height) - menu_h - 8.0).max(8.0);
            let pos_x = f32::from(menu.position.x).clamp(8.0, max_x);
            let pos_y = f32::from(menu.position.y).clamp(8.0, max_y);

            let menu_row = |id: &'static str, label: &'static str, danger: bool| {
                h_flex()
                    .id(id)
                    .w_full()
                    .h(px(30.))
                    .px_2p5()
                    .items_center()
                    .rounded(px(6.))
                    .cursor_pointer()
                    .text_size(px(13.))
                    .font_medium()
                    .text_color(if danger {
                        palette::live()
                    } else {
                        theme.foreground
                    })
                    .hover(|s| s.bg(palette::row_hover()))
                    .child(label)
            };

            Some(
                div()
                    .id("source-context-menu-backdrop")
                    .absolute()
                    .inset_0()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.context_menu = None;
                            cx.notify();
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|this, _, _, cx| {
                            this.context_menu = None;
                            cx.notify();
                        }),
                    )
                    .child(
                        v_flex()
                            .id("source-context-menu-card")
                            .absolute()
                            .left(px(pos_x))
                            .top(px(pos_y))
                            .w(px(menu_w))
                            .p_1p5()
                            .gap_0p5()
                            .rounded(px(10.))
                            .bg(theme.popover)
                            .border_1()
                            .border_color(theme.border)
                            .shadow_xl()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                            .child(
                                menu_row("ctx-edit", tr("Editar propiedades", "Edit properties"), false)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.context_menu = None;
                                        this.open_source_editor(src_id, window, cx);
                                    })),
                            )
                            .when(!is_bg, |el| {
                                el.child(
                                    menu_row(
                                        "ctx-fit",
                                        tr("Ajustar a pantalla (100%)", "Fit to screen (100%)"),
                                        false,
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.context_menu = None;
                                        this.fit_source_to_screen(src_id, cx);
                                    })),
                                )
                                .child(
                                    menu_row(
                                        "ctx-reset",
                                        tr("Restablecer tamaño", "Reset transform"),
                                        false,
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.context_menu = None;
                                        this.scenes.selected_source_id = Some(src_id);
                                        this.reset_selected_source_layout(cx);
                                    })),
                                )
                                .child(div().my_1().h(px(1.)).bg(theme.border))
                                .child(
                                    menu_row("ctx-front", tr("Traer al frente", "Bring to front"), false)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.context_menu = None;
                                            this.bring_source_to_front(src_id, cx);
                                        })),
                                )
                                .child(
                                    menu_row("ctx-back", tr("Enviar al fondo", "Send to back"), false)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.context_menu = None;
                                            this.send_source_to_back(src_id, cx);
                                        })),
                                )
                            })
                            .child(div().my_1().h(px(1.)).bg(theme.border))
                            .child(
                                menu_row("ctx-delete", tr("Eliminar fuente", "Delete source"), true)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.context_menu = None;
                                        this.remove_source(src_id, cx);
                                    })),
                            ),
                    ),
            )
        });

        // --- Composición raíz ---
        v_flex()
            .relative()
            .size_full()
            .track_focus(&self.focus_handle)
            .bg(theme.background)
            .text_color(theme.foreground)
            .font_family(theme.font_family.clone())
            .text_size(theme.font_size)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                let key = ev.keystroke.key.as_str();
                if let Some(action) = this.capturing_hotkey {
                    if key == "escape" {
                        this.capturing_hotkey = None;
                        this.hotkey_capture_error = None;
                        cx.notify();
                        return;
                    }
                    if matches!(
                        key,
                        "control" | "alt" | "shift" | "platform" | "super" | "meta" | "function"
                    ) {
                        return;
                    }
                    match format_keystroke_combo(
                        ev.keystroke.modifiers.control,
                        ev.keystroke.modifiers.alt,
                        ev.keystroke.modifiers.shift,
                        ev.keystroke.modifiers.platform,
                        key,
                    ) {
                        Ok(combo_str) => {
                            this.capturing_hotkey = None;
                            this.set_hotkey_value(action, combo_str, cx);
                        }
                        Err(_) => {
                            this.hotkey_capture_error = Some(
                                tr(
                                    "Usa una tecla F1–F12 o combina con Ctrl, Alt, Shift o Win.",
                                    "Use an F1–F12 key or combine with Ctrl, Alt, Shift, or Win.",
                                )
                                .to_string(),
                            );
                            cx.notify();
                        }
                    }
                    return;
                }
                if key == "escape" && this.has_open_modal() {
                    this.show_add_source_menu = false;
                    this.context_menu = None;
                    if let Some(ed) = this.editing_source.take()
                        && let Some(old_img) = ed.window_preview_image
                    {
                        let _ = window.drop_image(old_img);
                    }
                    this.show_settings = false;
                    this.editing_scene_rename = None;
                    cx.notify();
                } else if matches!(key, "delete" | "backspace")
                    && !this.has_open_modal()
                    && let Some(id) = this.scenes.selected_source_id
                {
                    this.remove_source(id, cx);
                }
            }))
            .child(top_bar)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .px_6()
                    .py_3()
                    .bg(palette::stage())
                    .flex()
                    .items_center()
                    .justify_center()
                    .overflow_hidden()
                    .child(preview_content),
            )
            .child(
                h_flex()
                    .flex_none()
                    .h(px(DOCK_HEIGHT))
                    .w_full()
                    .px(px(4.))
                    .py_2()
                    .bg(theme.background)
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .w(px(190.))
                            .h_full()
                            .px(px(4.))
                            .child(scenes_panel),
                    )
                    .child(div().flex_none().w(px(1.)).h_full().bg(theme.border.opacity(0.6)))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(200.))
                            .h_full()
                            .px(px(4.))
                            .child(sources_panel),
                    )
                    .child(div().flex_none().w(px(1.)).h_full().bg(theme.border.opacity(0.6)))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(230.))
                            .h_full()
                            .px(px(4.))
                            .child(mixer_panel),
                    )
                    .child(div().flex_none().w(px(1.)).h_full().bg(theme.border.opacity(0.6)))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(210.))
                            .h_full()
                            .px(px(4.))
                            .child(dest_panel),
                    )
                    .child(div().flex_none().w(px(1.)).h_full().bg(theme.border.opacity(0.6)))
                    .child(
                        div()
                            .w(px(236.))
                            .h_full()
                            .px(px(4.))
                            .child(controls_panel),
                    ),
            )
            .child(status_bar)
            .children(settings_modal)
            .children(rename_scene_modal)
            .children(add_source_modal)
            .children(source_editor_modal)
            .children(context_menu_modal)
    }
}

fn apply_midulive_theme(cx: &mut App) {
    let available_fonts = cx.text_system().all_font_names();
    let mono_font = select_windows_mono_font(&available_fonts);

    Theme::change(ThemeMode::Dark, None, cx);
    Theme::update(cx, |t| {
        t.background = rgb(0x0E0F13).into();
        t.foreground = rgb(0xEAECEF).into();
        t.border = rgb(0x24272F).into();
        t.input = rgb(0x2C303A).into();
        t.muted = rgb(0x1C1F26).into();
        t.muted_foreground = rgb(0x9BA3B8).into();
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
        t.font_family = "Geist".into();
        t.mono_font_family = mono_font.into();
        t.font_size = px(14.);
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
            let embedded_fonts: Vec<Cow<'static, [u8]>> =
                crate::overlay_raster::EMBEDDED_UI_FONTS
                    .iter()
                    .map(|&bytes| Cow::Borrowed(bytes))
                    .collect();
            if let Err(err) = cx.text_system().add_fonts(embedded_fonts) {
                log::warn!("Could not register embedded Geist TTF fonts: {err:#}");
            }
            apply_midulive_theme(cx);
            let bounds = Bounds::centered(None, size(px(1320.), px(860.)), cx);
            let opened = gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(1040.), px(640.))),
                    titlebar: Some(TitlebarOptions {
                        title: Some("VantaLive".into()),
                        ..TitleBar::title_bar_options()
                    }),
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
        assert_eq!(st.capture_transform.scale_x, CaptureTransform::MAX_SCALE);
        assert_eq!(st.capture_transform.scale_y, CaptureTransform::MAX_SCALE);
        assert_eq!(st.capture_transform.offset_x, CaptureTransform::MIN_OFFSET);
        assert!((st.capture_transform.offset_y - 0.45).abs() < 1e-6);
        assert!(!st.capture_transform.is_default());

        st.set_capture_scale(0.05);
        assert_eq!(st.capture_transform.scale_x, CaptureTransform::MIN_SCALE);
        assert_eq!(st.capture_transform.scale_y, CaptureTransform::MIN_SCALE);

        st.reset_capture_transform();
        assert_eq!(st.capture_transform, CaptureTransform::default());
        assert!(st.capture_transform.is_default());
    }

    #[test]
    fn obs_canvas_drag_move_corner_shift_free_aspect_and_side_handles_work() {
        use super::{
            CaptureRect, Duration, ResizeHandle, capture_retry_backoff, compute_drag_move,
            compute_drag_resize, compute_dst_rect, hit_test_handle, opposite_handle_anchor,
        };

        let canvas = (1920.0_f32, 1080.0_f32);
        let full = CaptureRect { left: 0, top: 0, right: 1920, bottom: 1080 };
        assert_eq!(hit_test_handle((1915.0, 1076.0), full, 14.0), Some(ResizeHandle::BottomRight));
        assert_eq!(hit_test_handle((1918.0, 540.0), full, 14.0), Some(ResizeHandle::Right));
        assert_eq!(hit_test_handle((960.0, 540.0), full, 14.0), None);

        // 1) Esquina sin Shift -> mantiene proporción exacta con esquina opuesta anclada.
        let anchor = opposite_handle_anchor(ResizeHandle::BottomRight, full);
        assert_eq!(anchor, (0.0, 0.0));
        let locked = compute_drag_resize(
            ResizeHandle::BottomRight,
            (960.0, 540.0),
            anchor,
            CaptureTransform::default(),
            full,
            (1920.0, 1080.0),
            canvas,
            false,
        );
        assert!((locked.scale_x - 0.5).abs() < 1e-4);
        assert!((locked.scale_y - 0.5).abs() < 1e-4);
        let dst = compute_dst_rect(1920, 1080, 1920, 1080, locked);
        assert_eq!(dst, CaptureRect { left: 0, top: 0, right: 960, bottom: 540 });

        // 2) Esquina CON Shift (free_aspect = true) -> ancho y alto independientes sin perder ancla.
        let free = compute_drag_resize(
            ResizeHandle::BottomRight,
            (960.0, 1080.0),
            anchor,
            CaptureTransform::default(),
            full,
            (1920.0, 1080.0),
            canvas,
            true,
        );
        assert!((free.scale_x - 0.5).abs() < 1e-4);
        assert!((free.scale_y - 1.0).abs() < 1e-4);
        assert_eq!(
            compute_dst_rect(1920, 1080, 1920, 1080, free),
            CaptureRect { left: 0, top: 0, right: 960, bottom: 1080 }
        );

        // 3) Manija lateral derecha -> estira/encoge sólo el ancho manteniendo borde izquierdo anclado.
        let side_anchor = opposite_handle_anchor(ResizeHandle::Right, full);
        let side = compute_drag_resize(
            ResizeHandle::Right,
            (960.0, 540.0),
            side_anchor,
            CaptureTransform::default(),
            full,
            (1920.0, 1080.0),
            canvas,
            false,
        );
        assert!((side.scale_x - 0.5).abs() < 1e-4);
        assert!((side.scale_y - 1.0).abs() < 1e-4);
        assert_eq!(
            compute_dst_rect(1920, 1080, 1920, 1080, side),
            CaptureRect { left: 0, top: 0, right: 960, bottom: 1080 }
        );

        // 4) Arrastrar el centro mueve la fuente y hace snap suave cerca del centro.
        let moved = compute_drag_move(locked, (480.0, 270.0), canvas, 14.0);
        assert_eq!(moved.offset_x, 0.0);
        assert_eq!(moved.offset_y, 0.0);
        assert!((moved.scale_x - 0.5).abs() < 1e-4);

        // 5) Backoff rápido para 0x80070005 al arrancar (50ms -> 150ms -> 350ms).
        assert_eq!(capture_retry_backoff(0), Duration::from_millis(50));
        assert_eq!(capture_retry_backoff(5), Duration::from_millis(150));
        assert_eq!(capture_retry_backoff(10), Duration::from_millis(350));
    }

    #[test]
    fn scene_layer_builder_caches_images_and_hit_tests_front_to_back_on_dual_canvases() {
        use super::{
            CanvasId, DisplayRotation, HashMap, LayerKind, ResizeHandle, SceneManager, SourceKind,
            build_layer_specs, compute_layout_drag_move, compute_layout_drag_resize,
            hit_test_scene_source, opposite_handle_anchor, source_rect_on_canvas,
        };
        use std::sync::Arc;

        let mut mgr = SceneManager::default_coding(0);
        let mut cache = HashMap::new();

        // 1. Build Horizontal 16:9 layer specs: 6 layers back-to-front (Background first, Chat last).
        let h_layers = build_layer_specs(
            mgr.active_scene_mut(),
            CanvasId::Horizontal,
            DisplayRotation::Identity,
            &mut cache,
        );
        assert_eq!(h_layers.len(), 6);
        assert!(matches!(h_layers[0].kind, LayerKind::SolidOrGradient { .. }));
        assert!(matches!(h_layers[1].kind, LayerKind::Desktop { .. }));
        assert!(matches!(h_layers[2].kind, LayerKind::ImageRgba(_)));
        assert!(matches!(h_layers[3].kind, LayerKind::ImageRgba(_)));
        assert!(matches!(h_layers[4].kind, LayerKind::ImageRgba(_)));
        assert!(matches!(h_layers[5].kind, LayerKind::ImageRgba(_)));

        // Re-building for Vertical 9:16 reuses exact same Arc<ImageLayerData> pointers (zero pixel copy).
        let v_layers = build_layer_specs(
            mgr.active_scene_mut(),
            CanvasId::Vertical,
            DisplayRotation::Identity,
            &mut cache,
        );
        assert_eq!(v_layers.len(), 6);
        let (LayerKind::ImageRgba(h_chat), LayerKind::ImageRgba(v_chat)) =
            (&h_layers[5].kind, &v_layers[5].kind)
        else {
            panic!("Chat layer should be ImageRgba");
        };
        assert!(Arc::ptr_eq(h_chat, v_chat));
        // Independent Horizontal vs Vertical layouts.
        assert_ne!(
            (h_layers[5].offset_x, h_layers[5].offset_y),
            (v_layers[5].offset_x, v_layers[5].offset_y)
        );

        // Mutating Title & marking dirty invalidates only Title's Arc version.
        let title_id = mgr
            .active_scene()
            .sources
            .iter()
            .find(|s| matches!(s.kind, SourceKind::Title(_)))
            .expect("Title source")
            .id;
        if let Some(src) = mgr.active_scene_mut().source_mut(title_id) {
            if let SourceKind::Title(t) = &mut src.kind {
                t.heading = "Updated Live Banner".to_string();
                t.show_live_badge = false;
            }
            src.mark_dirty();
        }
        let h_layers_after = build_layer_specs(
            mgr.active_scene_mut(),
            CanvasId::Horizontal,
            DisplayRotation::Identity,
            &mut cache,
        );
        let LayerKind::ImageRgba(old_title) = &h_layers[3].kind else {
            panic!("expected Title ImageRgba");
        };
        let LayerKind::ImageRgba(new_title) = &h_layers_after[3].kind else {
            panic!("expected Title ImageRgba");
        };
        assert!(!Arc::ptr_eq(old_title, new_title));
        assert!(new_title.version > old_title.version);

        // 2. Hit-test prefers frontmost unlocked visible source (Logo over Code editor / Background).
        let logo_src = mgr
            .active_scene()
            .sources
            .iter()
            .find(|s| matches!(s.kind, SourceKind::Logo(_)))
            .expect("Logo source");
        let logo_id = logo_src.id;
        let logo_rect =
            source_rect_on_canvas(logo_src, CanvasId::Horizontal, (1920, 1080), (1920, 1080), None);
        let logo_center = (
            (logo_rect.left + logo_rect.right) as f32 * 0.5,
            (logo_rect.top + logo_rect.bottom) as f32 * 0.5,
        );
        assert_eq!(
            hit_test_scene_source(
                mgr.active_scene(),
                CanvasId::Horizontal,
                logo_center,
                (1920, 1080),
                (1920, 1080),
                None,
            ),
            Some(logo_id)
        );

        // Locking a foreground source absorbs the click so it never grabs/moves layers behind it.
        assert!(mgr.toggle_source_locked(logo_id));
        let behind = hit_test_scene_source(
            mgr.active_scene(),
            CanvasId::Horizontal,
            logo_center,
            (1920, 1080),
            (1920, 1080),
            None,
        );
        assert_eq!(behind, None);

        // 3. Layout drag move & resize work on Vertical 9:16 canvas too.
        let start = mgr.active_scene().source(title_id).unwrap().layout(CanvasId::Vertical);
        let moved = compute_layout_drag_move(start, (54.0, -96.0), (1080.0, 1920.0), 8.0);
        assert!((moved.offset_x - (start.offset_x + 0.1)).abs() < 1e-4);
        assert!((moved.offset_y - (start.offset_y - 0.1)).abs() < 1e-4);

        let rect_v = source_rect_on_canvas(
            mgr.active_scene().source(title_id).unwrap(),
            CanvasId::Vertical,
            (1920, 1080),
            (1080, 1920),
            None,
        );
        let anchor = opposite_handle_anchor(ResizeHandle::BottomRight, rect_v);
        let resized = compute_layout_drag_resize(
            ResizeHandle::BottomRight,
            (rect_v.right as f32 + 40.0, rect_v.bottom as f32 + 40.0),
            anchor,
            start,
            rect_v,
            (1080.0, 152.0),
            (1080.0, 1920.0),
            true,
        );
        assert!(resized.scale_x > start.scale_x);
        assert!(resized.scale_y > start.scale_y);
    }

    #[test]
    fn custom_video_output_config_and_typography_font_selection_work() {
        use super::{
            SimpleOutputPreset, VIDEO_BITRATE_MAX_KBPS, VIDEO_BITRATE_MIN_KBPS, VideoOutputConfig,
            default_destinations, select_windows_ui_font,
        };

        // 0. Embedded Geist TTFs parse cleanly with ttf_parser.
        assert_eq!(crate::overlay_raster::EMBEDDED_UI_FONTS.len(), 4);
        for (i, bytes) in crate::overlay_raster::EMBEDDED_UI_FONTS.iter().enumerate() {
            assert!(
                ttf_parser::Face::parse(bytes, 0).is_ok(),
                "embedded Geist TTF #{i} should parse"
            );
        }

        // 1. Font selection prefers Geist -> Inter -> Segoe UI Variable Text -> Segoe UI Variable -> Segoe UI.
        assert_eq!(
            select_windows_ui_font(&["Segoe UI".into(), "Inter".into(), "Geist".into()]),
            "Geist"
        );
        assert_eq!(
            select_windows_ui_font(&["Segoe UI".into(), "Inter".into()]),
            "Inter"
        );
        assert_eq!(
            select_windows_ui_font(&["Segoe UI".into(), "Segoe UI Variable Text".into()]),
            "Segoe UI Variable Text"
        );
        assert_eq!(
            select_windows_ui_font(&["Arial".into()]),
            "Segoe UI"
        );

        // 1b. Simple presets (Gaming / Valorant, Balanced, HighQuality, UltraYouTube, MaxEditing, Light) apply exact targets.
        assert_eq!(VIDEO_BITRATE_MAX_KBPS, 50_000);
        let mut preset_st = GpuiRecorderState::new(
            "Test GPU".to_string(),
            sample_displays(),
            "C:\\Videos".to_string(),
            Some(MIN_START_FREE_BYTES * 2),
            true,
            true,
        );
        assert!(preset_st.apply_simple_preset(SimpleOutputPreset::GamingValorant));
        assert_eq!(
            (
                preset_st.video.width,
                preset_st.video.height,
                preset_st.video.fps,
                preset_st.video.video_bitrate_kbps,
                preset_st.video.hevc,
                preset_st.pause_preview_on_record,
            ),
            (1920, 1080, 60, 10_000, true, true)
        );
        assert!(SimpleOutputPreset::GamingValorant.matches(
            preset_st.video,
            preset_st.pause_preview_on_record
        ));

        assert!(preset_st.apply_simple_preset(SimpleOutputPreset::Balanced));
        assert_eq!(
            (
                preset_st.video.width,
                preset_st.video.height,
                preset_st.video.fps,
                preset_st.video.video_bitrate_kbps,
                preset_st.pause_preview_on_record,
            ),
            (1920, 1080, 60, 8_000, false)
        );

        assert!(preset_st.apply_simple_preset(SimpleOutputPreset::HighQuality));
        assert_eq!(
            (
                preset_st.video.width,
                preset_st.video.height,
                preset_st.video.fps,
                preset_st.video.video_bitrate_kbps,
            ),
            (1920, 1080, 60, 20_000)
        );

        assert!(preset_st.apply_simple_preset(SimpleOutputPreset::UltraYouTube));
        assert_eq!(
            (
                preset_st.video.width,
                preset_st.video.height,
                preset_st.video.fps,
                preset_st.video.video_bitrate_kbps,
                preset_st.video.hevc,
            ),
            (1920, 1080, 60, 25_000, true)
        );

        assert!(preset_st.apply_simple_preset(SimpleOutputPreset::MaxEditing));
        assert_eq!(
            (
                preset_st.video.width,
                preset_st.video.height,
                preset_st.video.fps,
                preset_st.video.video_bitrate_kbps,
                preset_st.video.hevc,
            ),
            (2560, 1440, 60, 40_000, true)
        );

        assert!(preset_st.apply_simple_preset(SimpleOutputPreset::Light));
        assert_eq!(
            (
                preset_st.video.width,
                preset_st.video.height,
                preset_st.video.fps,
                preset_st.video.video_bitrate_kbps,
            ),
            (1280, 720, 30, 4_000)
        );

        // 2. Custom video settings sanitize odd dimensions, clamp bitrates, and format summary.
        let mut st = GpuiRecorderState::new(
            "Test GPU".to_string(),
            sample_displays(),
            "C:\\Videos".to_string(),
            Some(MIN_START_FREE_BYTES * 2),
            true,
            true,
        );
        assert!(st.set_video_resolution(2561, 1441, false));
        assert_eq!((st.video.width, st.video.height), (2560, 1440));
        assert!(st.set_video_fps(50));
        assert!(st.set_video_bitrate_kbps(12_000));
        assert!(st.set_audio_bitrate_kbps(192));
        assert_eq!(
            st.encoding_summary(),
            "H.264 · 12000k · 50fps · AAC 192k"
        );
        assert!(st.set_video_hevc(true));
        assert_eq!(
            st.encoding_summary(),
            "HEVC · 12000k · 50fps · AAC 192k"
        );
        st.set_mic_gain(10.0);
        assert_eq!(st.mic_gain, super::MIC_GAIN_MAX);
        assert!((super::slider_to_mic_gain(super::mic_gain_to_slider(10.0)) - 10.0).abs() < 1e-4);
        assert!((super::slider_to_mic_gain(0.5) - 1.0).abs() < 1e-6);

        let clamped_low = VideoOutputConfig {
            width: 320,
            height: 200,
            fps: 10,
            video_bitrate_kbps: 500,
            audio_bitrate_kbps: 64,
            use_native_resolution: false,
            hevc: false,
        }
        .sanitized();
        assert_eq!((clamped_low.width, clamped_low.height), (640, 360));
        assert_eq!(clamped_low.fps, 24);
        assert_eq!(clamped_low.video_bitrate_kbps, VIDEO_BITRATE_MIN_KBPS);
        assert_eq!(clamped_low.audio_bitrate_kbps, 160);

        let clamped_high = VideoOutputConfig {
            width: 7680,
            height: 4320,
            fps: 120,
            video_bitrate_kbps: 99_000,
            audio_bitrate_kbps: 128,
            use_native_resolution: true,
            hevc: true,
        }
        .sanitized();
        assert_eq!((clamped_high.width, clamped_high.height), (3840, 2160));
        assert_eq!(clamped_high.fps, 60);
        assert_eq!(clamped_high.video_bitrate_kbps, VIDEO_BITRATE_MAX_KBPS);
        assert_eq!(clamped_high.audio_bitrate_kbps, 128);

        // Locked while recording.
        st.begin_recording().expect("recording should start");
        assert!(!st.set_video_resolution(1280, 720, false));
        assert!(!st.set_video_fps(30));
        assert!(!st.set_video_bitrate_kbps(6_000));
        assert!(!st.set_audio_bitrate_kbps(128));

        // 3. Clean destinations list matches all 6 platforms (4 horizontal incl. Custom RTMP + 2 vertical).
        let dests = default_destinations();
        assert_eq!(dests.len(), 6);
        assert_eq!(dests.iter().filter(|d| d.vertical).count(), 2);
        let assets = AppAssets;
        for d in &dests {
            assert!(
                assets.load(d.logo_path).unwrap().is_some(),
                "logo missing for {}",
                d.name
            );
        }
        assert!(super::SettingsTab::ALL.contains(&super::SettingsTab::Stream));

        // 4. VantaLive rebrand assets, About tab, and mandatory NOTICE.md attribution.
        assert!(
            assets.load(super::VANTALIVE_ICON_PATH).unwrap().is_some(),
            "VantaLive SVG icon must be embedded in AppAssets"
        );
        assert_eq!(
            super::ATTRIBUTION_NOTICE,
            "Based on Midulive by midudev (https://github.com/midudev/midulive)"
        );
        assert!(super::SettingsTab::ALL.contains(&super::SettingsTab::About));
        assert_eq!(crate::ui_windows::build_window_labels().title, "VantaLive");

        // 5. Automatic platform bitrate cap for live multistreaming (keeps Twitch stable).
        let mut yt = super::Destination::new(super::Platform::YouTube);
        yt.enabled = true;
        yt.key = "yt-key".into();
        let mut tw = super::Destination::new(super::Platform::Twitch);
        tw.enabled = true;
        tw.key = "tw-key".into();
        let mut tt = super::Destination::new(super::Platform::TikTok);
        tt.enabled = false;
        tt.server = "rtmps://push.tiktok.com/live".into();
        tt.key = "tt-key".into();

        // YouTube solo mantiene 10,000 / 25,000 kbps.
        assert_eq!(super::effective_stream_bitrate_kbps(10_000, &[yt.clone()]), 10_000);
        assert_eq!(super::effective_stream_bitrate_kbps(25_000, &[yt.clone()]), 25_000);
        // YouTube + Twitch limita automáticamente a 8,000 kbps (Twitch ingest estable).
        assert_eq!(
            super::effective_stream_bitrate_kbps(10_000, &[yt.clone(), tw.clone(), tt.clone()]),
            8_000
        );
        assert_eq!(
            super::effective_stream_bitrate_kbps(6_000, &[yt.clone(), tw.clone()]),
            6_000
        );
        // Si TikTok se activa, limita a 6,000 kbps.
        tt.enabled = true;
        assert_eq!(
            super::effective_stream_bitrate_kbps(10_000, &[yt, tw, tt]),
            6_000
        );

        // 6. Smart canvas click resolution (small overlay in front of Display AND small overlay selected behind Display).
        let mut mgr = super::SceneManager::default_coding(0);
        let display_id = mgr
            .active_scene()
            .sources
            .iter()
            .find(|s| matches!(s.kind, super::SourceKind::Display { .. }))
            .unwrap()
            .id;
        let logo_src = mgr
            .active_scene()
            .sources
            .iter()
            .find(|s| matches!(s.kind, super::SourceKind::Logo(_)))
            .unwrap();
        let logo_id = logo_src.id;
        let logo_rect = super::source_rect_on_canvas(
            logo_src,
            super::CanvasId::Horizontal,
            (1920, 1080),
            (1920, 1080),
            None,
        );
        let logo_center = (
            (logo_rect.left + logo_rect.right) as f32 * 0.5,
            (logo_rect.top + logo_rect.bottom) as f32 * 0.5,
        );
        // Case A: Display (big) selected, small Logo in front -> clicking Logo selects Logo.
        assert_eq!(
            super::resolve_canvas_click_target(
                mgr.active_scene(),
                super::CanvasId::Horizontal,
                logo_center,
                Some(display_id),
                (1920, 1080),
                (1920, 1080),
                None,
            ),
            Some(logo_id)
        );
        // Case B: Bring Display in front of Logo, select Logo in SOURCES -> clicking inside Logo keeps Logo.
        mgr.bring_source_to_front(display_id);
        assert_eq!(
            super::resolve_canvas_click_target(
                mgr.active_scene(),
                super::CanvasId::Horizontal,
                logo_center,
                Some(logo_id),
                (1920, 1080),
                (1920, 1080),
                None,
            ),
            Some(logo_id)
        );
    }

    #[test]
    fn wall_clock_av_sync_stays_locked_across_jitter_and_dxgi_reconnects() {
        let fps = 60u64;
        let sample_rate = 48_000u32;
        let mut last_pts = 0u32;
        let mut emitted_audio = 0usize;

        // 1. Primer frame siempre en 0 ms.
        let p0 = super::next_wall_clock_pts_ms(0, 5, last_pts);
        assert_eq!(p0, 0);
        emitted_audio += super::wall_clock_audio_needed(p0, fps, sample_rate, emitted_audio);

        // 2. Dos frames llegando en el mismo milisegundo -> monotonicidad estricta (+1 ms).
        let p1 = super::next_wall_clock_pts_ms(1, 0, last_pts);
        assert_eq!(p1, 1);
        last_pts = p1;

        // 3. 10 segundos corriendo ligeramente lento (~58 fps = 17.24 ms/frame) + corte DXGI de 2.5 s.
        for i in 2..=600u32 {
            let simulated_ms = if i < 300 {
                (u64::from(i) * 1724) / 100
            } else {
                (u64::from(i) * 1724) / 100 + 2_500
            };
            let pts = super::next_wall_clock_pts_ms(i, simulated_ms, last_pts);
            assert!(pts > last_pts, "video PTS must remain strictly monotonic");
            last_pts = pts;
            emitted_audio += super::wall_clock_audio_needed(pts, fps, sample_rate, emitted_audio);
        }

        // Al terminar, la línea de tiempo de audio (muestras emitidas / 48 kHz) debe coincidir
        // con el reloj de vídeo (dentro de 1 periodo de frame = 17 ms), 0 deriva acumulada.
        let audio_ms = (emitted_audio as u64 * 1000) / u64::from(sample_rate);
        let drift_ms = audio_ms.abs_diff(u64::from(last_pts));
        assert!(
            drift_ms <= 20,
            "A/V drift should stay <= 20 ms after jitter + 2.5s DXGI stall, got {drift_ms} ms (audio={audio_ms}, video={last_pts})"
        );
    }
}
