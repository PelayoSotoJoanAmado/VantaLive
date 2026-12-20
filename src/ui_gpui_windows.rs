// SPDX-License-Identifier: GPL-3.0-only
//! Paso UI-2: Interfaz GPUI nativa en Windows conectada al motor real de captura,
//! encoding hardware H.264/AAC zero-copy, mezclador WASAPI y preview en vivo.
//!
//! 100% Rust seguro (`#![forbid(unsafe_code)]`). Se lanza con `cargo run -- --gpui`.

use crate::config::Config;
use crate::engine::flv::{self, StreamInfo};
use crate::engine::output::{Headers, OutputWorkers};
use crate::engine::recorder::Recorder;
use crate::engine::voice::{ClipDetector, LIMITER_LOOKAHEAD, Limiter, VoiceChain};
use crate::i18n::{self, tr};
use crate::ui_windows::MIN_START_FREE_BYTES;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Disableable as _, Sizable as _, Theme, ThemeMode, TitleBar};
use gpui_kit::*;
use ::platform::windows::aac::{AUDIO_SAMPLE_RATE, WindowsAacEncoder};
use ::platform::windows::audio_capture::WasapiCapture;
use ::platform::windows::capture::DesktopCapture;
use ::platform::windows::devices::{
    AudioDeviceInfo, AudioFlow, DisplayInfo, enumerate_audio_devices, enumerate_displays,
    free_space_bytes,
};
use ::platform::windows::gpu::GpuDevice;
use ::platform::windows::h264_encoder::{EncodedFrame, H264EncoderConfig, WindowsH264Encoder};
use ::platform::windows::mixer::{self, MixerConfig, MixerPeaks, WindowsAudioMixer};
use ::platform::windows::preview::PreviewFrameSlot;
use smallvec::smallvec;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PREVIEW_WIDTH: u32 = 800;
const PREVIEW_HEIGHT: u32 = 450;
const PREVIEW_POLL_INTERVAL: Duration = Duration::from_millis(50);
const UI_POLL_INTERVAL: Duration = Duration::from_millis(50);
const IDLE_CAPTURE_PERIOD: Duration = Duration::from_millis(33);
const CAPTURE_RECOVERY_BACKOFF: Duration = Duration::from_millis(500);
const DEFAULT_AUDIO_KBPS: u32 = 160;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QualityPreset {
    P1080_60,
    P1080_30,
    P720_60,
    P720_30,
}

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
    pub quality: QualityPreset,
    pub phase: RecordingPhase,
    pub system_audio_enabled: bool,
    pub mic_enabled: bool,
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
            quality: QualityPreset::P1080_60,
            phase: RecordingPhase::Idle,
            system_audio_enabled,
            mic_enabled,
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

    pub fn cycle_quality(&mut self) -> Option<QualityPreset> {
        if !self.can_change_capture_settings() {
            return None;
        }
        self.quality = self.quality.next();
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

pub fn peak_ratio(peak: f32) -> f32 {
    if peak.is_finite() {
        peak.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

#[derive(Clone, Debug)]
struct EngineSnapshot {
    revision: u64,
    state: GpuiRecorderState,
}

enum EngineCommand {
    SelectDisplay(u32),
    SetQuality(QualityPreset),
    SetSystemAudioEnabled(bool),
    SetMicEnabled(bool),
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

struct ActiveRecording {
    preset: QualityPreset,
    encoder: WindowsH264Encoder,
    wasapi_sys: Option<WasapiCapture>,
    wasapi_mic: Option<WasapiCapture>,
    aac_encoder: Option<WindowsAacEncoder>,
    mixer: WindowsAudioMixer,
    voice_chain: VoiceChain,
    voice_processing: bool,
    clip_detector: ClipDetector,
    limiter: Limiter,
    clip_warned: bool,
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
    sys_f32: Vec<[f32; 2]>,
    mic_f32: Vec<[f32; 2]>,
    mix_f32: Vec<[f32; 2]>,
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

    let free_bytes = free_space_bytes(Path::new(&output_dir));
    let mut state = GpuiRecorderState::new(
        gpu.info().name.clone(),
        displays,
        output_dir,
        free_bytes,
        system_audio_enabled,
        mic_enabled,
    );

    let mut desktop = open_desktop_capture(&gpu, &preview, state.selected_display_index(), state.quality);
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
        let mut dirty = false;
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
                        desktop = open_desktop_capture(&gpu, &preview, output_idx, state.quality);
                        if desktop.is_none() {
                            next_capture_retry = Instant::now() + CAPTURE_RECOVERY_BACKOFF;
                        }
                        dirty = true;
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
                        );
                        if desktop.is_none() {
                            next_capture_retry = Instant::now() + CAPTURE_RECOVERY_BACKOFF;
                        }
                        dirty = true;
                    }
                }
                EngineCommand::SetSystemAudioEnabled(enabled) => {
                    state.set_system_audio_enabled(enabled);
                    if let Some(rec) = active.as_mut() {
                        rec.mixer.set_system_muted(!enabled);
                    }
                    dirty = true;
                }
                EngineCommand::SetMicEnabled(enabled) => {
                    state.set_mic_enabled(enabled);
                    if let Some(rec) = active.as_mut() {
                        rec.mixer.set_mic_muted(!enabled);
                    }
                    dirty = true;
                }
                EngineCommand::StartRecording => {
                    if active.is_none() {
                        state.free_space_bytes = free_space_bytes(Path::new(&state.output_dir));
                        match start_recording_session(
                            &gpu,
                            &mut state,
                            desktop.as_mut(),
                            &system_devices,
                            system_gain,
                            mic_gain,
                            voice_processing,
                        ) {
                            Ok(rec) => {
                                active = Some(rec);
                                next_tick = Instant::now();
                                dirty = true;
                            }
                            Err(err) => {
                                log::error!("GPUI failed to start recording: {err}");
                                state.fail_to_idle(err);
                                dirty = true;
                            }
                        }
                    }
                }
                EngineCommand::StopRecording => {
                    if let Some(rec) = active.take() {
                        stop_recording_session(rec, &mut state, &snapshot);
                        dirty = true;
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

        if let Some(rec) = active.as_mut() {
            let step_res = if let Some(cap) = desktop.as_ref() {
                step_recording_frame(rec, cap, &mut state)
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
                dirty = true;
            } else if let Some(err) = async_rec_err {
                log::error!("GPUI recorder background writer error: {err}");
                if let Some(rec_owned) = active.take() {
                    let _ = finalize_recording_pipeline(rec_owned);
                }
                state.fail_to_idle(err);
                dirty = true;
            } else {
                dirty = true;
            }
        }

        if dirty && (active.is_none() || last_snapshot_push.elapsed() >= Duration::from_millis(40))
        {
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
) -> Option<DesktopCapture> {
    match DesktopCapture::new_for_output(gpu, output_index, preset.width(), preset.height()) {
        Ok(mut cap) => {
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

fn open_system_loopback_with_fallback(system_devices: &[AudioDeviceInfo]) -> Option<WasapiCapture> {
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

fn start_recording_session(
    gpu: &GpuDevice,
    state: &mut GpuiRecorderState,
    desktop: Option<&mut DesktopCapture>,
    system_devices: &[AudioDeviceInfo],
    system_gain: f32,
    mic_gain: f32,
    voice_processing: bool,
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
    let mut wasapi_sys = open_system_loopback_with_fallback(system_devices);
    let mut wasapi_mic = match WasapiCapture::microphone_device(None) {
        Ok(cap) => Some(cap),
        Err(err) => {
            if state.mic_enabled {
                log::warn!("WASAPI default microphone unavailable ({err}); continuing without mic");
            }
            None
        }
    };

    let aac_encoder = if wasapi_sys.is_some() || wasapi_mic.is_some() {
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

    let mut scratch = Vec::with_capacity(4096);
    if let Some(sys) = wasapi_sys.as_mut() {
        scratch.clear();
        let _ = sys.drain_f32_into(&mut scratch);
    }
    if let Some(mic) = wasapi_mic.as_mut() {
        scratch.clear();
        let _ = mic.drain_f32_into(&mut scratch);
    }

    let mixer = WindowsAudioMixer::new(MixerConfig {
        system_gain,
        mic_gain,
        system_muted: !state.system_audio_enabled,
        mic_muted: !state.mic_enabled,
        ..MixerConfig::default()
    });

    Ok(ActiveRecording {
        preset,
        encoder,
        wasapi_sys,
        wasapi_mic,
        aac_encoder,
        mixer,
        voice_chain: VoiceChain::default(),
        voice_processing,
        clip_detector: ClipDetector::default(),
        limiter: Limiter::default(),
        clip_warned: false,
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
        sys_f32: Vec::with_capacity(4096),
        mic_f32: Vec::with_capacity(4096),
        mix_f32: Vec::with_capacity(4096),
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
    state: &mut GpuiRecorderState,
) -> Result<(), String> {
    let fps = u64::from(rec.preset.fps().max(1));
    let pts_ms = (u64::from(rec.frame_idx) * 1000 / fps) as u32;
    // Encode 100% zero-copy en GPU directamente desde la textura NV12 en VRAM.
    let frames = rec.encoder.encode_texture(cap.nv12_texture(), pts_ms)?;
    if let Some(recorder) = rec.recorder.as_ref() {
        push_encoded_frames(recorder, frames, &mut rec.encoded_video_frames);
    }

    if let Some(sys) = rec.wasapi_sys.as_mut() {
        rec.sys_f32.clear();
        match sys.drain_f32_into(&mut rec.sys_f32) {
            Ok(_) => rec.mixer.push_system(&rec.sys_f32),
            Err(err) => {
                log::warn!("WASAPI loopback capture error ({err}); disabling loopback");
                rec.wasapi_sys = None;
            }
        }
    }
    if let Some(mic) = rec.wasapi_mic.as_mut() {
        rec.mic_f32.clear();
        match mic.drain_f32_into(&mut rec.mic_f32) {
            Ok(_) => {
                if !rec.mic_f32.is_empty() {
                    if rec.clip_detector.scan(&rec.mic_f32) > 0 && !rec.clip_warned {
                        log::warn!("Microphone input clipping detected");
                        rec.clip_warned = true;
                    }
                    if rec.voice_processing {
                        rec.voice_chain.process(&mut rec.mic_f32);
                    }
                    rec.mixer.push_mic(&rec.mic_f32);
                }
            }
            Err(err) => {
                log::warn!("WASAPI microphone capture error ({err}); disabling mic");
                rec.wasapi_mic = None;
            }
        }
    }

    if let Some(aac) = rec.aac_encoder.as_mut() {
        let target_total =
            ((u64::from(rec.frame_idx) + 1) * u64::from(AUDIO_SAMPLE_RATE) / fps) as usize;
        let needed = target_total.saturating_sub(rec.emitted_audio_frames);
        let lookahead_rem = LIMITER_LOOKAHEAD.saturating_sub(rec.limiter_discarded);
        let pull = needed + lookahead_rem;

        rec.mix_f32.clear();
        rec.mixer.mix_exact_f32(pull, &mut rec.mix_f32);
        rec.limiter.process(&mut rec.mix_f32);

        let skip = lookahead_rem.min(rec.mix_f32.len());
        rec.limiter_discarded += skip;
        let emit_slice = &rec.mix_f32[skip..];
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
    state.peaks = rec.mixer.take_peaks();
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

fn bgra_frame_to_render_image(width: u32, height: u32, bytes: Vec<u8>) -> Option<Arc<RenderImage>> {
    let img_buf = image::RgbaImage::from_raw(width, height, bytes)?;
    let frame = image::Frame::new(img_buf);
    Some(Arc::new(RenderImage::new(smallvec![frame])))
}

struct MiduliveWindowsShell {
    state: GpuiRecorderState,
    engine: Option<EngineRuntime>,
    last_revision: u64,
    last_preview_seq: u64,
    preview_image: Option<Arc<RenderImage>>,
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

        let (engine, state) = match EngineRuntime::start(
            output_dir.clone(),
            system_audio_enabled,
            mic_enabled,
            cfg.audio.system_volume,
            cfg.audio.mic_volume,
            cfg.audio.voice_processing,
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
                fallback.last_error = Some(err);
                (None, fallback)
            }
        };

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

    fn cycle_quality(&mut self, cx: &mut Context<Self>) {
        if let Some(next_q) = self.state.cycle_quality() {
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
        cx.notify();
    }

    fn toggle_mic(&mut self, cx: &mut Context<Self>) {
        let next = !self.state.mic_enabled;
        self.state.set_mic_enabled(next);
        self.send_cmd(EngineCommand::SetMicEnabled(next));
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

fn vu_meter_bar(label: &str, peaks: [f32; 2], muted: bool) -> Div {
    let level = if muted {
        0.0
    } else {
        peak_ratio(peaks[0].max(peaks[1]))
    };
    let bar_color = if level > 0.85 {
        rgb(0xF03E4D)
    } else if level > 0.65 {
        rgb(0xF5B942)
    } else {
        rgb(0x34D399)
    };
    let pct = (level * 100.0).round() as u32;

    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .text_xs()
                .text_color(rgb(0x8B93A7))
                .child(label.to_string())
                .child(format!("{pct}%")),
        )
        .child(
            div()
                .h(px(6.))
                .w_full()
                .rounded(px(3.))
                .bg(rgb(0x1C1F26))
                .overflow_hidden()
                .child(
                    div()
                        .h_full()
                        .w(relative(level))
                        .rounded(px(3.))
                        .bg(bar_color),
                ),
        )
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
        let ok_green = rgb(0x34D399);

        let is_recording = self.state.phase == RecordingPhase::Recording;
        let is_stopping = self.state.phase == RecordingPhase::Stopping;
        let locked = !self.state.can_change_capture_settings();
        let active_display = self.state.selected_display_label();
        let duration_text = format_duration_hms(self.state.elapsed_secs);
        let size_text = format_megabytes(self.state.bytes_written);
        let fps_text = format!("{:.1} fps", self.state.fps);

        let record_btn = if is_recording {
            Button::new("toggle-record")
                .danger()
                .label(tr("Detener grabación", "Stop recording"))
        } else if is_stopping {
            Button::new("toggle-record")
                .outline()
                .disabled(true)
                .label(tr("Deteniendo...", "Stopping..."))
        } else {
            Button::new("toggle-record")
                .primary()
                .label(tr("Iniciar grabación", "Start recording"))
        }
        .on_click(cx.listener(|this, _, _, cx| this.toggle_recording(cx)));

        let status_left = if let Some(err) = self.state.last_error.as_ref() {
            div()
                .text_color(live_red)
                .child(format!("Error: {err}"))
        } else if is_recording {
            div()
                .text_color(live_red)
                .font_weight(FontWeight::SEMIBOLD)
                .child(format!(
                    "{} · {duration_text} · {size_text} · {fps_text}",
                    tr("● Grabando", "● Recording")
                ))
        } else if is_stopping {
            div()
                .text_color(accent)
                .child(tr("Finalizando archivo MP4...", "Finalizing MP4 file..."))
        } else if let Some(mp4) = self.state.last_mp4_path.as_ref() {
            div()
                .text_color(ok_green)
                .child(format!(
                    "{}: {}",
                    tr("Guardado", "Saved"),
                    mp4.display()
                ))
        } else {
            div()
                .text_color(muted)
                .child(tr("Listo", "Ready"))
        };

        let preview_content = if let Some(preview_img) = self.preview_image.as_ref() {
            div()
                .relative()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(rgb(0x090B0F))
                .child(
                    img(preview_img.clone())
                        .size_full()
                        .object_fit(ObjectFit::Contain),
                )
                .child(
                    div()
                        .absolute()
                        .top(px(12.))
                        .left(px(12.))
                        .px_2()
                        .py_1()
                        .rounded(px(6.))
                        .bg(rgba(0x0D0F14CC))
                        .border_1()
                        .border_color(if is_recording { live_red } else { border })
                        .text_xs()
                        .text_color(if is_recording { live_red } else { fg })
                        .child(if is_recording {
                            format!("● REC {duration_text} · {size_text} · {fps_text}")
                        } else {
                            format!("Preview · {active_display}")
                        }),
                )
        } else {
            div()
                .size_full()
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
                            "Esperando primer frame DXGI del escritorio...",
                            "Waiting for first DXGI desktop frame...",
                        )),
                )
        };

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
                                        .child(self.state.quality.short_tag()),
                                ),
                        ),
                ),
            )
            // Área de canvas / preview en vivo
            .child(
                div()
                    .flex_1()
                    .p_4()
                    .flex()
                    .items_center()
                    .justify_center()
                    .overflow_hidden()
                    .child(
                        div()
                            .size_full()
                            .rounded(px(10.))
                            .bg(bg_card)
                            .border_1()
                            .border_color(if is_recording { live_red } else { border })
                            .overflow_hidden()
                            .child(preview_content),
                    ),
            )
            // Dock inferior estilo Midulive
            .child(
                div()
                    .h(px(240.))
                    .w_full()
                    .bg(bg_panel)
                    .border_t_1()
                    .border_color(border)
                    .flex()
                    // Columna 1: SCENES
                    .child(
                        div()
                            .w(px(170.))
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
                                    .disabled(locked || self.state.displays.len() <= 1)
                                    .label(active_display)
                                    .on_click(cx.listener(|this, _, _, cx| this.cycle_display(cx))),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(format!(
                                        "{}: {}",
                                        tr("Monitores detectados", "Detected displays"),
                                        self.state.displays.len().max(1)
                                    )),
                            ),
                    )
                    // Columna 3: AUDIO MIXER + VÚMETROS REALES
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
                                div()
                                    .flex()
                                    .gap_2()
                                    .child(
                                        Button::new("toggle-sys-audio")
                                            .outline()
                                            .small()
                                            .label(if self.state.system_audio_enabled {
                                                tr("Sistema: Activo", "System: On")
                                            } else {
                                                tr("Sistema: Silenciado", "System: Muted")
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.toggle_system_audio(cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("toggle-mic")
                                            .outline()
                                            .small()
                                            .label(if self.state.mic_enabled {
                                                tr("Mic: Activo", "Mic: On")
                                            } else {
                                                tr("Mic: Silenciado", "Mic: Muted")
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.toggle_mic(cx);
                                            })),
                                    ),
                            )
                            .child(vu_meter_bar(
                                tr("Sistema", "System"),
                                self.state.peaks.system,
                                !self.state.system_audio_enabled,
                            ))
                            .child(vu_meter_bar(
                                tr("Micrófono", "Microphone"),
                                self.state.peaks.mic,
                                !self.state.mic_enabled,
                            ))
                            .child(vu_meter_bar(
                                tr("Mezcla máster", "Master Mix"),
                                self.state.peaks.master,
                                false,
                            )),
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
                                    .disabled(locked)
                                    .label(self.state.quality.label())
                                    .on_click(cx.listener(|this, _, _, cx| this.cycle_quality(cx))),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(self.state.quality.summary()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(format!(
                                        "{}: {}",
                                        tr("Carpeta", "Folder"),
                                        self.state.output_dir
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
                                    .child(record_btn),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .text_xs()
                                    .text_color(if is_recording { fg } else { muted })
                                    .child(format!(
                                        "{}: {duration_text}",
                                        tr("Tiempo", "Time")
                                    ))
                                    .child(format!(
                                        "{}: {size_text} · {fps_text}",
                                        tr("Escrito", "Written")
                                    )),
                            ),
                    ),
            )
            // Barra de estado inferior
            .child(
                div()
                    .h(px(30.))
                    .w_full()
                    .px_4()
                    .bg(rgb(0x0B0D11))
                    .border_t_1()
                    .border_color(border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_xs()
                    .child(status_left)
                    .child(div().text_color(muted).child(format!("GPU: {}", self.state.gpu_name))),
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

#[allow(dead_code)]
pub fn run() {
    run_with_options(false);
}

pub fn run_with_options(force_mic: bool) {
    gpui_kit::application()
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx: &mut App| {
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
        DisplayInfo, GpuiRecorderState, MIN_START_FREE_BYTES, PathBuf, QualityPreset,
        RecordingPhase, format_duration_hms, format_megabytes, peak_ratio,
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
}
