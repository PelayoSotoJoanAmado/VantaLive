// SPDX-License-Identifier: GPL-3.0-only
// Copyright © 2026 Miguel Ángel Durán (midudev). Additional terms under
// section 7 of the license (attribution, trademarks): see NOTICE.md.
//! Modelo de escenas/fuentes y rasterizador CPU 100 % seguro en Rust
//! (`tiny-skia` + `ttf-parser` + `resvg` + `image`) para overlays de Midulive
//! en Windows.
//!
//! Todos los buffers rasterizados se entregan en formato RGBA8 premultiplicado
//! (`premultiplied: true, is_bgra: false`) listos para subirse como capas de
//! imagen al compositor GPU Direct3D 11.

use ::platform::windows::capture::CaptureScaleMode;
use ::platform::windows::webview::{
    DEFAULT_WEB_HEIGHT, DEFAULT_WEB_WIDTH, sanitize_web_dimensions,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tiny_skia::{
    Color, FillRule, GradientStop, LineCap, LineJoin, LinearGradient, Paint, Path as SkiaPath,
    PathBuilder, Pixmap, Point, SpreadMode, Stroke, Transform,
};
use ttf_parser::{Face, OutlineBuilder};

// ─────────────────────────────────────────────────────────────────────────────
// 1. Modelo de escena, lienzo y fuentes (100 % Rust seguro)
// ─────────────────────────────────────────────────────────────────────────────

/// Identificador del lienzo de salida (horizontal 16:9 o vertical 9:16).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CanvasId {
    #[default]
    Horizontal,
    Vertical,
}

#[allow(dead_code)]
impl CanvasId {
    /// Relación de aspecto nominal del lienzo.
    pub const fn aspect_ratio(self) -> f32 {
        match self {
            Self::Horizontal => 16.0 / 9.0,
            Self::Vertical => 9.0 / 16.0,
        }
    }

    /// Resolución estándar de referencia del lienzo.
    pub const fn default_dimensions(self) -> (u32, u32) {
        match self {
            Self::Horizontal => (1920, 1080),
            Self::Vertical => (1080, 1920),
        }
    }
}

mod scale_mode_serde {
    use ::platform::windows::capture::CaptureScaleMode;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(mode: &CaptureScaleMode, s: S) -> Result<S::Ok, S::Error> {
        let label = match mode {
            CaptureScaleMode::Fit => "Fit",
            CaptureScaleMode::Fill => "Fill",
        };
        s.serialize_str(label)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<CaptureScaleMode, D::Error> {
        let s = String::deserialize(d)?;
        Ok(match s.as_str() {
            "Fill" => CaptureScaleMode::Fill,
            _ => CaptureScaleMode::Fit,
        })
    }
}

/// Transformación espacial y visual independiente por lienzo para una fuente.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LayerLayout {
    pub scale_x: f32,
    pub scale_y: f32,
    pub offset_x: f32,
    pub offset_y: f32,
    pub rotation: f32,
    pub corner_radius: f32,
    pub opacity: f32,
    #[serde(with = "scale_mode_serde")]
    pub mode: CaptureScaleMode,
    /// Recorte normalizado `[left, top, right, bottom]` en `0.0..=0.49` (Alt + arrastrar borde).
    #[serde(default)]
    pub crop: [f32; 4],
}

impl LayerLayout {
    pub const MIN_SCALE: f32 = 0.05;
    pub const MAX_SCALE: f32 = 3.0;
    pub const MAX_OFFSET: f32 = 1.5;
    pub const MAX_CORNER_RADIUS: f32 = 256.0;

    /// Construye un layout con escala uniforme y valores neutros por defecto.
    pub const fn uniform(
        scale: f32,
        offset_x: f32,
        offset_y: f32,
        corner_radius: f32,
        mode: CaptureScaleMode,
    ) -> Self {
        Self {
            scale_x: scale,
            scale_y: scale,
            offset_x,
            offset_y,
            rotation: 0.0,
            corner_radius,
            opacity: 1.0,
            mode,
            crop: [0.0; 4],
        }
    }

    /// Devuelve una copia con todos los valores finitos y acotados a rangos válidos.
    pub fn sanitized(self) -> Self {
        let clamp_scale = |v: f32| {
            if v.is_finite() {
                v.clamp(Self::MIN_SCALE, Self::MAX_SCALE)
            } else {
                1.0
            }
        };
        let clamp_offset = |v: f32| {
            if v.is_finite() {
                v.clamp(-Self::MAX_OFFSET, Self::MAX_OFFSET)
            } else {
                0.0
            }
        };
        Self {
            scale_x: clamp_scale(self.scale_x),
            scale_y: clamp_scale(self.scale_y),
            offset_x: clamp_offset(self.offset_x),
            offset_y: clamp_offset(self.offset_y),
            rotation: if self.rotation.is_finite() {
                self.rotation
            } else {
                0.0
            },
            corner_radius: if self.corner_radius.is_finite() {
                self.corner_radius.clamp(0.0, Self::MAX_CORNER_RADIUS)
            } else {
                0.0
            },
            opacity: if self.opacity.is_finite() {
                self.opacity.clamp(0.0, 1.0)
            } else {
                1.0
            },
            mode: self.mode,
            crop: ::platform::windows::compositor::sanitize_crop(self.crop),
        }
    }

    /// Restablece el layout a su estado neutro por defecto.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

impl Default for LayerLayout {
    fn default() -> Self {
        Self {
            scale_x: 1.0,
            scale_y: 1.0,
            offset_x: 0.0,
            offset_y: 0.0,
            rotation: 0.0,
            corner_radius: 0.0,
            opacity: 1.0,
            mode: CaptureScaleMode::Fit,
            crop: [0.0; 4],
        }
    }
}

/// Preset curado de fondo degradado para el estudio.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BackgroundPreset {
    pub name: &'static str,
    pub top_left: [f32; 4],
    pub bottom_right: [f32; 4],
    pub angle_rad: f32,
}

/// Colección de fondos oscuros de estudio listos para usar.
pub const BACKGROUND_PRESETS: &[BackgroundPreset] = &[
    BackgroundPreset {
        name: "Midnight Purple",
        top_left: [0.098, 0.067, 0.212, 1.0],
        bottom_right: [0.039, 0.043, 0.086, 1.0],
        angle_rad: 0.785_398_2, // 45 deg
    },
    BackgroundPreset {
        name: "Deep Ocean",
        top_left: [0.039, 0.118, 0.216, 1.0],
        bottom_right: [0.027, 0.055, 0.102, 1.0],
        angle_rad: 0.698_131_7, // 40 deg
    },
    BackgroundPreset {
        name: "Carbon Slate",
        top_left: [0.118, 0.129, 0.165, 1.0],
        bottom_right: [0.051, 0.055, 0.075, 1.0],
        angle_rad: 0.785_398_2,
    },
    BackgroundPreset {
        name: "Ember Studio",
        top_left: [0.204, 0.075, 0.110, 1.0],
        bottom_right: [0.059, 0.039, 0.067, 1.0],
        angle_rad: 0.610_865_2, // 35 deg
    },
    BackgroundPreset {
        name: "Emerald Dark",
        top_left: [0.039, 0.157, 0.129, 1.0],
        bottom_right: [0.027, 0.059, 0.067, 1.0],
        angle_rad: 0.785_398_2,
    },
    BackgroundPreset {
        name: "Solid Obsidian",
        top_left: [0.051, 0.059, 0.078, 1.0],
        bottom_right: [0.051, 0.059, 0.078, 1.0],
        angle_rad: 0.0,
    },
];

/// Estilo de fondo degradado del lienzo.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BackgroundStyle {
    pub top_left: [f32; 4],
    pub bottom_right: [f32; 4],
    pub angle_rad: f32,
    pub preset_index: usize,
}

#[allow(dead_code)]
impl BackgroundStyle {
    /// Crea un `BackgroundStyle` a partir de uno de los presets curados.
    pub fn from_preset(index: usize) -> Self {
        let clamped = index % BACKGROUND_PRESETS.len();
        let preset = BACKGROUND_PRESETS[clamped];
        Self {
            top_left: preset.top_left,
            bottom_right: preset.bottom_right,
            angle_rad: preset.angle_rad,
            preset_index: clamped,
        }
    }

    /// Nombre legible del preset actual.
    pub fn preset_name(&self) -> &'static str {
        BACKGROUND_PRESETS
            .get(self.preset_index)
            .map(|p| p.name)
            .unwrap_or("Custom")
    }

    /// Avanza al siguiente preset de estudio.
    pub fn cycle_preset(&mut self) {
        *self = Self::from_preset(self.preset_index + 1);
    }
}

impl Default for BackgroundStyle {
    fn default() -> Self {
        Self::from_preset(0)
    }
}

/// Configuración de fuente de logotipo (SVG, PNG o JPEG; `None` usa el logo embebido).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LogoConfig {
    pub path: Option<PathBuf>,
}

/// Configuración de tarjeta de título / lower-third.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TitleConfig {
    pub heading: String,
    pub subtitle: String,
    pub show_live_badge: bool,
    pub accent_rgba: [u8; 4],
}

impl Default for TitleConfig {
    fn default() -> Self {
        Self {
            heading: "Building VantaLive for Windows".to_string(),
            subtitle: "Direct3D 11 + Rust + GPUI · Live coding".to_string(),
            show_live_badge: true,
            accent_rgba: [124, 108, 245, 255],
        }
    }
}

/// Elemento individual de la lista de tareas del directo.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecklistItem {
    pub text: String,
    pub done: bool,
}

/// Configuración de la tarjeta de checklist.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChecklistConfig {
    pub heading: String,
    pub items: Vec<ChecklistItem>,
}

impl Default for ChecklistConfig {
    fn default() -> Self {
        Self {
            heading: "TODAY'S STREAM".to_string(),
            items: vec![
                ChecklistItem {
                    text: "DXGI + D3D11 compositor".to_string(),
                    done: true,
                },
                ChecklistItem {
                    text: "Scene & overlay rasterizer".to_string(),
                    done: false,
                },
                ChecklistItem {
                    text: "Dual 16:9 + 9:16 layout".to_string(),
                    done: false,
                },
                ChecklistItem {
                    text: "H.264 + AAC live test".to_string(),
                    done: false,
                },
            ],
        }
    }
}

/// Mensaje individual del overlay de chat.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub author: String,
    pub color: [u8; 4],
    pub text: String,
}

