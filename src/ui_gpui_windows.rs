//! Paso UI-1: Interfaz GPUI nativa en Windows con el tema y layout real de Midulive.
//!
//! 100% Rust seguro (`#![forbid(unsafe_code)]`). Se lanza con `cargo run -- --gpui`.

use crate::i18n::tr;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Sizable as _, Theme, ThemeMode, TitleBar};
use gpui_kit::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QualityPreset {
    P1080_60,
    P1080_30,
    P720_60,
    P720_30,
}

impl QualityPreset {
    const ALL: [Self; 4] = [Self::P1080_60, Self::P1080_30, Self::P720_60, Self::P720_30];

    fn label(self) -> &'static str {
        match self {
            Self::P1080_60 => "1080p · 60 fps · 8000 kbps",
            Self::P1080_30 => "1080p · 30 fps · 6000 kbps",
            Self::P720_60 => "720p · 60 fps · 5000 kbps",
            Self::P720_30 => "720p · 30 fps · 4000 kbps",
        }
    }

    fn summary(self) -> &'static str {
        match self {
            Self::P1080_60 => "H.264 HW · 8000 kbps · AAC 160 kbps",
            Self::P1080_30 => "H.264 HW · 6000 kbps · AAC 160 kbps",
            Self::P720_60 => "H.264 HW · 5000 kbps · AAC 160 kbps",
            Self::P720_30 => "H.264 HW · 4000 kbps · AAC 160 kbps",
        }
    }
}

struct MiduliveWindowsShell {
    gpu_name: String,
    displays: Vec<String>,
    selected_display: usize,
    quality: QualityPreset,
    recording: bool,
    mic_enabled: bool,
    system_audio_enabled: bool,
}

impl MiduliveWindowsShell {
    fn new(_window: &mut Window, _cx: &mut Context<Self>) -> Self {
        let (gpu_name, displays) = match ::platform::windows::gpu::GpuDevice::new() {
            Ok(gpu) => {
                let name = gpu.info().name.clone();
                let list = ::platform::windows::devices::enumerate_displays(&gpu)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|d| format!("{} ({}×{})", d.name, d.width, d.height))
                    .collect();
                (name, list)
            }
            Err(_) => ("Direct3D 11 GPU".to_string(), vec!["Monitor 1".to_string()]),
        };

        Self {
            gpu_name,
            displays: if displays.is_empty() {
                vec!["Monitor 1".to_string()]
            } else {
                displays
            },
            selected_display: 0,
            quality: QualityPreset::P1080_60,
            recording: false,
            mic_enabled: true,
            system_audio_enabled: true,
        }
    }

    fn cycle_quality(&mut self, cx: &mut Context<Self>) {
        let idx = QualityPreset::ALL
            .iter()
            .position(|&q| q == self.quality)
            .unwrap_or(0);
        self.quality = QualityPreset::ALL[(idx + 1) % QualityPreset::ALL.len()];
        cx.notify();
    }

    fn cycle_display(&mut self, cx: &mut Context<Self>) {
        if !self.displays.is_empty() {
            self.selected_display = (self.selected_display + 1) % self.displays.len();
            cx.notify();
        }
    }
}

impl Render for MiduliveWindowsShell {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let bg_canvas = rgb(0x0D0F14);
        let bg_panel = rgb(0x111318);
        let bg_card = rgb(0x161922);
        let border = rgb(0x24272F);
        let fg = rgb(0xE6E8EE);
        let muted = rgb(0x8B93A7);
        let accent = rgb(0x7C6CF5);
        let live_red = rgb(0xF03E4D);