/// Configuración de la tarjeta de chat en pantalla.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatConfig {
    pub heading: String,
    pub messages: Vec<ChatMessage>,
}

impl Default for ChatConfig {
    fn default() -> Self {
        Self {
            heading: "STREAM CHAT".to_string(),
            messages: vec![
                ChatMessage {
                    author: "midudev".to_string(),
                    color: [167, 139, 250, 255],
                    text: "Welcome to the Windows port stream!".to_string(),
                },
                ChatMessage {
                    author: "fer_dev".to_string(),
                    color: [56, 189, 248, 255],
                    text: "60fps D3D11 compositor looks super crisp".to_string(),
                },
                ChatMessage {
                    author: "ana_rs".to_string(),
                    color: [52, 211, 153, 255],
                    text: "Zero unsafe in src/ is awesome!".to_string(),
                },
                ChatMessage {
                    author: "carlos_ui".to_string(),
                    color: [251, 191, 36, 255],
                    text: "Love the dual vertical layout preview".to_string(),
                },
            ],
        }
    }
}

/// Tipo y configuración específica de cada fuente de una escena.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum SourceKind {
    Background(BackgroundStyle),
    Display { display_index: u32 },
    Window { hwnd_id: u64, title: String },
    Camera { device_id: String, name: String },
    Web { url: String, width: u32, height: u32 },
    Logo(LogoConfig),
    Title(TitleConfig),
    Checklist(ChecklistConfig),
    Chat(ChatConfig),
}

impl SourceKind {
    /// Diseño por defecto propio de cada tipo de fuente para un lienzo dado.
    /// Evita que restablecer `Logo`, `Title`, `Checklist`, `Chat` o `Camera` los expanda a pantalla completa.
    pub fn default_layout(&self, canvas: CanvasId) -> LayerLayout {
        match (self, canvas) {
            (SourceKind::Background(_), _) => {
                LayerLayout::uniform(1.0, 0.0, 0.0, 0.0, CaptureScaleMode::Fill)
            }
            (SourceKind::Display { .. }, CanvasId::Horizontal) => {
                LayerLayout::uniform(1.0, 0.0, 0.0, 0.0, CaptureScaleMode::Fit)
            }
            (SourceKind::Display { .. }, CanvasId::Vertical) => {
                LayerLayout::uniform(0.94, 0.0, -0.10, 12.0, CaptureScaleMode::Fit)
            }
            (SourceKind::Window { .. }, CanvasId::Horizontal) => {
                LayerLayout::uniform(0.84, 0.0, 0.0, 12.0, CaptureScaleMode::Fit)
            }
            (SourceKind::Window { .. }, CanvasId::Vertical) => {
                LayerLayout::uniform(0.92, 0.0, -0.08, 12.0, CaptureScaleMode::Fit)
            }
            (SourceKind::Camera { .. }, CanvasId::Horizontal) => {
                LayerLayout::uniform(0.28, 0.70, 0.66, 20.0, CaptureScaleMode::Fit)
            }
            (SourceKind::Camera { .. }, CanvasId::Vertical) => {
                LayerLayout::uniform(0.36, 0.56, 0.68, 20.0, CaptureScaleMode::Fit)
            }
            (SourceKind::Web { .. }, CanvasId::Horizontal) => {
                LayerLayout::uniform(0.55, 0.0, 0.0, 12.0, CaptureScaleMode::Fit)
            }
            (SourceKind::Web { .. }, CanvasId::Vertical) => {
                LayerLayout::uniform(0.84, 0.0, -0.04, 12.0, CaptureScaleMode::Fit)
            }
            (SourceKind::Logo(_), CanvasId::Horizontal) => {
                LayerLayout::uniform(0.11, -0.84, -0.80, 16.0, CaptureScaleMode::Fit)
            }
            (SourceKind::Logo(_), CanvasId::Vertical) => {
                LayerLayout::uniform(0.14, -0.76, -0.84, 16.0, CaptureScaleMode::Fit)
            }
            (SourceKind::Title(_), CanvasId::Horizontal) => {
                LayerLayout::uniform(0.42, -0.46, 0.80, 14.0, CaptureScaleMode::Fit)
            }
            (SourceKind::Title(_), CanvasId::Vertical) => {
                LayerLayout::uniform(0.84, 0.0, 0.82, 14.0, CaptureScaleMode::Fit)
            }
            (SourceKind::Checklist(_), CanvasId::Horizontal) => {
                LayerLayout::uniform(0.28, 0.74, -0.54, 14.0, CaptureScaleMode::Fit)
            }
            (SourceKind::Checklist(_), CanvasId::Vertical) => {
                LayerLayout::uniform(0.46, -0.46, 0.46, 14.0, CaptureScaleMode::Fit)
            }
            (SourceKind::Chat(_), CanvasId::Horizontal) => {
                LayerLayout::uniform(0.28, 0.74, 0.44, 14.0, CaptureScaleMode::Fit)
            }
            (SourceKind::Chat(_), CanvasId::Vertical) => {
                LayerLayout::uniform(0.46, 0.46, 0.46, 14.0, CaptureScaleMode::Fit)
            }
        }
    }
}

/// Preajuste rápido para crear nuevas fuentes desde la interfaz.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourcePreset {
    Background,
    Display,
    Window,
    Camera,
    Web,
    Logo,
    Title,
    Checklist,
    Chat,
}

/// Buffer CPU rasterizado listo para subirse como textura GPU.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RasterBuffer {
    pub version: u64,
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    pub premultiplied: bool,
    pub is_bgra: bool,
}

/// Elemento individual dentro de la lista **SOURCES** de una escena.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SourceItem {
    pub id: u64,
    pub name: String,
    pub kind: SourceKind,
    pub visible: bool,
    pub locked: bool,
    #[serde(default)]
    pub layout_h: LayerLayout,
    #[serde(default)]
    pub layout_v: LayerLayout,
    #[serde(default = "default_content_version")]
    pub content_version: u64,
    #[serde(skip)]
    pub cached_raster: Option<RasterBuffer>,
}

fn default_content_version() -> u64 {
    1
}

impl SourceItem {
    /// Obtiene el layout correspondiente al lienzo indicado.
    pub fn layout(&self, canvas: CanvasId) -> LayerLayout {
        match canvas {
            CanvasId::Horizontal => self.layout_h,
            CanvasId::Vertical => self.layout_v,
        }
    }

    /// Acceso mutable al layout del lienzo indicado.
    pub fn layout_mut(&mut self, canvas: CanvasId) -> &mut LayerLayout {
        match canvas {
            CanvasId::Horizontal => &mut self.layout_h,
            CanvasId::Vertical => &mut self.layout_v,
        }
    }

    /// Marca el contenido visual como modificado para invalidar la caché CPU/GPU.
    pub fn mark_dirty(&mut self) {
        self.content_version = self.content_version.wrapping_add(1).max(1);
    }

    /// Indica si esta fuente se rasteriza en CPU a un `RasterBuffer`.
    pub fn is_raster_overlay(&self) -> bool {
        matches!(
            self.kind,
            SourceKind::Logo(_)
                | SourceKind::Title(_)
                | SourceKind::Checklist(_)
                | SourceKind::Chat(_)
        )
    }

    /// Re-rasteriza la fuente sólo si es un overlay y su caché falta o está obsoleta.
    pub fn ensure_raster_fresh(&mut self) {
        if !self.is_raster_overlay() {
            return;
        }
        let needs_update = match &self.cached_raster {
            Some(buf) => buf.version != self.content_version,
            None => true,
        };
        if !needs_update {
            return;
        }
        let mut buf = match &self.kind {
            SourceKind::Logo(cfg) => rasterize_logo(cfg),
            SourceKind::Title(cfg) => rasterize_title(cfg),
            SourceKind::Checklist(cfg) => rasterize_checklist(cfg),
            SourceKind::Chat(cfg) => rasterize_chat(cfg),
            SourceKind::Background(_)
            | SourceKind::Display { .. }
            | SourceKind::Window { .. }
            | SourceKind::Camera { .. }
            | SourceKind::Web { .. } => return,
        };
        buf.version = self.content_version;
        self.cached_raster = Some(buf);
    }
}

/// Escena compuesta por una pila ordenada de fuentes.
///
/// Convención de orden: `sources[0]` es la capa más frontal (arriba en la lista
/// **SOURCES** de la UI) y `sources.last()` es la capa del fondo (`Background`).
/// Para dibujar en GPU de atrás hacia adelante, iterar `scene.draw_order()`
/// (`sources.iter().rev()`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Scene {
    pub id: u64,
    pub name: String,
    pub sources: Vec<SourceItem>,
}

impl Scene {
    /// Busca una fuente por `id`.
    pub fn source(&self, id: u64) -> Option<&SourceItem> {
        self.sources.iter().find(|s| s.id == id)
    }

    /// Busca una fuente mutable por `id`.
    pub fn source_mut(&mut self, id: u64) -> Option<&mut SourceItem> {
        self.sources.iter_mut().find(|s| s.id == id)
    }

    /// Iterador en orden de composición GPU (de atrás hacia adelante).
    pub fn draw_order(&self) -> impl Iterator<Item = &SourceItem> {
        self.sources.iter().rev()
    }
}

/// Gestor completo de escenas y fuentes del estudio.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SceneManager {
    pub scenes: Vec<Scene>,
    #[serde(default)]
    pub active_scene: usize,
    #[serde(default)]
    pub selected_source_id: Option<u64>,
    #[serde(default = "default_next_id")]
    next_scene_id: u64,
    #[serde(default = "default_next_id")]
    next_source_id: u64,
}

fn default_next_id() -> u64 {
    1
}

/// Estado persistido de escenas de Windows (`windows-scenes.json`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PersistedWindowsScenes {
    #[serde(default)]
    pub show_vertical: bool,
    pub manager: SceneManager,
}

impl SceneManager {
    /// Sanitiza rangos, recalcula contadores de ID y regenera overlays tras cargar de disco.
    pub fn sanitize_after_load(&mut self, fallback_display_index: u32) {
        if self.scenes.is_empty() {
            *self = Self::default_coding(fallback_display_index);
            return;
        }
        self.active_scene = self.active_scene.min(self.scenes.len().saturating_sub(1));
        let mut max_scene_id = 0u64;
        let mut max_source_id = 0u64;
        for scene in &mut self.scenes {
            max_scene_id = max_scene_id.max(scene.id);
            for src in &mut scene.sources {
                max_source_id = max_source_id.max(src.id);
                src.layout_h = src.layout_h.sanitized();
                src.layout_v = src.layout_v.sanitized();
                if let SourceKind::Web { width, height, .. } = &mut src.kind {
                    let (w, h) = sanitize_web_dimensions(*width, *height);
                    *width = w;
                    *height = h;
                }
                src.content_version = src.content_version.max(1);
                src.cached_raster = None;
                src.ensure_raster_fresh();
            }
        }
        self.next_scene_id = self.next_scene_id.max(max_scene_id.saturating_add(1));
        self.next_source_id = self.next_source_id.max(max_source_id.saturating_add(1));
        let valid_selected = self
            .selected_source_id
            .is_some_and(|id| self.active_scene().source(id).is_some());
        if !valid_selected {
            self.selected_source_id = self
                .active_scene()
                .sources
                .iter()
                .find(|s| !matches!(s.kind, SourceKind::Background(_)))
                .or_else(|| self.active_scene().sources.first())
                .map(|s| s.id);
        }
    }
}

impl PersistedWindowsScenes {
    /// Guarda atómicamente las escenas en `path` (`.tmp` → `rename`).
    pub fn save_to_path(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create_dir_all({}) failed: {e}", parent.display()))?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| format!("serialize windows scenes failed: {e}"))?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json)
            .map_err(|e| format!("write({}) failed: {e}", tmp.display()))?;
        // En Windows `rename` falla si el destino existe en algunas versiones/FS; eliminamos primero si hace falta.
        if let Err(rename_err) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(path);
            std::fs::rename(&tmp, path)
                .map_err(|e| format!("rename({} -> {}) failed: {rename_err} / {e}", tmp.display(), path.display()))?;
        }
        Ok(())
    }

    /// Carga y sanitiza las escenas guardadas desde `path`.
    pub fn load_from_path(path: &Path, fallback_display_index: u32) -> Option<Self> {
        let raw = std::fs::read_to_string(path).ok()?;
        let mut parsed: Self = match serde_json::from_str(&raw) {
            Ok(p) => p,
            Err(err) => {
                log::warn!("Could not parse persisted scenes ({}): {err}", path.display());
                return None;
            }
        };
        parsed.manager.sanitize_after_load(fallback_display_index);
        Some(parsed)
    }
}

impl SceneManager {
    /// Crea la configuración inicial **"Coding"** con las 6 fuentes clásicas de
    /// Midulive (`Chat`, `Checklist`, `Title`, `Logo`, `Code editor`, `Background`)
    /// y layouts balanceados sin solapamientos para 16:9 y 9:16.
    pub fn default_coding(display_index: u32) -> Self {
        let mut mgr = Self {
            scenes: Vec::new(),
            active_scene: 0,
            selected_source_id: None,
            next_scene_id: 1,
            next_source_id: 1,
        };
        let scene = mgr.build_coding_scene("Coding", display_index);
        let default_selected = scene
            .sources
            .iter()
            .find(|s| matches!(s.kind, SourceKind::Display { .. }))
            .or_else(|| scene.sources.first())
            .map(|s| s.id);
        mgr.scenes.push(scene);
        mgr.active_scene = 0;
        mgr.selected_source_id = default_selected;
        mgr
    }

    fn alloc_scene_id(&mut self) -> u64 {
        let id = self.next_scene_id;
        self.next_scene_id += 1;
        id
    }

    fn alloc_source_id(&mut self) -> u64 {
        let id = self.next_source_id;
        self.next_source_id += 1;
        id
    }

    fn make_source(
        &mut self,
        name: impl Into<String>,
        kind: SourceKind,
        layout_h: LayerLayout,
        layout_v: LayerLayout,
    ) -> SourceItem {
        SourceItem {
            id: self.alloc_source_id(),
            name: name.into(),
            kind,
            visible: true,
            locked: false,
            layout_h: layout_h.sanitized(),
            layout_v: layout_v.sanitized(),
            content_version: 1,
            cached_raster: None,
        }
    }

    fn build_coding_scene(&mut self, name: impl Into<String>, display_index: u32) -> Scene {
        let chat = self.make_source(
            "Chat",
            SourceKind::Chat(ChatConfig::default()),
            LayerLayout::uniform(0.28, 0.74, 0.44, 14.0, CaptureScaleMode::Fit),
            LayerLayout::uniform(0.46, 0.46, 0.46, 14.0, CaptureScaleMode::Fit),
        );
        let checklist = self.make_source(
            "Checklist",
            SourceKind::Checklist(ChecklistConfig::default()),
            LayerLayout::uniform(0.28, 0.74, -0.54, 14.0, CaptureScaleMode::Fit),
            LayerLayout::uniform(0.46, -0.46, 0.46, 14.0, CaptureScaleMode::Fit),
        );
        let title = self.make_source(
            "Title",
            SourceKind::Title(TitleConfig::default()),
            LayerLayout::uniform(0.42, -0.46, 0.80, 14.0, CaptureScaleMode::Fit),
            LayerLayout::uniform(0.84, 0.0, 0.82, 14.0, CaptureScaleMode::Fit),
        );
        let logo = self.make_source(
            "Logo",
            SourceKind::Logo(LogoConfig::default()),
            LayerLayout::uniform(0.11, -0.84, -0.80, 16.0, CaptureScaleMode::Fit),
            LayerLayout::uniform(0.14, -0.76, -0.84, 16.0, CaptureScaleMode::Fit),
        );
        let code_editor = self.make_source(
            "Display",
            SourceKind::Display { display_index },
            LayerLayout::uniform(0.88, -0.06, -0.02, 14.0, CaptureScaleMode::Fit),
            LayerLayout::uniform(0.94, 0.0, -0.10, 12.0, CaptureScaleMode::Fit),
        );
        let background = self.make_source(
            "Background",
            SourceKind::Background(BackgroundStyle::default()),
            LayerLayout::uniform(1.0, 0.0, 0.0, 0.0, CaptureScaleMode::Fill),
            LayerLayout::uniform(1.0, 0.0, 0.0, 0.0, CaptureScaleMode::Fill),
        );

        Scene {
            id: self.alloc_scene_id(),
            name: name.into(),
            sources: vec![chat, checklist, title, logo, code_editor, background],
        }
    }

    /// Referencia a la escena activa actual.
    pub fn active_scene(&self) -> &Scene {
        &self.scenes[self.active_scene]
    }

    /// Referencia mutable a la escena activa actual.
    pub fn active_scene_mut(&mut self) -> &mut Scene {
        &mut self.scenes[self.active_scene]
    }

    /// Crea una nueva escena con fondo y captura de pantalla, la activa y devuelve su índice.
    pub fn create_scene(&mut self, name: impl Into<String>, display_index: u32) -> usize {
        let raw_name = name.into();
        let trimmed = raw_name.trim();
        let scene_name = if trimmed.is_empty() {
            format!("Scene {}", self.scenes.len() + 1)
        } else {
            trimmed.to_string()
        };

        let display = self.make_source(
            "Display",
            SourceKind::Display { display_index },
            LayerLayout::uniform(0.92, 0.0, 0.0, 12.0, CaptureScaleMode::Fit),
            LayerLayout::uniform(0.94, 0.0, 0.0, 12.0, CaptureScaleMode::Fit),
        );
        let background = self.make_source(
            "Background",
            SourceKind::Background(BackgroundStyle::default()),
            LayerLayout::uniform(1.0, 0.0, 0.0, 0.0, CaptureScaleMode::Fill),
            LayerLayout::uniform(1.0, 0.0, 0.0, 0.0, CaptureScaleMode::Fill),
        );
        let selected = Some(display.id);
        let scene = Scene {
            id: self.alloc_scene_id(),
            name: scene_name,
            sources: vec![display, background],
        };
        self.scenes.push(scene);
        self.active_scene = self.scenes.len() - 1;
        self.selected_source_id = selected;
        self.active_scene
    }

    /// Cambia la escena activa por índice.
    pub fn select_scene(&mut self, index: usize) -> bool {
        if index >= self.scenes.len() {
            return false;
        }
        self.active_scene = index;
        let current_valid = self.selected_source_id.is_some_and(|id| {
            self.scenes[index].sources.iter().any(|s| s.id == id)
        });
        if !current_valid {
            self.selected_source_id = self.scenes[index].sources.first().map(|s| s.id);
        }
        true
    }

    /// Duplica la escena activa asignando nuevos IDs a la escena y sus fuentes,
    /// la selecciona y devuelve el nuevo índice.
    pub fn duplicate_active_scene(&mut self) -> usize {
        let base_name = self.scenes[self.active_scene].name.clone();
        let cloned_sources = self.scenes[self.active_scene].sources.clone();
        let mut new_sources = Vec::with_capacity(cloned_sources.len());
        for mut src in cloned_sources {
            src.id = self.alloc_source_id();
            new_sources.push(src);
        }
        let selected = new_sources.first().map(|s| s.id);
        let scene = Scene {
            id: self.alloc_scene_id(),
            name: format!("{base_name} (Copy)"),
            sources: new_sources,
        };
        let insert_idx = self.active_scene + 1;
        self.scenes.insert(insert_idx, scene);
        self.active_scene = insert_idx;
        self.selected_source_id = selected;
        insert_idx
    }