        let active_display = self
            .displays
            .get(self.selected_display)
            .cloned()
            .unwrap_or_else(|| "Monitor 1".to_string());

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(bg_canvas)
            .text_color(fg)
            .text_size(px(13.))
            // Barra superior estilo Midulive
            .child(
                TitleBar::new().child(
                    div()
                        .w_full()
                        .px_4()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(fg)
                                        .child("Midulive"),
                                )
                                .child(div().text_color(muted).child("/"))
                                .child(div().text_color(muted).child("Windows GPUI")),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .px_2()
                                        .py_1()
                                        .rounded(px(6.))
                                        .bg(bg_card)
                                        .border_1()
                                        .border_color(border)
                                        .text_xs()
                                        .text_color(muted)
                                        .child("Horizontal 16:9"),
                                ),
                        ),
                ),
            )
            // Área de canvas / preview
            .child(
                div()
                    .flex_1()
                    .p_4()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .size_full()
                            .rounded(px(10.))
                            .bg(bg_card)
                            .border_1()
                            .border_color(if self.recording { live_red } else { border })
                            .flex()
                            .flex_col()
                            .items_center()
                            .justify_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_lg()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(fg)
                                    .child(format!("Preview GPU · {active_display}")),
                            )
                            .child(
                                div()
                                    .text_color(muted)
                                    .child(tr(
                                        "Paso UI-1 activo: GPUI nativo en Windows con el tema real de Midulive.",
                                        "UI-1 active: native GPUI on Windows with the real Midulive theme.",
                                    )),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(accent)
                                    .child(tr(
                                        "Siguiente paso (UI-2): conectar el shader D3D11 NV12→BGRA zero-copy aquí.",
                                        "Next step (UI-2): wire D3D11 NV12→BGRA zero-copy shader here.",
                                    )),
                            ),
                    ),
            )
            // Dock inferior estilo Midulive (Escenas / Fuentes / Audio / Calidad / Controles)
            .child(
                div()
                    .h(px(230.))
                    .w_full()
                    .bg(bg_panel)
                    .border_t_1()
                    .border_color(border)
                    .flex()
                    // Columna 1: SCENES
                    .child(
                        div()
                            .w(px(190.))
                            .h_full()
                            .p_3()
                            .border_r_1()
                            .border_color(border)
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(muted)
                                    .child(tr("ESCENAS", "SCENES")),
                            )
                            .child(
                                div()
                                    .px_3()
                                    .py_2()
                                    .rounded(px(6.))
                                    .bg(rgba(0x7C6CF533))
                                    .border_1()
                                    .border_color(accent)
                                    .text_color(fg)
                                    .child("• Desktop"),
                            ),
                    )
                    // Columna 2: SOURCES
                    .child(
                        div()
                            .w(px(230.))
                            .h_full()
                            .p_3()
                            .border_r_1()
                            .border_color(border)
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(muted)
                                    .child(tr("FUENTES", "SOURCES")),
                            )
                            .child(
                                Button::new("cycle-display")
                                    .outline()
                                    .small()
                                    .label(active_display)
                                    .on_click(cx.listener(|this, _, _, cx| this.cycle_display(cx))),
                            ),
                    )
                    // Columna 3: AUDIO MIXER
                    .child(
                        div()
                            .flex_1()
                            .h_full()
                            .p_3()
                            .border_r_1()
                            .border_color(border)
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(muted)
                                    .child(tr("MEZCLADOR DE AUDIO", "AUDIO MIXER")),
                            )
                            .child(
                                Button::new("toggle-sys-audio")
                                    .outline()
                                    .small()
                                    .label(if self.system_audio_enabled {
                                        tr("Audio del sistema: Activo", "System audio: On")
                                    } else {
                                        tr("Audio del sistema: Silenciado", "System audio: Muted")
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.system_audio_enabled = !this.system_audio_enabled;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("toggle-mic")
                                    .outline()
                                    .small()
                                    .label(if self.mic_enabled {
                                        tr("Micrófono: Activo", "Microphone: On")
                                    } else {
                                        tr("Micrófono: Silenciado", "Microphone: Muted")
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.mic_enabled = !this.mic_enabled;
                                        cx.notify();
                                    })),
                            ),
                    )
                    // Columna 4: QUALITY / OUTPUT
                    .child(
                        div()
                            .w(px(260.))
                            .h_full()
                            .p_3()
                            .border_r_1()
                            .border_color(border)
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(muted)
                                    .child(tr("CALIDAD DE GRABACIÓN", "RECORDING QUALITY")),
                            )
                            .child(
                                Button::new("cycle-quality")
                                    .outline()
                                    .small()
                                    .label(self.quality.label())
                                    .on_click(cx.listener(|this, _, _, cx| this.cycle_quality(cx))),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(tr(
                                        "Haz clic para cambiar resolución, FPS y bitrate.",
                                        "Click to switch resolution, FPS and bitrate.",
                                    )),
                            ),
                    )
                    // Columna 5: CONTROLS
                    .child(
                        div()
                            .w(px(240.))
                            .h_full()
                            .p_3()
                            .flex()
                            .flex_col()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(muted)
                                            .child(tr("CONTROLES", "CONTROLS")),
                                    )
                                    .child(
                                        Button::new("toggle-record")
                                            .primary()
                                            .label(if self.recording {
                                                tr("Detener grabación", "Stop recording")
                                            } else {
                                                tr("Iniciar grabación", "Start recording")
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.recording = !this.recording;
                                                cx.notify();
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(self.quality.summary()),
                            ),
                    ),
            )
            // Barra de estado inferior
            .child(
                div()
                    .h(px(28.))
                    .w_full()
                    .px_4()
                    .bg(rgb(0x0B0D11))
                    .border_t_1()
                    .border_color(border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_xs()
                    .text_color(muted)
                    .child(if self.recording {
                        tr("● Grabando", "● Recording")
                    } else {
                        tr("Listo", "Ready")
                    })
                    .child(format!("GPU: {}", self.gpu_name)),
            )
    }
}