    /// Renombra la escena activa. Rechaza nombres vacíos o solo espacios.
    pub fn rename_active_scene(&mut self, new_name: impl Into<String>) -> bool {
        let raw = new_name.into();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return false;
        }
        self.scenes[self.active_scene].name = trimmed.to_string();
        true
    }

    /// Elimina la escena activa. Conserva siempre al menos una escena.
    pub fn delete_active_scene(&mut self) -> bool {
        if self.scenes.len() <= 1 {
            return false;
        }
        self.scenes.remove(self.active_scene);
        if self.active_scene >= self.scenes.len() {
            self.active_scene = self.scenes.len() - 1;
        }
        self.selected_source_id = self.scenes[self.active_scene].sources.first().map(|s| s.id);
        true
    }

    /// Añade una fuente a la escena activa y devuelve su `id`.
    pub fn add_source(&mut self, kind_preset: SourcePreset, display_index: u32) -> u64 {
        let (name, kind, layout_h, layout_v, insert_at_back) = match kind_preset {
            SourcePreset::Background => (
                "Background",
                SourceKind::Background(BackgroundStyle::default()),
                LayerLayout::uniform(1.0, 0.0, 0.0, 0.0, CaptureScaleMode::Fill),
                LayerLayout::uniform(1.0, 0.0, 0.0, 0.0, CaptureScaleMode::Fill),
                true,
            ),
            SourcePreset::Display => (
                "Display",
                SourceKind::Display { display_index },
                LayerLayout::uniform(0.88, 0.0, 0.0, 12.0, CaptureScaleMode::Fit),
                LayerLayout::uniform(0.92, 0.0, 0.0, 12.0, CaptureScaleMode::Fit),
                false,
            ),
            SourcePreset::Window => {
                let kind = SourceKind::Window {
                    hwnd_id: 0,
                    title: String::new(),
                };
                let lh = kind.default_layout(CanvasId::Horizontal);
                let lv = kind.default_layout(CanvasId::Vertical);
                ("Window", kind, lh, lv, false)
            }
            SourcePreset::Camera => {
                let kind = SourceKind::Camera {
                    device_id: String::new(),
                    name: String::new(),
                };
                let lh = kind.default_layout(CanvasId::Horizontal);
                let lv = kind.default_layout(CanvasId::Vertical);
                ("Camera", kind, lh, lv, false)
            }
            SourcePreset::Web => {
                let kind = SourceKind::Web {
                    url: String::new(),
                    width: DEFAULT_WEB_WIDTH,
                    height: DEFAULT_WEB_HEIGHT,
                };
                let lh = kind.default_layout(CanvasId::Horizontal);
                let lv = kind.default_layout(CanvasId::Vertical);
                ("Web", kind, lh, lv, false)
            }
            SourcePreset::Logo => (
                "Logo",
                SourceKind::Logo(LogoConfig::default()),
                LayerLayout::uniform(0.11, -0.82, -0.78, 16.0, CaptureScaleMode::Fit),
                LayerLayout::uniform(0.14, -0.74, -0.82, 16.0, CaptureScaleMode::Fit),
                false,
            ),
            SourcePreset::Title => (
                "Title",
                SourceKind::Title(TitleConfig::default()),
                LayerLayout::uniform(0.42, -0.44, 0.78, 14.0, CaptureScaleMode::Fit),
                LayerLayout::uniform(0.84, 0.0, 0.80, 14.0, CaptureScaleMode::Fit),
                false,
            ),
            SourcePreset::Checklist => (
                "Checklist",
                SourceKind::Checklist(ChecklistConfig::default()),
                LayerLayout::uniform(0.28, 0.74, -0.52, 14.0, CaptureScaleMode::Fit),
                LayerLayout::uniform(0.46, -0.46, 0.44, 14.0, CaptureScaleMode::Fit),
                false,
            ),
            SourcePreset::Chat => (
                "Chat",
                SourceKind::Chat(ChatConfig::default()),
                LayerLayout::uniform(0.28, 0.74, 0.44, 14.0, CaptureScaleMode::Fit),
                LayerLayout::uniform(0.46, 0.46, 0.44, 14.0, CaptureScaleMode::Fit),
                false,
            ),
        };

        let item = self.make_source(name, kind, layout_h, layout_v);
        let id = item.id;
        let sources = &mut self.scenes[self.active_scene].sources;
        if insert_at_back {
            sources.push(item);
        } else {
            sources.insert(0, item);
        }
        self.selected_source_id = Some(id);
        id
    }

    /// Elimina una fuente de la escena activa por `id`.
    pub fn remove_source(&mut self, id: u64) -> bool {
        let sources = &mut self.scenes[self.active_scene].sources;
        let Some(pos) = sources.iter().position(|s| s.id == id) else {
            return false;
        };
        sources.remove(pos);
        if self.selected_source_id == Some(id) {
            self.selected_source_id = sources
                .get(pos)
                .or_else(|| sources.last())
                .map(|s| s.id);
        }
        true
    }

    /// Alterna la visibilidad de una fuente en la escena activa.
    pub fn toggle_source_visible(&mut self, id: u64) -> bool {
        let Some(src) = self.scenes[self.active_scene].source_mut(id) else {
            return false;
        };
        src.visible = !src.visible;
        true
    }

    /// Alterna el bloqueo de edición de una fuente en la escena activa.
    pub fn toggle_source_locked(&mut self, id: u64) -> bool {
        let Some(src) = self.scenes[self.active_scene].source_mut(id) else {
            return false;
        };
        src.locked = !src.locked;
        true
    }

    /// Sube una fuente en la lista (hacia `sources[0]`, más al frente).
    pub fn move_source_up(&mut self, id: u64) -> bool {
        let sources = &mut self.scenes[self.active_scene].sources;
        let Some(pos) = sources.iter().position(|s| s.id == id) else {
            return false;
        };
        if pos == 0 {
            return false;
        }
        sources.swap(pos, pos - 1);
        true
    }

    /// Baja una fuente en la lista (hacia el final, más al fondo).
    pub fn move_source_down(&mut self, id: u64) -> bool {
        let sources = &mut self.scenes[self.active_scene].sources;
        let Some(pos) = sources.iter().position(|s| s.id == id) else {
            return false;
        };
        if pos + 1 >= sources.len() {
            return false;
        }
        sources.swap(pos, pos + 1);
        true
    }

    /// Mueve una fuente al frente de toda la escena (`sources[0]`).
    pub fn bring_source_to_front(&mut self, id: u64) -> bool {
        let sources = &mut self.scenes[self.active_scene].sources;
        let Some(pos) = sources.iter().position(|s| s.id == id) else {
            return false;
        };
        if pos == 0 {
            return false;
        }
        let item = sources.remove(pos);
        sources.insert(0, item);
        true
    }

    /// Envía una fuente al fondo de la escena (justo encima de `Background` si existe,
    /// o al final de la lista si la propia fuente es `Background` o no hay fondo).
    pub fn send_source_to_back(&mut self, id: u64) -> bool {
        let sources = &mut self.scenes[self.active_scene].sources;
        let Some(pos) = sources.iter().position(|s| s.id == id) else {
            return false;
        };
        let is_bg = matches!(sources[pos].kind, SourceKind::Background(_));
        let item = sources.remove(pos);
        let target = if is_bg {
            sources.len()
        } else {
            sources
                .iter()
                .position(|s| matches!(s.kind, SourceKind::Background(_)))
                .unwrap_or(sources.len())
        };
        if target == pos {
            sources.insert(pos, item);
            return false;
        }
        sources.insert(target, item);
        true
    }

    /// Acceso mutable al layout de una fuente para el lienzo dado.
    pub fn layout_mut(&mut self, id: u64, canvas: CanvasId) -> Option<&mut LayerLayout> {
        self.scenes[self.active_scene]
            .source_mut(id)
            .map(|s| s.layout_mut(canvas))
    }

    /// Garantiza que todos los overlays de la escena activa tengan su
    /// `cached_raster` actualizado con su `content_version`.
    pub fn ensure_rasters_fresh(&mut self) {
        for source in &mut self.scenes[self.active_scene].sources {
            source.ensure_raster_fresh();
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 2. Rasterizadores de overlays (Logo, Title, Checklist, Chat)
// ─────────────────────────────────────────────────────────────────────────────

const MAX_LOGO_DIM: u32 = 512;

/// SVG embebido por defecto de VantaLive (`resources/icons/vantalive.svg`).
const DEFAULT_LOGO_SVG: &str = include_str!("../resources/icons/vantalive.svg");

/// Rasteriza el ícono propio de VantaLive (`resources/icons/vantalive.svg`) a RGBA8
/// recto (sin premultiplicar) de `size × size` para la bandeja del sistema y `.ico`.
pub fn rasterize_val_live_icon_rgba(size: u32) -> Option<(Vec<u8>, u32, u32)> {
    let dim = size.clamp(16, 256);
    let mut buf = rasterize_svg_bytes(DEFAULT_LOGO_SVG.as_bytes(), dim)?;
    // `tiny-skia` entrega RGBA premultiplicado; convertimos a RGBA straight para Win32/PNG.
    for px in buf.pixels.chunks_exact_mut(4) {
        let a = px[3] as u32;
        if a > 0 && a < 255 {
            px[0] = ((px[0] as u32 * 255 + a / 2) / a).min(255) as u8;
            px[1] = ((px[1] as u32 * 255 + a / 2) / a).min(255) as u8;
            px[2] = ((px[2] as u32 * 255 + a / 2) / a).min(255) as u8;
        }
    }
    Some((buf.pixels, buf.width, buf.height))
}

/// Rasteriza un logotipo desde SVG/PNG/JPEG o el ícono propio embebido de VantaLive.
pub fn rasterize_logo(cfg: &LogoConfig) -> RasterBuffer {
    if let Some(path) = &cfg.path {
        if let Some(buf) = try_rasterize_logo_path(path) {
            return buf;
        }
    }
    rasterize_svg_bytes(DEFAULT_LOGO_SVG.as_bytes(), 160)
        .unwrap_or_else(fallback_solid_logo)
}

fn try_rasterize_logo_path(path: &Path) -> Option<RasterBuffer> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    if ext == "svg" {
        let data = std::fs::read(path).ok()?;
        return rasterize_svg_bytes(&data, MAX_LOGO_DIM);
    }

    let img = image::open(path).ok()?;
    let img = if img.width() > MAX_LOGO_DIM || img.height() > MAX_LOGO_DIM {
        img.resize(
            MAX_LOGO_DIM,
            MAX_LOGO_DIM,
            image::imageops::FilterType::Lanczos3,
        )
    } else {
        img
    };
    let rgba = img.to_rgba8();
    let width = rgba.width().max(1);
    let height = rgba.height().max(1);
    let mut pixels = rgba.into_raw();
    premultiply_rgba_in_place(&mut pixels);
    Some(RasterBuffer {
        version: 0,
        width,
        height,
        pixels,
        premultiplied: true,
        is_bgra: false,
    })
}

fn rasterize_svg_bytes(data: &[u8], max_dim: u32) -> Option<RasterBuffer> {
    let opt = resvg::usvg::Options::default();
    let tree = resvg::usvg::Tree::from_data(data, &opt).ok()?;
    let svg_size = tree.size();
    let src_w = svg_size.width().max(1.0);
    let src_h = svg_size.height().max(1.0);
    let max_f = max_dim.max(1) as f32;
    let scale = if src_w > max_f || src_h > max_f {
        (max_f / src_w).min(max_f / src_h)
    } else {
        1.0
    };
    let dst_w = (src_w * scale).round().clamp(1.0, max_f) as u32;
    let dst_h = (src_h * scale).round().clamp(1.0, max_f) as u32;
    let mut pixmap = Pixmap::new(dst_w, dst_h)?;
    let sx = dst_w as f32 / src_w;
    let sy = dst_h as f32 / src_h;
    resvg::render(&tree, Transform::from_scale(sx, sy), &mut pixmap.as_mut());
    Some(pixmap_to_buffer(pixmap))
}

fn fallback_solid_logo() -> RasterBuffer {
    let mut pixmap = Pixmap::new(160, 160).expect("160x160 pixmap");
    fill_rounded_rect(
        &mut pixmap,
        8.0,
        8.0,
        144.0,
        144.0,
        30.0,
        [34, 25, 74, 255],
    );
    pixmap_to_buffer(pixmap)
}

fn premultiply_rgba_in_place(pixels: &mut [u8]) {
    for px in pixels.chunks_exact_mut(4) {
        let a = px[3] as u16;
        if a == 255 {
            continue;
        }
        if a == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
            continue;
        }
        px[0] = ((px[0] as u16 * a + 127) / 255) as u8;
        px[1] = ((px[1] as u16 * a + 127) / 255) as u8;
        px[2] = ((px[2] as u16 * a + 127) / 255) as u8;
    }
}

fn pixmap_to_buffer(pixmap: Pixmap) -> RasterBuffer {
    let width = pixmap.width();
    let height = pixmap.height();
    RasterBuffer {
        version: 0,
        width,
        height,
        pixels: pixmap.take(),
        premultiplied: true,
        is_bgra: false,
    }
}

/// Rasteriza la tarjeta de título (lower-third) con barra de acento e insignia opcional `● LIVE`.
pub fn rasterize_title(cfg: &TitleConfig) -> RasterBuffer {
    let width: u32 = 740;
    let height: u32 = 104;
    let mut pixmap = Pixmap::new(width, height).expect("title pixmap");

    // Tarjeta principal con degradado oscuro translúcido
    let card_x = 4.0;
    let card_y = 4.0;
    let card_w = width as f32 - 8.0;
    let card_h = height as f32 - 8.0;
    fill_rounded_rect_gradient(
        &mut pixmap,
        card_x,
        card_y,
        card_w,
        card_h,
        16.0,
        [15, 17, 28, 228],
        [24, 26, 44, 228],
    );
    stroke_rounded_rect(
        &mut pixmap,
        card_x + 0.75,
        card_y + 0.75,
        card_w - 1.5,
        card_h - 1.5,
        15.5,
        1.5,
        [255, 255, 255, 32],
    );

    // Barra vertical de acento izquierda
    fill_rounded_rect(
        &mut pixmap,
        18.0,
        18.0,
        6.0,
        card_h - 28.0,
        3.0,
        cfg.accent_rgba,
    );

    // Insignia opcional "● LIVE" en la esquina superior derecha
    let mut heading_max_w = card_w - 56.0;
    if cfg.show_live_badge {
        let badge_w = 84.0;
        let badge_h = 28.0;
        let badge_x = card_x + card_w - badge_w - 18.0;
        let badge_y = card_y + 18.0;
        fill_rounded_rect(
            &mut pixmap,
            badge_x,
            badge_y,
            badge_w,
            badge_h,
            14.0,
            [225, 29, 72, 238],
        );
        fill_circle(
            &mut pixmap,
            badge_x + 16.0,
            badge_y + badge_h * 0.5,
            4.5,
            [255, 255, 255, 255],
        );
        draw_text_weighted(
            &mut pixmap,
            "LIVE",
            badge_x + 28.0,
            badge_y + 19.0,
            14.0,
            OverlayFontWeight::SemiBold,
            [255, 255, 255, 255],
            Some(badge_w - 34.0),
        );
        heading_max_w -= badge_w + 18.0;
    }

    // Título principal y subtítulo
    draw_text_weighted(
        &mut pixmap,
        &cfg.heading,
        36.0,
        46.0,
        26.0,
        OverlayFontWeight::Bold,
        [248, 250, 252, 255],
        Some(heading_max_w.max(120.0)),
    );
    draw_text_weighted(
        &mut pixmap,
        &cfg.subtitle,
        36.0,
        78.0,
        16.5,
        OverlayFontWeight::Regular,
        [176, 185, 206, 255],
        Some(card_w - 56.0),
    );

    pixmap_to_buffer(pixmap)
}

/// Rasteriza la tarjeta de checklist con checkboxes vectoriales y estado completado.
pub fn rasterize_checklist(cfg: &ChecklistConfig) -> RasterBuffer {
    let width: u32 = 360;
    let row_h = 42.0;
    let header_h = 56.0;
    let bottom_pad = 18.0;
    let item_count = cfg.items.len().max(1);
    let height = ((header_h + item_count as f32 * row_h + bottom_pad).round() as u32).clamp(140, 720);

    let mut pixmap = Pixmap::new(width, height).expect("checklist pixmap");

    let card_x = 4.0;
    let card_y = 4.0;
    let card_w = width as f32 - 8.0;
    let card_h = height as f32 - 8.0;

    fill_rounded_rect_gradient(
        &mut pixmap,
        card_x,
        card_y,
        card_w,
        card_h,
        16.0,
        [15, 17, 28, 224],
        [20, 22, 36, 224],
    );
    stroke_rounded_rect(
        &mut pixmap,
        card_x + 0.75,
        card_y + 0.75,
        card_w - 1.5,
        card_h - 1.5,
        15.5,
        1.5,
        [255, 255, 255, 28],
    );

    // Encabezado
    fill_circle(&mut pixmap, 26.0, 29.0, 4.5, [139, 92, 246, 255]);
    let heading_upper = cfg.heading.to_uppercase();
    draw_text_weighted(
        &mut pixmap,
        &heading_upper,
        39.0,
        34.0,
        14.0,
        OverlayFontWeight::SemiBold,
        [196, 181, 253, 255],
        Some(card_w - 54.0),
    );
    fill_rect(&mut pixmap, 18.0, 48.0, card_w - 28.0, 1.0, [255, 255, 255, 22]);

    // Filas de tareas
    let max_text_w = card_w - 70.0;
    for (idx, item) in cfg.items.iter().enumerate() {
        let row_top = header_h + idx as f32 * row_h;
        if row_top + row_h > height as f32 - 6.0 {
            break;
        }
        let box_x = 20.0;
        let box_y = row_top + 10.0;
        let box_s = 20.0;

        if item.done {
            fill_rounded_rect(
                &mut pixmap,
                box_x,
                box_y,
                box_s,
                box_s,
                5.5,
                [16, 185, 129, 255],
            );
            // Marca de verificación blanca
            let mut pb = PathBuilder::new();
            pb.move_to(box_x + 5.0, box_y + 10.5);
            pb.line_to(box_x + 8.8, box_y + 14.3);
            pb.line_to(box_x + 15.2, box_y + 6.2);
            if let Some(path) = pb.finish() {
                let mut paint = Paint::default();
                paint.set_color(Color::from_rgba8(255, 255, 255, 255));
                paint.anti_alias = true;
                let stroke = Stroke {
                    width: 2.3,
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    ..Stroke::default()
                };
                pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
            }
        } else {
            fill_rounded_rect(
                &mut pixmap,
                box_x,
                box_y,
                box_s,
                box_s,
                5.5,
                [255, 255, 255, 12],
            );
            stroke_rounded_rect(
                &mut pixmap,
                box_x + 0.75,
                box_y + 0.75,
                box_s - 1.5,
                box_s - 1.5,
                5.0,
                1.5,
                [148, 163, 184, 165],
            );
        }

        let text_color = if item.done {
            [148, 163, 184, 215]
        } else {
            [241, 245, 249, 255]
        };
        let baseline = row_top + 26.0;
        let drawn_w = draw_text(
            &mut pixmap,
            &item.text,
            50.0,
            baseline,
            16.0,
            false,
            text_color,
            Some(max_text_w),
        );
        if item.done && drawn_w > 2.0 {
            fill_rect(
                &mut pixmap,
                50.0,
                baseline - 5.0,
                drawn_w,
                1.2,
                [148, 163, 184, 150],
            );
        }
    }

    pixmap_to_buffer(pixmap)
}

/// Rasteriza la tarjeta de chat en directo con autores coloreados y ajuste de líneas.
pub fn rasterize_chat(cfg: &ChatConfig) -> RasterBuffer {
    let width: u32 = 360;
    let height: u32 = 320;
    let mut pixmap = Pixmap::new(width, height).expect("chat pixmap");

    let card_x = 4.0;
    let card_y = 4.0;
    let card_w = width as f32 - 8.0;
    let card_h = height as f32 - 8.0;

    fill_rounded_rect_gradient(
        &mut pixmap,
        card_x,
        card_y,
        card_w,
        card_h,
        16.0,
        [15, 17, 28, 224],
        [20, 22, 36, 224],
    );
    stroke_rounded_rect(
        &mut pixmap,
        card_x + 0.75,
        card_y + 0.75,
        card_w - 1.5,
        card_h - 1.5,
        15.5,
        1.5,
        [255, 255, 255, 28],
    );

    // Encabezado
    fill_circle(&mut pixmap, 26.0, 29.0, 4.5, [52, 211, 153, 255]);
    let heading_upper = cfg.heading.to_uppercase();
    draw_text_weighted(
        &mut pixmap,
        &heading_upper,
        39.0,
        34.0,
        14.0,
        OverlayFontWeight::SemiBold,
        [226, 232, 240, 235],
        Some(card_w - 54.0),
    );
    fill_rect(&mut pixmap, 18.0, 48.0, card_w - 28.0, 1.0, [255, 255, 255, 22]);

    let left_x = 20.0;
    let content_w = card_w - 36.0;
    let font_size = 14.5;
    let line_h = 20.0;
    let mut cursor_y = 74.0;
    let bottom_limit = height as f32 - 16.0;

    for msg in &cfg.messages {
        if cursor_y > bottom_limit {
            break;
        }
        let author_prefix = format!("{}: ", msg.author);
        let author_w = draw_text_weighted(
            &mut pixmap,
            &author_prefix,
            left_x,
            cursor_y,
            font_size,
            OverlayFontWeight::SemiBold,
            msg.color,
            Some(content_w * 0.55),
        );

        let first_line_w = (content_w - author_w).max(60.0);
        let lines = wrap_text(&msg.text, font_size, false, first_line_w, content_w);

        for (line_idx, line) in lines.iter().enumerate() {
            if cursor_y > bottom_limit {
                break;
            }
            let x = if line_idx == 0 {
                left_x + author_w
            } else {
                left_x
            };
            let max_w = if line_idx == 0 {
                first_line_w
            } else {
                content_w
            };
            draw_text(
                &mut pixmap,
                line,
                x,
                cursor_y,
                font_size,
                false,
                [241, 245, 249, 242],
                Some(max_w),
            );
            cursor_y += line_h;
        }
        cursor_y += 8.0;
    }

    pixmap_to_buffer(pixmap)
}