fn apply_midulive_theme(cx: &mut App) {
    Theme::change(ThemeMode::Dark, None, cx);
    let accent = hsla(247. / 360., 0.87, 0.69, 1.);
    let live = hsla(355. / 360., 0.85, 0.59, 1.);
    cx.update_global::<Theme, _>(|t, _| {
        t.background = rgb(0x111318).into();
        t.foreground = rgb(0xE6E8EE).into();
        t.border = rgb(0x24272F).into();
        t.input = rgb(0x2C303A).into();
        t.muted = rgb(0x1C1F26).into();
        t.muted_foreground = rgb(0x8B93A7).into();
        t.primary = accent;
        t.primary_hover = rgb(0x8F81FF).into();
        t.primary_active = rgb(0x6A5AF0).into();
        t.primary_foreground = rgb(0xFFFFFF).into();
        t.ring = accent;
        t.button_primary = accent;
        t.button_primary_hover = rgb(0x8F81FF).into();
        t.button_primary_active = rgb(0x6A5AF0).into();
        t.button_primary_foreground = rgb(0xFFFFFF).into();
        t.button_danger = live;
        t.secondary = rgb(0x1F232B).into();
        t.secondary_hover = rgb(0x272C36).into();
        t.popover = rgb(0x181B21).into();
        t.title_bar = rgb(0x111318).into();
        t.title_bar_border = rgb(0x24272F).into();
        t.radius = px(6.);
        t.radius_lg = px(10.);
        t.font_size = px(13.);
    });
}

pub fn run() {
    gpui_kit::application()
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(|cx: &mut App| {
            gpui_kit::init(cx);
            apply_midulive_theme(cx);
            let bounds = Bounds::centered(None, size(px(1280.), px(800.)), cx);
            let opened = gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(960.), px(600.))),
                    titlebar: Some(TitleBar::title_bar_options()),
                    ..TitleBar::window_options()
                },
                cx,
                |window, cx| cx.new(|cx| MiduliveWindowsShell::new(window, cx)),
            );
            if let Err(error) = opened {
                eprintln!("Could not open GPUI window: {error:#}");
                cx.quit();
                return;
            }
            cx.activate(true);
        });
}