// ─────────────────────────────────────────────────────────────────────────────
// 3. Primitivas vectoriales sobre tiny-skia
// ─────────────────────────────────────────────────────────────────────────────

fn build_rounded_rect_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Option<SkiaPath> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = radius.clamp(0.0, (w * 0.5).min(h * 0.5));
    let k = 0.552_284_8 * r;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    if r > 0.0 {
        pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    }
    pb.line_to(x + w, y + h - r);
    if r > 0.0 {
        pb.cubic_to(
            x + w,
            y + h - r + k,
            x + w - r + k,
            y + h,
            x + w - r,
            y + h,
        );
    }
    pb.line_to(x + r, y + h);
    if r > 0.0 {
        pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    }
    pb.line_to(x, y + r);
    if r > 0.0 {
        pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    }
    pb.close();
    pb.finish()
}

fn fill_rect(pixmap: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, rgba: [u8; 4]) {
    if let Some(path) = build_rounded_rect_path(x, y, w, h, 0.0) {
        let mut paint = Paint::default();
        paint.set_color(Color::from_rgba8(rgba[0], rgba[1], rgba[2], rgba[3]));
        paint.anti_alias = true;
        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
}

fn fill_rounded_rect(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    rgba: [u8; 4],
) {
    if let Some(path) = build_rounded_rect_path(x, y, w, h, radius) {
        let mut paint = Paint::default();
        paint.set_color(Color::from_rgba8(rgba[0], rgba[1], rgba[2], rgba[3]));
        paint.anti_alias = true;
        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
}

#[allow(clippy::too_many_arguments)]
fn fill_rounded_rect_gradient(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    start_rgba: [u8; 4],
    end_rgba: [u8; 4],
) {
    let Some(path) = build_rounded_rect_path(x, y, w, h, radius) else {
        return;
    };
    let mut paint = Paint::default();
    paint.anti_alias = true;
    let stops = vec![
        GradientStop::new(
            0.0,
            Color::from_rgba8(start_rgba[0], start_rgba[1], start_rgba[2], start_rgba[3]),
        ),
        GradientStop::new(
            1.0,
            Color::from_rgba8(end_rgba[0], end_rgba[1], end_rgba[2], end_rgba[3]),
        ),
    ];
    if let Some(shader) = LinearGradient::new(
        Point::from_xy(x, y),
        Point::from_xy(x + w, y + h),
        stops,
        SpreadMode::Pad,
        Transform::identity(),
    ) {
        paint.shader = shader;
    } else {
        paint.set_color(Color::from_rgba8(
            start_rgba[0],
            start_rgba[1],
            start_rgba[2],
            start_rgba[3],
        ));
    }
    pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
}

#[allow(clippy::too_many_arguments)]
fn stroke_rounded_rect(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    stroke_width: f32,
    rgba: [u8; 4],
) {
    if let Some(path) = build_rounded_rect_path(x, y, w, h, radius) {
        let mut paint = Paint::default();
        paint.set_color(Color::from_rgba8(rgba[0], rgba[1], rgba[2], rgba[3]));
        paint.anti_alias = true;
        let stroke = Stroke {
            width: stroke_width,
            ..Stroke::default()
        };
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

fn fill_circle(pixmap: &mut Pixmap, cx: f32, cy: f32, r: f32, rgba: [u8; 4]) {
    if let Some(path) = PathBuilder::from_circle(cx, cy, r) {
        let mut paint = Paint::default();
        paint.set_color(Color::from_rgba8(rgba[0], rgba[1], rgba[2], rgba[3]));
        paint.anti_alias = true;
        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 4. Motor tipográfico TrueType (ttf-parser + tiny-skia) con fallback 5×7
// ─────────────────────────────────────────────────────────────────────────────

/// Fuentes tipográficas `Geist` oficiales (SIL OFL 1.1) incrustadas en el binario
/// para paridad visual 1:1 con Midulive en macOS tanto en GPUI como en overlays.
pub const GEIST_REGULAR_TTF: &[u8] = include_bytes!("../resources/fonts/Geist-Regular.ttf");
pub const GEIST_MEDIUM_TTF: &[u8] = include_bytes!("../resources/fonts/Geist-Medium.ttf");
pub const GEIST_SEMIBOLD_TTF: &[u8] = include_bytes!("../resources/fonts/Geist-SemiBold.ttf");
pub const GEIST_BOLD_TTF: &[u8] = include_bytes!("../resources/fonts/Geist-Bold.ttf");

/// Conjunto completo de pesos `Geist` listos para registrar en `cx.text_system().add_fonts(...)`.
pub const EMBEDDED_UI_FONTS: &[&[u8]] = &[
    GEIST_REGULAR_TTF,
    GEIST_MEDIUM_TTF,
    GEIST_SEMIBOLD_TTF,
    GEIST_BOLD_TTF,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OverlayFontWeight {
    Regular,
    SemiBold,
    Bold,
}

struct SystemFonts {
    regular: Option<Vec<u8>>,
    semibold: Option<Vec<u8>>,
    bold: Option<Vec<u8>>,
}

static SYSTEM_FONTS: OnceLock<SystemFonts> = OnceLock::new();

fn system_fonts() -> &'static SystemFonts {
    SYSTEM_FONTS.get_or_init(|| {
        let mut search_dirs: Vec<PathBuf> = Vec::new();
        if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
            search_dirs.push(PathBuf::from(local_app).join(r"Microsoft\Windows\Fonts"));
        }
        search_dirs.push(PathBuf::from(r"C:\Windows\Fonts"));

        let read_first = |filenames: &[&str]| -> Option<Vec<u8>> {
            for file in filenames {
                for dir in &search_dirs {
                    let path = dir.join(file);
                    if let Ok(bytes) = std::fs::read(&path)
                        && Face::parse(&bytes, 0).is_ok()
                    {
                        return Some(bytes);
                    }
                }
            }
            None
        };

        let regular = read_first(&[
            "Geist-Regular.ttf",
            "Inter-Regular.ttf",
            "InterVariable.ttf",
            "SegUIVar.ttf",
            "segoeui.ttf",
            "arial.ttf",
            "calibri.ttf",
        ]);
        let semibold = read_first(&[
            "Geist-SemiBold.ttf",
            "Inter-SemiBold.ttf",
            "seguisb.ttf",
            "segoeuib.ttf",
            "arialbd.ttf",
        ]);
        let bold = read_first(&[
            "Geist-Bold.ttf",
            "Inter-Bold.ttf",
            "segoeuib.ttf",
            "seguisb.ttf",
            "arialbd.ttf",
            "calibrib.ttf",
        ]);
        SystemFonts {
            regular,
            semibold,
            bold,
        }
    })
}

fn font_bytes_weighted(weight: OverlayFontWeight) -> Option<&'static [u8]> {
    let embedded = match weight {
        OverlayFontWeight::Regular => GEIST_REGULAR_TTF,
        OverlayFontWeight::SemiBold => GEIST_SEMIBOLD_TTF,
        OverlayFontWeight::Bold => GEIST_BOLD_TTF,
    };
    if Face::parse(embedded, 0).is_ok() {
        return Some(embedded);
    }

    let fonts = system_fonts();
    match weight {
        OverlayFontWeight::Regular => fonts
            .regular
            .as_deref()
            .or(fonts.semibold.as_deref())
            .or(fonts.bold.as_deref()),
        OverlayFontWeight::SemiBold => fonts
            .semibold
            .as_deref()
            .or(fonts.bold.as_deref())
            .or(fonts.regular.as_deref()),
        OverlayFontWeight::Bold => fonts
            .bold
            .as_deref()
            .or(fonts.semibold.as_deref())
            .or(fonts.regular.as_deref()),
    }
}

fn font_bytes(bold: bool) -> Option<&'static [u8]> {
    font_bytes_weighted(if bold {
        OverlayFontWeight::Bold
    } else {
        OverlayFontWeight::Regular
    })
}

struct GlyphPathBuilder {
    pb: PathBuilder,
    origin_x: f32,
    baseline_y: f32,
    scale: f32,
}

impl OutlineBuilder for GlyphPathBuilder {
    fn move_to(&mut self, x: f32, y: f32) {
        self.pb
            .move_to(self.origin_x + x * self.scale, self.baseline_y - y * self.scale);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.pb
            .line_to(self.origin_x + x * self.scale, self.baseline_y - y * self.scale);
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.pb.quad_to(
            self.origin_x + x1 * self.scale,
            self.baseline_y - y1 * self.scale,
            self.origin_x + x * self.scale,
            self.baseline_y - y * self.scale,
        );
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.pb.cubic_to(
            self.origin_x + x1 * self.scale,
            self.baseline_y - y1 * self.scale,
            self.origin_x + x2 * self.scale,
            self.baseline_y - y2 * self.scale,
            self.origin_x + x * self.scale,
            self.baseline_y - y * self.scale,
        );
    }

    fn close(&mut self) {
        self.pb.close();
    }
}

fn measure_text_width(text: &str, font_size: f32, bold: bool) -> f32 {
    if let Some(bytes) = font_bytes(bold) {
        if let Ok(face) = Face::parse(bytes, 0) {
            let upem = face.units_per_em().max(1) as f32;
            let scale = font_size / upem;
            let fallback_adv = upem * 0.5;
            let mut w = 0.0;
            for ch in text.chars() {
                let adv = face
                    .glyph_index(ch)
                    .and_then(|gid| face.glyph_hor_advance(gid))
                    .map(|a| a as f32)
                    .unwrap_or(fallback_adv);
                w += adv * scale;
            }
            return w;
        }
    }
    let cell = (font_size / 7.0).max(1.0);
    text.chars().count() as f32 * (6.0 * cell)
}

#[allow(clippy::too_many_arguments)]
fn draw_text(
    pixmap: &mut Pixmap,
    text: &str,
    x: f32,
    baseline_y: f32,
    font_size: f32,
    bold: bool,
    rgba: [u8; 4],
    max_width: Option<f32>,
) -> f32 {
    draw_text_weighted(
        pixmap,
        text,
        x,
        baseline_y,
        font_size,
        if bold {
            OverlayFontWeight::Bold
        } else {
            OverlayFontWeight::Regular
        },
        rgba,
        max_width,
    )
}

#[allow(clippy::too_many_arguments)]
fn draw_text_weighted(
    pixmap: &mut Pixmap,
    text: &str,
    x: f32,
    baseline_y: f32,
    font_size: f32,
    weight: OverlayFontWeight,
    rgba: [u8; 4],
    max_width: Option<f32>,
) -> f32 {
    if text.is_empty() {
        return 0.0;
    }

    if let Some(bytes) = font_bytes_weighted(weight) {
        if let Ok(face) = Face::parse(bytes, 0) {
            return draw_text_ttf(
                pixmap, &face, text, x, baseline_y, font_size, rgba, max_width,
            );
        }
    }
    draw_text_bitmap_fallback(pixmap, text, x, baseline_y, font_size, rgba, max_width)
}

#[allow(clippy::too_many_arguments)]
fn draw_text_ttf(
    pixmap: &mut Pixmap,
    face: &Face<'_>,
    text: &str,
    x: f32,
    baseline_y: f32,
    font_size: f32,
    rgba: [u8; 4],
    max_width: Option<f32>,
) -> f32 {
    let upem = face.units_per_em().max(1) as f32;
    let scale = font_size / upem;
    let fallback_adv = upem * 0.5;
    let mut paint = Paint::default();
    paint.set_color(Color::from_rgba8(rgba[0], rgba[1], rgba[2], rgba[3]));
    paint.anti_alias = true;

    let mut pen_x = x;
    let limit_x = max_width.map(|mw| x + mw);

    for ch in text.chars() {
        let gid = face.glyph_index(ch).or_else(|| face.glyph_index('?'));
        let adv = gid
            .and_then(|g| face.glyph_hor_advance(g))
            .map(|a| a as f32)
            .unwrap_or(fallback_adv)
            * scale;

        if let Some(lim) = limit_x {
            if pen_x + adv > lim {
                break;
            }
        }

        if let Some(g) = gid {
            let mut builder = GlyphPathBuilder {
                pb: PathBuilder::new(),
                origin_x: pen_x,
                baseline_y,
                scale,
            };
            if face.outline_glyph(g, &mut builder).is_some() {
                if let Some(path) = builder.pb.finish() {
                    pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
                }
            }
        }
        pen_x += adv;
    }

    pen_x - x
}

fn wrap_text(
    text: &str,
    font_size: f32,
    bold: bool,
    first_line_max_w: f32,
    next_line_max_w: f32,
) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut current_limit = first_line_max_w;

    for word in text.split_whitespace() {
        if current.is_empty() {
            current.push_str(word);
            continue;
        }
        let candidate = format!("{current} {word}");
        if measure_text_width(&candidate, font_size, bold) <= current_limit {
            current = candidate;
        } else {
            lines.push(current);
            current = word.to_string();
            current_limit = next_line_max_w;
        }
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    lines
}

/// Fuente bitmap 5×7 integrada como respaldo si no se encuentran fuentes TrueType del sistema.
fn draw_text_bitmap_fallback(
    pixmap: &mut Pixmap,
    text: &str,
    x: f32,
    baseline_y: f32,
    font_size: f32,
    rgba: [u8; 4],
    max_width: Option<f32>,
) -> f32 {
    let cell = (font_size / 7.5).max(1.0);
    let top_y = baseline_y - 7.0 * cell;
    let step_x = 6.0 * cell;
    let mut pen_x = x;
    let limit_x = max_width.map(|mw| x + mw);

    for ch in text.chars() {
        if let Some(lim) = limit_x {
            if pen_x + step_x > lim {
                break;
            }
        }
        let glyph = bitmap_5x7(ch.to_ascii_uppercase());
        for (row, bits) in glyph.iter().enumerate() {
            for col in 0..5 {
                if (bits >> (4 - col)) & 1 != 0 {
                    fill_rect(
                        pixmap,
                        pen_x + col as f32 * cell,
                        top_y + row as f32 * cell,
                        cell,
                        cell,
                        rgba,
                    );
                }
            }
        }
        pen_x += step_x;
    }

    pen_x - x
}

const fn bitmap_5x7(ch: char) -> [u8; 7] {
    match ch {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x0E, 0x10, 0x1E, 0x11, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x01, 0x0E],
        ':' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x00],
        '.' | '·' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        ',' => [0x00, 0x00, 0x00, 0x00, 0x04, 0x04, 0x08],
        '!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        '?' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x00, 0x04],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        '/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        '\'' => [0x04, 0x04, 0x08, 0x00, 0x00, 0x00, 0x00],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        ' ' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        _ => [0x0E, 0x11, 0x02, 0x04, 0x04, 0x00, 0x04],
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 5. Tests unitarios
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn has_transparent_and_opaque_pixels(buf: &RasterBuffer) -> (bool, bool) {
        let mut has_transparent = false;
        let mut has_opaque = false;
        for px in buf.pixels.chunks_exact(4) {
            if px[3] == 0 {
                has_transparent = true;
            } else if px[3] >= 180 {
                has_opaque = true;
            }
            if has_transparent && has_opaque {
                break;
            }
        }
        (has_transparent, has_opaque)
    }

    #[test]
    fn default_coding_scene_has_all_six_sources_in_order() {
        let mgr = SceneManager::default_coding(0);
        assert_eq!(mgr.scenes.len(), 1);
        assert_eq!(mgr.active_scene, 0);
        let scene = mgr.active_scene();
        assert_eq!(scene.name, "Coding");
        let names: Vec<&str> = scene.sources.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "Chat",
                "Checklist",
                "Title",
                "Logo",
                "Display",
                "Background",
            ]
        );
        // Orden GPU (atrás -> adelante) empieza en Background y termina en Chat
        let draw_names: Vec<&str> = scene.draw_order().map(|s| s.name.as_str()).collect();
        assert_eq!(draw_names.first().copied(), Some("Background"));
        assert_eq!(draw_names.last().copied(), Some("Chat"));
    }

    #[test]
    fn scene_crud_operations_and_last_scene_guard() {
        let mut mgr = SceneManager::default_coding(0);
        // No se puede borrar la única escena
        assert!(!mgr.delete_active_scene());
        assert_eq!(mgr.scenes.len(), 1);

        // Crear escena
        let idx = mgr.create_scene("Just Chatting", 0);
        assert_eq!(idx, 1);
        assert_eq!(mgr.active_scene().name, "Just Chatting");

        // Cambiar escena
        assert!(mgr.select_scene(0));
        assert_eq!(mgr.active_scene().name, "Coding");
        assert!(!mgr.select_scene(99));

        // Duplicar escena
        let dup_idx = mgr.duplicate_active_scene();
        assert_eq!(dup_idx, 1);
        assert_eq!(mgr.active_scene().name, "Coding (Copy)");
        assert_eq!(mgr.scenes.len(), 3);
        // Los IDs de fuentes duplicadas son únicos
        let orig_ids: Vec<u64> = mgr.scenes[0].sources.iter().map(|s| s.id).collect();
        let dup_ids: Vec<u64> = mgr.scenes[1].sources.iter().map(|s| s.id).collect();
        for id in &dup_ids {
            assert!(!orig_ids.contains(id));
        }

        // Renombrar escena (rechaza vacíos)
        assert!(!mgr.rename_active_scene("   "));
        assert!(mgr.rename_active_scene("Podcast"));
        assert_eq!(mgr.active_scene().name, "Podcast");

        // Eliminar escenas hasta dejar 1
        assert!(mgr.delete_active_scene());
        assert_eq!(mgr.scenes.len(), 2);
        assert!(mgr.delete_active_scene());
        assert_eq!(mgr.scenes.len(), 1);
        assert!(!mgr.delete_active_scene());
    }

    #[test]
    fn source_operations_and_independent_horizontal_vertical_layouts() {
        let mut mgr = SceneManager::default_coding(0);
        let logo_id = mgr
            .active_scene()
            .sources
            .iter()
            .find(|s| s.name == "Logo")
            .unwrap()
            .id;

        // Visibilidad y bloqueo
        assert!(mgr.active_scene().source(logo_id).unwrap().visible);
        assert!(mgr.toggle_source_visible(logo_id));
        assert!(!mgr.active_scene().source(logo_id).unwrap().visible);

        assert!(!mgr.active_scene().source(logo_id).unwrap().locked);
        assert!(mgr.toggle_source_locked(logo_id));
        assert!(mgr.active_scene().source(logo_id).unwrap().locked);

        // Reordenar arriba y abajo
        let pos_before = mgr
            .active_scene()
            .sources
            .iter()
            .position(|s| s.id == logo_id)
            .unwrap();
        assert!(mgr.move_source_up(logo_id));
        let pos_up = mgr
            .active_scene()
            .sources
            .iter()
            .position(|s| s.id == logo_id)
            .unwrap();
        assert_eq!(pos_up, pos_before - 1);
        assert!(mgr.move_source_down(logo_id));
        let pos_down = mgr
            .active_scene()
            .sources
            .iter()
            .position(|s| s.id == logo_id)
            .unwrap();
        assert_eq!(pos_down, pos_before);

        // Layouts independientes Horizontal vs Vertical
        let orig_v = mgr.active_scene().source(logo_id).unwrap().layout_v;
        {
            let h = mgr.layout_mut(logo_id, CanvasId::Horizontal).unwrap();
            h.offset_x = 0.25;
            h.scale_x = 0.35;
        }
        let after_h = mgr.active_scene().source(logo_id).unwrap().layout_h;
        let after_v = mgr.active_scene().source(logo_id).unwrap().layout_v;
        assert!((after_h.offset_x - 0.25).abs() < 1e-5);
        assert_eq!(after_v, orig_v);

        // Añadir y eliminar fuente
        let new_id = mgr.add_source(SourcePreset::Title, 0);
        assert!(mgr.active_scene().source(new_id).is_some());
        assert!(mgr.remove_source(new_id));
        assert!(mgr.active_scene().source(new_id).is_none());
    }

    #[test]
    fn rasterize_all_four_overlay_types_and_cache_invalidation() {
        let logo = rasterize_logo(&LogoConfig::default());
        assert!(logo.width > 0 && logo.height > 0);
        assert_eq!(logo.pixels.len(), (logo.width * logo.height * 4) as usize);
        assert!(logo.premultiplied && !logo.is_bgra);
        assert_eq!(has_transparent_and_opaque_pixels(&logo), (true, true));

        let title_live = rasterize_title(&TitleConfig::default());
        assert_eq!(
            title_live.pixels.len(),
            (title_live.width * title_live.height * 4) as usize
        );
        assert_eq!(has_transparent_and_opaque_pixels(&title_live), (true, true));

        let mut no_live_cfg = TitleConfig::default();
        no_live_cfg.show_live_badge = false;
        let title_no_live = rasterize_title(&no_live_cfg);
        assert_ne!(title_live.pixels, title_no_live.pixels);

        let checklist = rasterize_checklist(&ChecklistConfig::default());
        assert_eq!(
            checklist.pixels.len(),
            (checklist.width * checklist.height * 4) as usize
        );
        assert_eq!(has_transparent_and_opaque_pixels(&checklist), (true, true));

        let chat = rasterize_chat(&ChatConfig::default());
        assert_eq!(chat.pixels.len(), (chat.width * chat.height * 4) as usize);
        assert_eq!(has_transparent_and_opaque_pixels(&chat), (true, true));

        // Caché y re-rasterización selectiva en ensure_rasters_fresh
        let mut mgr = SceneManager::default_coding(0);
        mgr.ensure_rasters_fresh();

        let title_id = mgr
            .active_scene()
            .sources
            .iter()
            .find(|s| s.name == "Title")
            .unwrap()
            .id;
        let v1 = mgr
            .active_scene()
            .source(title_id)
            .unwrap()
            .cached_raster
            .as_ref()
            .unwrap()
            .version;
        assert_eq!(v1, 1);

        // Segunda llamada sin cambios conserva el mismo buffer y versión
        mgr.ensure_rasters_fresh();
        assert_eq!(
            mgr.active_scene()
                .source(title_id)
                .unwrap()
                .cached_raster
                .as_ref()
                .unwrap()
                .version,
            1
        );

        // Al mutar contenido e incrementar content_version, se re-rasteriza
        {
            let src = mgr.active_scene_mut().source_mut(title_id).unwrap();
            if let SourceKind::Title(cfg) = &mut src.kind {
                cfg.heading = "Updated Stream Title".to_string();
            }
            src.mark_dirty();
        }
        mgr.ensure_rasters_fresh();
        assert_eq!(
            mgr.active_scene()
                .source(title_id)
                .unwrap()
                .cached_raster
                .as_ref()
                .unwrap()
                .version,
            2
        );
    }

    #[test]
    fn rasterize_logo_from_temp_png_and_svg_files() {
        let dir = tempfile::tempdir().expect("tempdir");

        // PNG temporal 64x32 con píxeles transparentes y opacos
        let png_path = dir.path().join("custom_logo.png");
        let mut img = image::RgbaImage::new(64, 32);
        for y in 4..28 {
            for x in 8..56 {
                img.put_pixel(x, y, image::Rgba([139, 92, 246, 255]));
            }
        }
        img.save(&png_path).expect("save png");

        let png_buf = rasterize_logo(&LogoConfig {
            path: Some(png_path),
        });
        assert_eq!((png_buf.width, png_buf.height), (64, 32));
        assert!(png_buf.premultiplied && !png_buf.is_bgra);
        assert_eq!(has_transparent_and_opaque_pixels(&png_buf), (true, true));

        // SVG temporal 120x80
        let svg_path = dir.path().join("custom_logo.svg");
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="80" viewBox="0 0 120 80">
          <rect x="10" y="10" width="100" height="60" rx="12" fill="#38BDF8"/>
        </svg>"##;
        std::fs::write(&svg_path, svg).expect("write svg");

        let svg_buf = rasterize_logo(&LogoConfig {
            path: Some(svg_path),
        });
        assert_eq!((svg_buf.width, svg_buf.height), (120, 80));
        assert!(svg_buf.premultiplied && !svg_buf.is_bgra);
        assert_eq!(has_transparent_and_opaque_pixels(&svg_buf), (true, true));
    }

    #[test]
    fn default_layout_keeps_overlays_compact_and_display_full() {
        let logo_h = SourceKind::Logo(LogoConfig::default()).default_layout(CanvasId::Horizontal);
        let chat_h = SourceKind::Chat(ChatConfig::default()).default_layout(CanvasId::Horizontal);
        let check_h = SourceKind::Checklist(ChecklistConfig::default()).default_layout(CanvasId::Horizontal);
        let title_h = SourceKind::Title(TitleConfig::default()).default_layout(CanvasId::Horizontal);
        let display_h = SourceKind::Display { display_index: 0 }.default_layout(CanvasId::Horizontal);
        let cam_h = SourceKind::Camera {
            device_id: "cam0".to_string(),
            name: "Webcam".to_string(),
        }
        .default_layout(CanvasId::Horizontal);
        let cam_v = SourceKind::Camera {
            device_id: "cam0".to_string(),
            name: "Webcam".to_string(),
        }
        .default_layout(CanvasId::Vertical);
        let win_h = SourceKind::Window {
            hwnd_id: 42,
            title: "Code".to_string(),
        }
        .default_layout(CanvasId::Horizontal);
        let win_v = SourceKind::Window {
            hwnd_id: 42,
            title: "Code".to_string(),
        }
        .default_layout(CanvasId::Vertical);

        assert!(logo_h.scale_x < 0.2, "Logo should reset compact, not fullscreen");
        assert!(chat_h.scale_x < 0.5, "Chat should reset compact, not fullscreen");
        assert!(check_h.scale_x < 0.5, "Checklist should reset compact, not fullscreen");
        assert!(title_h.scale_x < 0.6, "Title should reset as banner, not fullscreen");
        assert!((display_h.scale_x - 1.0).abs() < 1e-6);

        assert!(cam_h.scale_x < 0.4, "Camera should be compact in corner");
        assert!(cam_h.corner_radius >= 12.0, "Camera should have rounded corners");
        assert!(cam_h.offset_x > 0.4 && cam_h.offset_y > 0.4, "Camera should sit in corner");
        assert!(cam_v.scale_x < 0.5 && cam_v.corner_radius >= 12.0);

        assert!(win_h.scale_x > 0.6 && win_h.scale_x <= 1.0, "Window should fit cleanly");
        assert_eq!(win_h.mode, CaptureScaleMode::Fit);
        assert!(win_v.scale_x > 0.7 && win_v.scale_x <= 1.0);
    }

    #[test]
    fn persisted_windows_scenes_round_trips_scenes_layouts_and_vertical_flag() {
        let mut mgr = SceneManager::default_coding(0);
        mgr.create_scene("Valorant", 0);
        mgr.select_scene(1);
        if let Some(src) = mgr.active_scene_mut().sources.first_mut() {
            src.layout_h.scale_x = 0.75;
            src.layout_h.offset_x = -0.25;
            src.layout_v.scale_y = 0.88;
            src.locked = true;
        }
        let persisted = PersistedWindowsScenes {
            show_vertical: true,
            manager: mgr,
        };
        let path = std::env::temp_dir().join(format!(
            "vantalive-scenes-test-{}.json",
            std::process::id()
        ));
        persisted.save_to_path(&path).expect("save scenes json");

        let loaded = PersistedWindowsScenes::load_from_path(&path, 0)
            .expect("load scenes json");
        let _ = std::fs::remove_file(&path);

        assert!(loaded.show_vertical);
        assert_eq!(loaded.manager.scenes.len(), 2);
        assert_eq!(loaded.manager.active_scene, 1);
        assert_eq!(loaded.manager.active_scene().name, "Valorant");
        let first = loaded.manager.active_scene().sources.first().expect("source exists");
        assert!((first.layout_h.scale_x - 0.75).abs() < 1e-5);
        assert!((first.layout_h.offset_x - (-0.25)).abs() < 1e-5);
        assert!((first.layout_v.scale_y - 0.88).abs() < 1e-5);
        assert!(first.locked);
    }

    #[test]
    fn web_source_default_layout_and_persistence_round_trip() {
        let web_kind = SourceKind::Web {
            url: "https://streamelements.com/overlay/demo/token".to_string(),
            width: 1280,
            height: 720,
        };
        let lh = web_kind.default_layout(CanvasId::Horizontal);
        let lv = web_kind.default_layout(CanvasId::Vertical);
        assert!(lh.scale_x > 0.3 && lh.scale_x < 0.8);
        assert!(lv.scale_x > 0.6 && lv.scale_x <= 1.0);
        assert_eq!(lh.mode, CaptureScaleMode::Fit);
        assert_eq!(lv.mode, CaptureScaleMode::Fit);

        let mut mgr = SceneManager::default_coding(0);
        let web_id = mgr.add_source(SourcePreset::Web, 0);
        if let Some(src) = mgr.active_scene_mut().source_mut(web_id) {
            src.name = "Alerts".to_string();
            src.kind = SourceKind::Web {
                url: "https://streamelements.com/overlay/demo/token".to_string(),
                width: 800,
                height: 600,
            };
        }

        let persisted = PersistedWindowsScenes {
            show_vertical: false,
            manager: mgr,
        };
        let path = std::env::temp_dir().join(format!(
            "vantalive-web-scene-test-{}.json",
            std::process::id()
        ));
        persisted.save_to_path(&path).expect("save web scene json");
        let loaded = PersistedWindowsScenes::load_from_path(&path, 0)
            .expect("load web scene json");
        let _ = std::fs::remove_file(&path);

        let loaded_web = loaded
            .manager
            .active_scene()
            .source(web_id)
            .expect("web source should persist");
        assert_eq!(loaded_web.name, "Alerts");
        assert_eq!(
            loaded_web.kind,
            SourceKind::Web {
                url: "https://streamelements.com/overlay/demo/token".to_string(),
                width: 800,
                height: 600,
            }
        );
    }
}
