// SPDX-License-Identifier: GPL-3.0-only
//! Interfaz gráfica nativa de Windows v1 y bucle seguro de captura/grabación.
//!
//! Este módulo compila bajo `#![forbid(unsafe_code)]` en `src/main.rs`: no contiene
//! bloques `unsafe`, punteros crudos ni tipos `windows::*` o `HWND`. Toda la
//! interacción Win32 / Direct3D 11 / DXGI / Media Foundation / WASAPI ocurre a
//! través de las APIs seguras expuestas por `platform::windows`.

use crate::config::Config;
use crate::engine::flv::{self, StreamInfo};
use crate::engine::output::{Headers, OutputWorkers};
use crate::engine::recorder::Recorder;
use crate::engine::voice::{ClipDetector, LIMITER_LOOKAHEAD, Limiter, VoiceChain};
use crate::i18n::{self, tr};
use platform::windows::aac::{AUDIO_SAMPLE_RATE, WindowsAacEncoder};
use platform::windows::audio_capture::WasapiCapture;
use platform::windows::capture::DesktopCapture;
use platform::windows::devices::{
    AudioDeviceInfo, AudioFlow, DisplayInfo, enumerate_audio_devices, enumerate_displays,
    free_space_bytes,
};
use platform::windows::gpu::GpuDevice;
use platform::windows::h264_encoder::{EncodedFrame, H264EncoderConfig, WindowsH264Encoder};
use platform::windows::mixer::{self, MixerConfig, MixerPeaks, WindowsAudioMixer};
use platform::windows::preview::PreviewFrameSlot;
use platform::windows::window::{
    RecordingUiState, UiCommand, UiSnapshot, WindowConfig, WindowHandle, WindowLabels,
    WindowsAppWindow,
};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Espacio libre mínimo requerido para iniciar o mantener una grabación (2 GiB),
/// alineado con `src/engine/recorder.rs`.
pub const MIN_START_FREE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

const DEFAULT_WINDOW_WIDTH: u32 = 1280;
const DEFAULT_WINDOW_HEIGHT: u32 = 760;
const MIN_WINDOW_WIDTH: u32 = 960;
const MIN_WINDOW_HEIGHT: u32 = 600;
const CAPTURE_RECOVERY_BACKOFF: Duration = Duration::from_millis(500);
const SMOKE_PREVIEW_WAIT: Duration = Duration::from_secs(1);
const SMOKE_START_TIMEOUT: Duration = Duration::from_secs(5);
const SMOKE_STOP_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecorderState {
    Idle,
    Recording,
    Stopping,
}

impl From<RecorderState> for RecordingUiState {
    fn from(value: RecorderState) -> Self {
        match value {
            RecorderState::Idle => RecordingUiState::Idle,
            RecorderState::Recording => RecordingUiState::Recording,
            RecorderState::Stopping => RecordingUiState::Stopping,
        }
    }
}

#[inline]
pub fn sanitize_ui_gain(gain: f32) -> f32 {
    if gain.is_finite() {
        gain.clamp(0.0, 2.0)
    } else {
        1.0
    }
}

#[derive(Clone, Debug)]
pub struct AppModel {
    pub state: RecorderState,
    pub gpu_name: String,
    pub displays: Vec<DisplayInfo>,
    pub selected_display_index: u32,
    pub system_devices: Vec<AudioDeviceInfo>,
    pub selected_system_id: Option<String>,
    pub system_muted: bool,
    pub system_gain: f32,
    pub mic_devices: Vec<AudioDeviceInfo>,
    pub selected_mic_id: Option<String>,
    pub mic_muted: bool,
    pub mic_gain: f32,
    pub output_dir: String,
    pub free_space_bytes: Option<u64>,
    pub peaks: MixerPeaks,
    pub elapsed_secs: u64,
    pub bytes_written: u64,
    pub fps: f32,
    pub capture_excluded: bool,
    pub status_message: Option<String>,
    pub last_error: Option<String>,
}

impl AppModel {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        gpu_name: String,
        displays: Vec<DisplayInfo>,
        system_devices: Vec<AudioDeviceInfo>,
        mic_devices: Vec<AudioDeviceInfo>,
        output_dir: String,
        free_space_bytes: Option<u64>,
        system_muted: bool,
        system_gain: f32,
        mic_muted: bool,
        mic_gain: f32,
    ) -> Self {
        let selected_display_index = displays
            .iter()
            .find(|d| d.attached_to_desktop && d.primary)
            .or_else(|| displays.iter().find(|d| d.attached_to_desktop))
            .or_else(|| displays.first())
            .map(|d| d.index)
            .unwrap_or(0);

        Self {
            state: RecorderState::Idle,
            gpu_name,
            displays,
            selected_display_index,
            system_devices,
            selected_system_id: None,
            system_muted,
            system_gain: sanitize_ui_gain(system_gain),
            mic_devices,
            selected_mic_id: None,
            mic_muted,
            mic_gain: sanitize_ui_gain(mic_gain),
            output_dir,
            free_space_bytes,
            peaks: MixerPeaks::default(),
            elapsed_secs: 0,
            bytes_written: 0,
            fps: 0.0,
            capture_excluded: true,
            status_message: None,
            last_error: None,
        }
    }

    pub fn begin_recording(&mut self) -> Result<(), String> {
        if self.state != RecorderState::Idle {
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
        self.state = RecorderState::Recording;
        self.elapsed_secs = 0;
        self.bytes_written = 0;
        self.fps = 0.0;
        self.peaks = MixerPeaks::default();
        self.status_message = None;
        self.last_error = None;
        Ok(())
    }

    pub fn begin_stopping(&mut self) -> Result<(), String> {
        if self.state != RecorderState::Recording {
            return Err(tr(
                "No hay ninguna grabación activa para detener",
                "No active recording to stop",
            )
            .to_string());
        }
        self.state = RecorderState::Stopping;
        Ok(())
    }

    pub fn finish_stopping(&mut self) -> Result<(), String> {
        if self.state != RecorderState::Stopping {
            return Err(tr(
                "La grabadora no está en estado de detención",
                "Recorder is not in Stopping state",
            )
            .to_string());
        }
        self.state = RecorderState::Idle;
        self.peaks = MixerPeaks::default();
        self.fps = 0.0;
        Ok(())
    }

    pub fn fail_to_idle(&mut self, err: String) {
        self.state = RecorderState::Idle;
        self.peaks = MixerPeaks::default();
        self.fps = 0.0;
        self.last_error = Some(err);
    }

    pub fn select_display(&mut self, index: u32) -> bool {
        if self.state != RecorderState::Idle {
            return false;
        }
        if !self.displays.iter().any(|d| d.index == index) {
            return false;
        }
        self.selected_display_index = index;
        self.last_error = None;
        true
    }

    pub fn select_system_audio(&mut self, id: Option<String>) -> bool {
        if self.state != RecorderState::Idle {
            return false;
        }
        match id {
            None => {
                self.selected_system_id = None;
                self.last_error = None;
                true
            }
            Some(ref dev_id) if self.system_devices.iter().any(|d| d.id == *dev_id) => {
                self.selected_system_id = id;
                self.last_error = None;
                true
            }
            Some(_) => false,
        }
    }

    pub fn select_mic(&mut self, id: Option<String>) -> bool {
        if self.state != RecorderState::Idle {
            return false;
        }
        match id {
            None => {
                self.selected_mic_id = None;
                self.last_error = None;
                true
            }
            Some(ref dev_id) if self.mic_devices.iter().any(|d| d.id == *dev_id) => {
                self.selected_mic_id = id;
                self.last_error = None;
                true
            }
            Some(_) => false,
        }
    }

    pub fn set_output_dir(&mut self, dir: String, free_bytes: Option<u64>) -> bool {
        if self.state != RecorderState::Idle {
            return false;
        }
        let trimmed = dir.trim();
        if trimmed.is_empty() {
            return false;
        }
        self.output_dir = trimmed.to_string();
        self.free_space_bytes = free_bytes;
        self.last_error = None;
        true
    }

    pub fn refresh_devices(
        &mut self,
        displays: Option<Vec<DisplayInfo>>,
        system_devices: Option<Vec<AudioDeviceInfo>>,
        mic_devices: Option<Vec<AudioDeviceInfo>>,
    ) -> bool {
        if self.state != RecorderState::Idle {
            return false;
        }
        if let Some(d) = displays {
            self.displays = d;
            if !self
                .displays
                .iter()
                .any(|disp| disp.index == self.selected_display_index)
            {
                self.selected_display_index = self
                    .displays
                    .iter()
                    .find(|disp| disp.attached_to_desktop && disp.primary)
                    .or_else(|| self.displays.iter().find(|disp| disp.attached_to_desktop))
                    .or_else(|| self.displays.first())
                    .map(|disp| disp.index)
                    .unwrap_or(0);
            }
        }
        if let Some(s) = system_devices {
            self.system_devices = s;
            if let Some(ref sel) = self.selected_system_id
                && !self.system_devices.iter().any(|dev| dev.id == *sel)
            {
                self.selected_system_id = None;
            }
        }
        if let Some(m) = mic_devices {
            self.mic_devices = m;
            if let Some(ref sel) = self.selected_mic_id
                && !self.mic_devices.iter().any(|dev| dev.id == *sel)
            {
                self.selected_mic_id = None;
            }
        }
        self.last_error = None;
        true
    }

    pub fn set_system_muted(&mut self, muted: bool) {
        self.system_muted = muted;
    }

    pub fn set_system_gain(&mut self, gain: f32) {
        self.system_gain = sanitize_ui_gain(gain);
    }

    pub fn set_mic_muted(&mut self, muted: bool) {
        self.mic_muted = muted;
    }

    pub fn set_mic_gain(&mut self, gain: f32) {
        self.mic_gain = sanitize_ui_gain(gain);
    }

    pub fn to_snapshot(&self) -> UiSnapshot {
        UiSnapshot {
            state: self.state.into(),
            gpu_name: self.gpu_name.clone(),
            displays: self.displays.clone(),
            selected_display_index: self.selected_display_index,
            system_devices: self.system_devices.clone(),
            selected_system_id: self.selected_system_id.clone(),
            system_muted: self.system_muted,
            system_gain: self.system_gain,
            mic_devices: self.mic_devices.clone(),
            selected_mic_id: self.selected_mic_id.clone(),
            mic_muted: self.mic_muted,
            mic_gain: self.mic_gain,
            output_dir: self.output_dir.clone(),
            free_space_bytes: self.free_space_bytes,
            peaks: self.peaks,
            elapsed_secs: self.elapsed_secs,
            bytes_written: self.bytes_written,
            fps: self.fps,
            capture_excluded: self.capture_excluded,
            status_message: self.status_message.clone(),
            error_message: self.last_error.clone(),
        }
    }
}

pub fn build_window_labels() -> WindowLabels {
    WindowLabels {
        title: "VantaLive".to_string(),
        monitor: tr("Monitor", "Display").to_string(),
        system_audio: tr("Audio del sistema", "System Audio").to_string(),
        microphone: tr("Micrófono", "Microphone").to_string(),
        mic_none: tr("Ninguno", "None").to_string(),
        default_device: tr("Predeterminado del sistema", "System Default").to_string(),
        mute: tr("Silenciar", "Mute").to_string(),
        muted: tr("Silenciado", "Muted").to_string(),
        gain: tr("Ganancia", "Gain").to_string(),
        output_folder: tr("Carpeta de salida", "Output Folder").to_string(),
        browse: tr("Elegir...", "Browse...").to_string(),
        free_space: tr("Espacio libre", "Free space").to_string(),
        meter_system: tr("Sistema", "System").to_string(),
        meter_mic: tr("Micrófono", "Microphone").to_string(),
        meter_master: tr("Mezcla máster", "Master Mix").to_string(),
        record: tr("Grabar", "Record").to_string(),
        stop: tr("Detener", "Stop").to_string(),
        stopping: tr("Deteniendo...", "Stopping...").to_string(),
        status_ready: tr("Listo para grabar", "Ready to record").to_string(),
        status_recording: tr("Grabando en MP4...", "Recording to MP4...").to_string(),
        status_capture_affinity_warn: tr(
            "Aviso: la ventana puede aparecer en la captura",
            "Warning: window may be visible in capture",
        )
        .to_string(),
    }
}

#[derive(Clone, Debug)]
struct EngineStatus {
    state: RecordingUiState,
    last_error: Option<String>,
    last_mp4_path: Option<PathBuf>,
}

impl Default for EngineStatus {
    fn default() -> Self {
        Self {
            state: RecordingUiState::Idle,
            last_error: None,
            last_mp4_path: None,
        }
    }
}

struct InitBundle {
    snapshot: UiSnapshot,
    preview: PreviewFrameSlot,
}

#[derive(Clone, Copy, Debug)]
struct CaptureProfile {
    width: u32,
    height: u32,
    fps: u32,
    video_kbps: u32,
    audio_kbps: u32,
}

impl CaptureProfile {
    fn from_config(cfg: &Config) -> Self {
        let width = cfg.video.width.clamp(160, 7680) & !1;
        let height = cfg.video.height.clamp(90, 4320) & !1;
        let fps = cfg.video.fps.clamp(1, 120);
        let video_kbps = cfg.output.video_bitrate_kbps.clamp(200, 150_000);
        let audio_kbps = cfg.output.audio_bitrate_kbps.clamp(64, 320);
        Self {
            width,
            height,
            fps,
            video_kbps,
            audio_kbps,
        }
    }
}

struct ActiveRecording {
    encoder: WindowsH264Encoder,
    wasapi_sys: Option<WasapiCapture>,
    wasapi_mic: Option<WasapiCapture>,
    aac_encoder: Option<WindowsAacEncoder>,
    mixer: WindowsAudioMixer,
    voice_chain: VoiceChain,
    clip_detector: ClipDetector,
    limiter: Limiter,
    clip_warned: bool,
    workers: OutputWorkers,
    recorder: Option<Recorder>,
    mp4_path: PathBuf,
    recorder_error: Arc<parking_lot::Mutex<Option<String>>>,
    recorder_bytes: Arc<std::sync::atomic::AtomicU64>,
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

pub fn run() -> Result<(), String> {
    let cfg = Config::load();
    i18n::apply(cfg.ui.language);
    let profile = CaptureProfile::from_config(&cfg);
    let output_dir = cfg.output.record_dir.clone();
    if let Err(err) = std::fs::create_dir_all(&output_dir) {
        log::warn!("Could not ensure output directory '{output_dir}': {err}");
    }

    run_with_options(
        profile,
        output_dir,
        cfg.audio.system_muted,
        cfg.audio.system_volume,
        cfg.audio.mic_muted,
        cfg.audio.mic_volume,
        None,
    )
    .map(|_| ())
}

pub fn run_smoke(secs: u32, out_dir: &str) -> Result<(), String> {
    let secs = secs.clamp(1, 60);
    let cfg = Config::load();
    i18n::apply(cfg.ui.language);
    let profile = CaptureProfile::from_config(&cfg);
    std::fs::create_dir_all(out_dir)
        .map_err(|e| format!("Failed to create smoke output directory '{out_dir}': {e}"))?;

    let mp4_path = run_with_options(
        profile,
        out_dir.to_string(),
        false,
        1.0,
        true,
        1.0,
        Some(secs),
    )?;

    let path = mp4_path.ok_or_else(|| "Smoke UI finished without producing an MP4 path".to_string())?;
    let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    if bytes == 0 {
        return Err(format!("Smoke UI output MP4 is empty: {}", path.display()));
    }
    println!("Smoke UI OK: {} ({} bytes)", path.display(), bytes);
    Ok(())
}

fn run_with_options(
    profile: CaptureProfile,
    output_dir: String,
    system_muted: bool,
    system_gain: f32,
    mic_muted: bool,
    mic_gain: f32,
    smoke_secs: Option<u32>,
) -> Result<Option<PathBuf>, String> {
    let (cmd_tx, cmd_rx) = mpsc::channel::<UiCommand>();
    let (init_tx, init_rx) = mpsc::sync_channel::<Result<InitBundle, String>>(1);
    let (win_tx, win_rx) = mpsc::channel::<WindowHandle>();
    let status_sync = Arc::new((Mutex::new(EngineStatus::default()), Condvar::new()));
    let status_engine = Arc::clone(&status_sync);

    let engine_thread = std::thread::Builder::new()
        .name("midulive-win-engine".to_string())
        .spawn(move || {
            engine_loop(
                profile,
                output_dir,
                system_muted,
                system_gain,
                mic_muted,
                mic_gain,
                cmd_rx,
                init_tx,
                win_rx,
                status_engine,
            );
        })
        .map_err(|e| format!("Failed to spawn midulive-win-engine thread: {e}"))?;

    let init = match init_rx.recv() {
        Ok(Ok(bundle)) => bundle,
        Ok(Err(err)) => {
            let _ = cmd_tx.send(UiCommand::CloseRequested);
            let _ = engine_thread.join();
            return Err(err);
        }
        Err(_) => {
            let _ = cmd_tx.send(UiCommand::CloseRequested);
            let _ = engine_thread.join();
            return Err("midulive-win-engine terminated before initialization".to_string());
        }
    };

    let config = WindowConfig {
        initial_width: DEFAULT_WINDOW_WIDTH,
        initial_height: DEFAULT_WINDOW_HEIGHT,
        min_width: MIN_WINDOW_WIDTH,
        min_height: MIN_WINDOW_HEIGHT,
        labels: build_window_labels(),
    };

    let smoke_driver_result: Arc<Mutex<Option<Result<(), String>>>> = Arc::new(Mutex::new(None));
    let mut smoke_driver_thread: Option<std::thread::JoinHandle<()>> = None;

    let preview_for_ui = init.preview.clone();
    let preview_for_smoke = init.preview;
    let cmd_tx_ui = cmd_tx.clone();
    let cmd_tx_smoke = cmd_tx.clone();
    let status_smoke = Arc::clone(&status_sync);
    let driver_res_ref = Arc::clone(&smoke_driver_result);

    let ui_res = WindowsAppWindow::run(
        config,
        init.snapshot,
        preview_for_ui,
        cmd_tx_ui,
        |window_handle| {
            let _ = win_tx.send(window_handle.clone());
            if let Some(secs) = smoke_secs {
                let driver_res_clone = Arc::clone(&driver_res_ref);
                let wh_clone = window_handle.clone();
                match std::thread::Builder::new()
                    .name("midulive-smoke-driver".to_string())
                    .spawn(move || {
                        let res = drive_smoke_session(
                            secs,
                            &preview_for_smoke,
                            &cmd_tx_smoke,
                            &status_smoke,
                            &wh_clone,
                        );
                        *driver_res_clone.lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
                    }) {
                    Ok(handle) => smoke_driver_thread = Some(handle),
                    Err(err) => {
                        *driver_res_ref.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(Err(format!("Failed to spawn smoke driver thread: {err}")));
                        window_handle.request_close();
                    }
                }
            }
        },
    );

    if ui_res.is_err() {
        let _ = cmd_tx.send(UiCommand::CloseRequested);
    }

    if let Some(handle) = smoke_driver_thread
        && handle.join().is_err()
    {
        log::error!("midulive-smoke-driver panicked");
    }

    if engine_thread.join().is_err() {
        return Err("midulive-win-engine thread panicked".to_string());
    }

    ui_res?;

    if let Some(Err(err)) = smoke_driver_result
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        return Err(err);
    }

    let final_status = status_sync.0.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if smoke_secs.is_some()
        && let Some(err) = final_status.last_error
    {
        return Err(err);
    }
    Ok(final_status.last_mp4_path)
}

fn drive_smoke_session(
    secs: u32,
    preview: &PreviewFrameSlot,
    cmd_tx: &Sender<UiCommand>,
    status_sync: &Arc<(Mutex<EngineStatus>, Condvar)>,
    window_handle: &WindowHandle,
) -> Result<(), String> {
    let preview_deadline = Instant::now() + SMOKE_PREVIEW_WAIT;
    while !preview.has_frame() && Instant::now() < preview_deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    if !preview.has_frame() {
        log::warn!(
            "Smoke UI preview has no frame after {}s (static desktop); proceeding with recording",
            SMOKE_PREVIEW_WAIT.as_secs()
        );
    }

    cmd_tx
        .send(UiCommand::StartRecording)
        .map_err(|_| "Engine channel closed before StartRecording".to_string())?;

    wait_for_state(status_sync, RecordingUiState::Recording, SMOKE_START_TIMEOUT)?;

    std::thread::sleep(Duration::from_secs(u64::from(secs)));

    cmd_tx
        .send(UiCommand::StopRecording)
        .map_err(|_| "Engine channel closed before StopRecording".to_string())?;

    wait_for_state(status_sync, RecordingUiState::Idle, SMOKE_STOP_TIMEOUT)?;

    window_handle.request_close();
    Ok(())
}

fn wait_for_state(
    status_sync: &Arc<(Mutex<EngineStatus>, Condvar)>,
    target: RecordingUiState,
    timeout: Duration,
) -> Result<(), String> {
    let (lock, cv) = &**status_sync;
    let deadline = Instant::now() + timeout;
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if let Some(err) = guard.last_error.as_ref() {
            return Err(err.clone());
        }
        if guard.state == target {
            return Ok(());
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(format!(
                "Timed out after {}s waiting for state {target:?} (current {:?})",
                timeout.as_secs(),
                guard.state
            ));
        };
        if remaining.is_zero() {
            return Err(format!(
                "Timed out waiting for state {target:?} (current {:?})",
                guard.state
            ));
        }
        let (next_guard, wait_res) = cv
            .wait_timeout(guard, remaining)
            .unwrap_or_else(|e| e.into_inner());
        guard = next_guard;
        if wait_res.timed_out() && guard.state != target {
            if let Some(err) = guard.last_error.as_ref() {
                return Err(err.clone());
            }
            return Err(format!(
                "Timed out waiting for state {target:?} (current {:?})",
                guard.state
            ));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn engine_loop(
    profile: CaptureProfile,
    output_dir: String,
    system_muted: bool,
    system_gain: f32,
    mic_muted: bool,
    mic_gain: f32,
    cmd_rx: Receiver<UiCommand>,
    init_tx: mpsc::SyncSender<Result<InitBundle, String>>,
    win_rx: Receiver<WindowHandle>,
    status_sync: Arc<(Mutex<EngineStatus>, Condvar)>,
) {
    let gpu = match GpuDevice::new() {
        Ok(g) => g,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };
    let preview = PreviewFrameSlot::new(&gpu);
    let displays = match enumerate_displays(&gpu) {
        Ok(d) => d,
        Err(err) => {
            log::warn!("Display enumeration failed: {err}");
            Vec::new()
        }
    };
    let system_devices = match enumerate_audio_devices(AudioFlow::Output) {
        Ok(d) => d,
        Err(err) => {
            log::warn!("WASAPI output enumeration failed: {err}");
            Vec::new()
        }
    };
    let mic_devices = match enumerate_audio_devices(AudioFlow::Input) {
        Ok(d) => d,
        Err(err) => {
            log::warn!("WASAPI input enumeration failed: {err}");
            Vec::new()
        }
    };

    let free_bytes = free_space_bytes(Path::new(&output_dir));
    let mut model = AppModel::new(
        gpu.info().name.clone(),
        displays,
        system_devices,
        mic_devices,
        output_dir,
        free_bytes,
        system_muted,
        system_gain,
        mic_muted,
        mic_gain,
    );

    let mut desktop = match DesktopCapture::new_for_output(
        &gpu,
        model.selected_display_index,
        profile.width,
        profile.height,
    ) {
        Ok(mut cap) => {
            for _ in 0..5 {
                if cap.capture_nv12(10).is_err() || cap.has_captured_frame() {
                    break;
                }
            }
            let _ = cap.copy_preview_to(&preview);
            Some(cap)
        }
        Err(err) => {
            log::warn!("Initial DesktopCapture failed: {err}");
            None
        }
    };

    let bundle = InitBundle {
        snapshot: model.to_snapshot(),
        preview: preview.clone(),
    };
    if init_tx.send(Ok(bundle)).is_err() {
        return;
    }

    let mut window_handle: Option<WindowHandle> = None;
    let mut active: Option<ActiveRecording> = None;
    let mut next_capture_retry = if desktop.is_none() {
        Instant::now() + CAPTURE_RECOVERY_BACKOFF
    } else {
        Instant::now()
    };
    let frame_period = Duration::from_nanos(1_000_000_000 / u64::from(profile.fps.max(1)));
    let mut next_tick = Instant::now();
    let mut last_snapshot_push = Instant::now();
    let mut close_requested = false;

    while !close_requested {
        if window_handle.is_none()
            && let Ok(h) = win_rx.try_recv()
        {
            model.capture_excluded = h.is_capture_excluded();
            h.update_snapshot(model.to_snapshot());
            window_handle = Some(h);
        }

        let mut snapshot_dirty = false;
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                UiCommand::SelectDisplay(idx) => {
                    if model.select_display(idx) {
                        preview.clear();
                        // Drop old IDXGIOutputDuplication before opening the new monitor.
                        drop(desktop.take());
                        desktop = match DesktopCapture::new_for_output(
                            &gpu,
                            idx,
                            profile.width,
                            profile.height,
                        ) {
                            Ok(cap) => Some(cap),
                            Err(err) => {
                                log::warn!("Failed to switch display to output {idx}: {err}");
                                next_capture_retry = Instant::now() + CAPTURE_RECOVERY_BACKOFF;
                                None
                            }
                        };
                        snapshot_dirty = true;
                    }
                }
                UiCommand::SelectSystemAudio(id) => {
                    if model.select_system_audio(id) {
                        snapshot_dirty = true;
                    }
                }
                UiCommand::SetSystemMuted(muted) => {
                    model.set_system_muted(muted);
                    if let Some(rec) = active.as_mut() {
                        rec.mixer.set_system_muted(muted);
                    }
                    snapshot_dirty = true;
                }
                UiCommand::SetSystemGain(gain) => {
                    model.set_system_gain(gain);
                    if let Some(rec) = active.as_mut() {
                        rec.mixer.set_system_gain(model.system_gain);
                    }
                    snapshot_dirty = true;
                }
                UiCommand::SelectMic(id) => {
                    if model.select_mic(id) {
                        snapshot_dirty = true;
                    }
                }
                UiCommand::SetMicMuted(muted) => {
                    model.set_mic_muted(muted);
                    if let Some(rec) = active.as_mut() {
                        rec.mixer.set_mic_muted(muted);
                    }
                    snapshot_dirty = true;
                }
                UiCommand::SetMicGain(gain) => {
                    model.set_mic_gain(gain);
                    if let Some(rec) = active.as_mut() {
                        rec.mixer.set_mic_gain(model.mic_gain);
                    }
                    snapshot_dirty = true;
                }
                UiCommand::SetOutputDir(dir) => {
                    let free = free_space_bytes(Path::new(&dir));
                    if model.set_output_dir(dir, free) {
                        snapshot_dirty = true;
                    }
                }
                UiCommand::RefreshDevices => {
                    if model.state == RecorderState::Idle {
                        let prev_display = model.selected_display_index;
                        let new_displays = enumerate_displays(&gpu).ok();
                        let new_sys = enumerate_audio_devices(AudioFlow::Output).ok();
                        let new_mic = enumerate_audio_devices(AudioFlow::Input).ok();
                        if model.refresh_devices(new_displays, new_sys, new_mic) {
                            if model.selected_display_index != prev_display {
                                preview.clear();
                                drop(desktop.take());
                                desktop = match DesktopCapture::new_for_output(
                                    &gpu,
                                    model.selected_display_index,
                                    profile.width,
                                    profile.height,
                                ) {
                                    Ok(cap) => Some(cap),
                                    Err(err) => {
                                        log::warn!(
                                            "Failed to reopen display {} after refresh: {err}",
                                            model.selected_display_index
                                        );
                                        next_capture_retry =
                                            Instant::now() + CAPTURE_RECOVERY_BACKOFF;
                                        None
                                    }
                                };
                            }
                            model.free_space_bytes = free_space_bytes(Path::new(&model.output_dir));
                            snapshot_dirty = true;
                        }
                    }
                }
                UiCommand::StartRecording => {
                    if active.is_none() {
                        model.free_space_bytes = free_space_bytes(Path::new(&model.output_dir));
                        match start_recording_session(&gpu, profile, &mut model, desktop.as_mut()) {
                            Ok(rec) => {
                                active = Some(rec);
                                update_engine_status(&status_sync, model.state.into(), None, None);
                                snapshot_dirty = true;
                            }
                            Err(err) => {
                                log::error!("Failed to start recording: {err}");
                                model.fail_to_idle(err.clone());
                                update_engine_status(
                                    &status_sync,
                                    model.state.into(),
                                    Some(err),
                                    None,
                                );
                                snapshot_dirty = true;
                            }
                        }
                    }
                }
                UiCommand::StopRecording => {
                    if let Some(rec) = active.take() {
                        stop_recording_session(
                            rec,
                            &mut model,
                            &status_sync,
                            window_handle.as_ref(),
                        );
                        snapshot_dirty = true;
                    }
                }
                UiCommand::CloseRequested => {
                    close_requested = true;
                }
            }
        }

        if close_requested {
            if let Some(rec) = active.take() {
                stop_recording_session(rec, &mut model, &status_sync, window_handle.as_ref());
            }
            break;
        }

        // Recover DesktopCapture with ~500 ms backoff if disconnected or lost.
        if desktop.is_none() && Instant::now() >= next_capture_retry {
            match DesktopCapture::new_for_output(
                &gpu,
                model.selected_display_index,
                profile.width,
                profile.height,
            ) {
                Ok(cap) => {
                    log::info!(
                        "DesktopCapture recovered on output {}",
                        model.selected_display_index
                    );
                    desktop = Some(cap);
                }
                Err(err) => {
                    log::debug!("DesktopCapture recovery retry failed: {err}");
                    next_capture_retry = Instant::now() + CAPTURE_RECOVERY_BACKOFF;
                }
            }
        }

        // Capture frame into VRAM NV12 & copy to PreviewFrameSlot.
        let mut capture_lost = false;
        if let Some(cap) = desktop.as_mut() {
            let timeout_ms = if active.is_some() { 4 } else { 8 };
            match cap.capture_nv12(timeout_ms) {
                Ok(_) => {
                    if let Err(err) = cap.copy_preview_to(&preview) {
                        log::warn!("copy_preview_to failed: {err}");
                    }
                }
                Err(err) => {
                    log::warn!("DesktopCapture::capture_nv12 error ({err}); resetting capture");
                    capture_lost = true;
                }
            }
        }
        if capture_lost {
            desktop = None;
            next_capture_retry = Instant::now() + CAPTURE_RECOVERY_BACKOFF;
        }

        // If actively recording, encode the captured GPU NV12 texture + pace audio.
        if let Some(rec) = active.as_mut() {
            let step_res = if let Some(cap) = desktop.as_ref() {
                step_recording_frame(rec, cap, profile, &mut model)
            } else {
                Err("Desktop capture lost during recording".to_string())
            };

            let async_rec_err = rec.recorder_error.lock().clone();
            if let Err(err) = step_res {
                log::error!("Recording frame step failed: {err}");
                if let Some(rec_owned) = active.take() {
                    abort_recording_on_error(
                        rec_owned,
                        err,
                        &mut model,
                        &status_sync,
                        window_handle.as_ref(),
                    );
                }
                snapshot_dirty = true;
            } else if let Some(err) = async_rec_err {
                log::error!("Recorder background writer error: {err}");
                if let Some(rec_owned) = active.take() {
                    abort_recording_on_error(
                        rec_owned,
                        err,
                        &mut model,
                        &status_sync,
                        window_handle.as_ref(),
                    );
                }
                snapshot_dirty = true;
            } else {
                snapshot_dirty = true;
            }
        }

        if snapshot_dirty
            && let Some(h) = window_handle.as_ref()
            && (active.is_none() || last_snapshot_push.elapsed() >= Duration::from_millis(30))
        {
            h.update_snapshot(model.to_snapshot());
            last_snapshot_push = Instant::now();
        }

        next_tick += frame_period;
        let now = Instant::now();
        if next_tick > now {
            std::thread::sleep(next_tick - now);
        } else if now.duration_since(next_tick) > frame_period * 4 {
            next_tick = now;
        }
    }
}

fn open_system_loopback_with_fallback(
    selected_id: Option<&str>,
    system_devices: &[AudioDeviceInfo],
) -> Option<WasapiCapture> {
    match WasapiCapture::system_loopback_device(selected_id) {
        Ok(cap) => return Some(cap),
        Err(err) => {
            log::warn!(
                "WASAPI loopback failed for {:?} ({err})",
                selected_id.unwrap_or("default")
            );
        }
    }
    if selected_id.is_none() {
        for dev in system_devices {
            match WasapiCapture::system_loopback_device(Some(&dev.id)) {
                Ok(cap) => {
                    log::info!(
                        "WASAPI loopback fallback succeeded on '{}' ({})",
                        dev.name,
                        dev.id
                    );
                    return Some(cap);
                }
                Err(err) => {
                    log::warn!(
                        "WASAPI loopback fallback failed on '{}' ({err})",
                        dev.name
                    );
                }
            }
        }
    }
    None
}

fn start_recording_session(
    gpu: &GpuDevice,
    profile: CaptureProfile,
    model: &mut AppModel,
    desktop: Option<&mut DesktopCapture>,
) -> Result<ActiveRecording, String> {
    model.begin_recording()?;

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

    // Asegura al menos un frame inicial en VRAM antes de iniciar el reloj.
    if !cap.has_captured_frame() {
        for _ in 0..10 {
            let _ = cap.capture_nv12(20);
            if cap.has_captured_frame() {
                break;
            }
        }
    }

    let mut wasapi_sys = open_system_loopback_with_fallback(
        model.selected_system_id.as_deref(),
        &model.system_devices,
    );
    let mut wasapi_mic = match model.selected_mic_id.as_deref() {
        Some(mic_id) => match WasapiCapture::microphone_device(Some(mic_id)) {
            Ok(cap) => Some(cap),
            Err(err) => {
                log::warn!("WASAPI microphone '{mic_id}' unavailable ({err}); continuing without mic");
                None
            }
        },
        None => None,
    };

    let aac_encoder = if wasapi_sys.is_some() || wasapi_mic.is_some() {
        Some(WindowsAacEncoder::new(profile.audio_kbps * 1000)?)
    } else {
        log::warn!("No WASAPI audio devices opened; recording video only");
        None
    };

    let encoder = WindowsH264Encoder::new(
        gpu,
        H264EncoderConfig {
            width: profile.width,
            height: profile.height,
            fps: profile.fps,
            bitrate_bps: profile.video_kbps * 1000,
            hevc: false,
        },
    )?;

    let info = StreamInfo {
        width: profile.width,
        height: profile.height,
        fps: profile.fps,
        video_kbps: profile.video_kbps,
        audio_kbps: if aac_encoder.is_some() {
            profile.audio_kbps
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
    let recorder = Recorder::start(&model.output_dir, info, headers, noop_kf, &workers)
        .map_err(|e| format!("Recorder::start failed: {e}"))?;
    let mp4_path = recorder.path.clone();
    let recorder_error = Arc::clone(&recorder.error);
    let recorder_bytes = Arc::clone(&recorder.bytes);

    // Descartar audio acumulado antes de t = 0.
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
        system_gain: model.system_gain,
        mic_gain: model.mic_gain,
        system_muted: model.system_muted,
        mic_muted: model.mic_muted,
        ..MixerConfig::default()
    });

    Ok(ActiveRecording {
        encoder,
        wasapi_sys,
        wasapi_mic,
        aac_encoder,
        mixer,
        voice_chain: VoiceChain::default(),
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
    profile: CaptureProfile,
    model: &mut AppModel,
) -> Result<(), String> {
    let pts_ms = (u64::from(rec.frame_idx) * 1000 / u64::from(profile.fps.max(1))) as u32;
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
                    rec.voice_chain.process(&mut rec.mic_f32);
                    rec.mixer.push_mic(&rec.mic_f32);
                }
            }
            Err(err) => {
                log::warn!("WASAPI microphone capture error ({err}); disabling mic");
                rec.wasapi_mic = None;
            }
        }
    }

    // Reloj de audio continuo alineado al reloj de vídeo incluso en silencio absoluto.
    if let Some(aac) = rec.aac_encoder.as_mut() {
        let target_total = ((u64::from(rec.frame_idx) + 1) * u64::from(AUDIO_SAMPLE_RATE)
            / u64::from(profile.fps.max(1))) as usize;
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
    model.elapsed_secs = elapsed.as_secs();
    model.bytes_written = rec
        .recorder_bytes
        .load(std::sync::atomic::Ordering::Relaxed);
    let secs_f = elapsed.as_secs_f32();
    model.fps = if secs_f > 0.05 {
        (rec.frame_idx as f32) / secs_f
    } else {
        profile.fps as f32
    };
    model.peaks = rec.mixer.take_peaks();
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
        "Recording finalized: {} video frames, {} AAC packets -> {}",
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
    model: &mut AppModel,
    status_sync: &Arc<(Mutex<EngineStatus>, Condvar)>,
    window_handle: Option<&WindowHandle>,
) {
    if model.begin_stopping().is_ok() {
        update_engine_status(status_sync, model.state.into(), None, None);
        if let Some(h) = window_handle {
            h.update_snapshot(model.to_snapshot());
        }
    }

    match finalize_recording_pipeline(rec) {
        Ok(mp4_path) => {
            model.free_space_bytes = free_space_bytes(Path::new(&model.output_dir));
            let _ = model.finish_stopping();
            update_engine_status(status_sync, model.state.into(), None, Some(mp4_path));
        }
        Err(err) => {
            model.free_space_bytes = free_space_bytes(Path::new(&model.output_dir));
            model.fail_to_idle(err.clone());
            update_engine_status(status_sync, model.state.into(), Some(err), None);
        }
    }
    if let Some(h) = window_handle {
        h.update_snapshot(model.to_snapshot());
    }
}

fn abort_recording_on_error(
    rec: ActiveRecording,
    err: String,
    model: &mut AppModel,
    status_sync: &Arc<(Mutex<EngineStatus>, Condvar)>,
    window_handle: Option<&WindowHandle>,
) {
    if model.begin_stopping().is_ok() {
        update_engine_status(status_sync, model.state.into(), None, None);
        if let Some(h) = window_handle {
            h.update_snapshot(model.to_snapshot());
        }
    }
    let _ = finalize_recording_pipeline(rec);
    model.free_space_bytes = free_space_bytes(Path::new(&model.output_dir));
    model.fail_to_idle(err.clone());
    update_engine_status(status_sync, model.state.into(), Some(err), None);
    if let Some(h) = window_handle {
        h.update_snapshot(model.to_snapshot());
    }
}

fn update_engine_status(
    status_sync: &Arc<(Mutex<EngineStatus>, Condvar)>,
    state: RecordingUiState,
    last_error: Option<String>,
    last_mp4_path: Option<PathBuf>,
) {
    let (lock, cv) = &**status_sync;
    {
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.state = state;
        guard.last_error = last_error;
        if let Some(path) = last_mp4_path {
            guard.last_mp4_path = Some(path);
        }
    }
    cv.notify_all();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_displays() -> Vec<DisplayInfo> {
        vec![
            DisplayInfo {
                index: 0,
                name: "\\\\.\\DISPLAY1".to_string(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                attached_to_desktop: true,
                primary: true,
            },
            DisplayInfo {
                index: 1,
                name: "\\\\.\\DISPLAY2".to_string(),
                x: 1920,
                y: 0,
                width: 2560,
                height: 1440,
                attached_to_desktop: true,
                primary: false,
            },
        ]
    }

    fn sample_audio() -> (Vec<AudioDeviceInfo>, Vec<AudioDeviceInfo>) {
        let sys = vec![AudioDeviceInfo {
            id: "sys-0".to_string(),
            name: "Speakers".to_string(),
            flow: AudioFlow::Output,
            is_default: true,
        }];
        let mic = vec![
            AudioDeviceInfo {
                id: "mic-0".to_string(),
                name: "USB Mic".to_string(),
                flow: AudioFlow::Input,
                is_default: true,
            },
            AudioDeviceInfo {
                id: "mic-1".to_string(),
                name: "Headset Mic".to_string(),
                flow: AudioFlow::Input,
                is_default: false,
            },
        ];
        (sys, mic)
    }

    fn sample_model(free_bytes: Option<u64>) -> AppModel {
        let (sys, mic) = sample_audio();
        AppModel::new(
            "Test GPU".to_string(),
            sample_displays(),
            sys,
            mic,
            "C:\\Videos".to_string(),
            free_bytes,
            false,
            1.0,
            false,
            1.0,
        )
    }

    #[test]
    fn state_machine_transitions_and_invalid_guards() {
        let mut model = sample_model(Some(MIN_START_FREE_BYTES));
        assert_eq!(model.state, RecorderState::Idle);

        // Cannot stop or finish_stopping from Idle.
        assert!(model.begin_stopping().is_err());
        assert!(model.finish_stopping().is_err());
        assert_eq!(model.state, RecorderState::Idle);

        // Idle -> Recording -> Stopping -> Idle
        assert!(model.begin_recording().is_ok());
        assert_eq!(model.state, RecorderState::Recording);
        assert!(model.begin_recording().is_err(), "double-start must be rejected");
        assert!(model.finish_stopping().is_err());

        assert!(model.begin_stopping().is_ok());
        assert_eq!(model.state, RecorderState::Stopping);
        assert!(model.begin_recording().is_err());
        assert!(model.begin_stopping().is_err());

        assert!(model.finish_stopping().is_ok());
        assert_eq!(model.state, RecorderState::Idle);

        // fail_to_idle resets from Recording and records error
        assert!(model.begin_recording().is_ok());
        model.fail_to_idle("disk error".to_string());
        assert_eq!(model.state, RecorderState::Idle);
        assert_eq!(model.last_error.as_deref(), Some("disk error"));
    }

    #[test]
    fn device_selection_validates_ids_and_locks_during_recording() {
        let mut model = sample_model(Some(10 * MIN_START_FREE_BYTES));
        assert_eq!(model.selected_display_index, 0);
        assert!(model.select_display(1));
        assert_eq!(model.selected_display_index, 1);
        assert!(!model.select_display(99));
        assert_eq!(model.selected_display_index, 1);

        assert!(model.select_system_audio(Some("sys-0".to_string())));
        assert_eq!(model.selected_system_id.as_deref(), Some("sys-0"));
        assert!(!model.select_system_audio(Some("missing".to_string())));
        assert!(model.select_system_audio(None));
        assert_eq!(model.selected_system_id, None);

        assert!(model.select_mic(Some("mic-1".to_string())));
        assert_eq!(model.selected_mic_id.as_deref(), Some("mic-1"));
        assert!(!model.select_mic(Some("unknown-mic".to_string())));
        assert!(model.select_mic(None));
        assert_eq!(model.selected_mic_id, None);

        // Selections cannot change while Recording
        assert!(model.begin_recording().is_ok());
        assert!(!model.select_display(0));
        assert!(!model.select_system_audio(Some("sys-0".to_string())));
        assert!(!model.select_mic(Some("mic-0".to_string())));
        assert!(!model.set_output_dir("D:\\Rec".to_string(), Some(10 * MIN_START_FREE_BYTES)));
        assert_eq!(model.selected_display_index, 1);
        assert_eq!(model.selected_system_id, None);
        assert_eq!(model.selected_mic_id, None);
        assert_eq!(model.output_dir, "C:\\Videos");
    }

    #[test]
    fn free_space_validation_and_gain_clamping() {
        let mut low = sample_model(Some(MIN_START_FREE_BYTES - 1));
        assert!(low.begin_recording().is_err(), "< 2 GiB must be rejected");
        assert_eq!(low.state, RecorderState::Idle);

        // Updating output dir to a drive with >= 2 GiB allows recording
        assert!(!low.set_output_dir("   ".to_string(), Some(MIN_START_FREE_BYTES)));
        assert!(low.set_output_dir("D:\\Captures".to_string(), Some(MIN_START_FREE_BYTES)));
        assert_eq!(low.output_dir, "D:\\Captures");
        assert_eq!(low.free_space_bytes, Some(MIN_START_FREE_BYTES));
        assert!(low.begin_recording().is_ok());

        // Gain sanitization
        low.set_system_gain(-0.5);
        assert_eq!(low.system_gain, 0.0);
        low.set_system_gain(5.0);
        assert_eq!(low.system_gain, 2.0);
        low.set_mic_gain(f32::NAN);
        assert_eq!(low.mic_gain, 1.0);
        low.set_mic_gain(1.35);
        assert!((low.mic_gain - 1.35).abs() < 1e-6);
    }

    #[test]
    fn refresh_devices_prunes_unplugged_devices_and_clears_last_error() {
        let mut model = sample_model(Some(10 * MIN_START_FREE_BYTES));
        assert!(model.select_display(1));
        assert!(model.select_system_audio(Some("sys-0".to_string())));
        assert!(model.select_mic(Some("mic-1".to_string())));

        // Simulate prior failure and verify selection/output changes clear last_error.
        model.fail_to_idle("previous error".to_string());
        assert!(model.select_display(1));
        assert_eq!(model.last_error, None);

        model.fail_to_idle("sys error".to_string());
        assert!(model.select_system_audio(Some("sys-0".to_string())));
        assert_eq!(model.last_error, None);

        model.fail_to_idle("mic error".to_string());
        assert!(model.select_mic(Some("mic-1".to_string())));
        assert_eq!(model.last_error, None);

        model.fail_to_idle("dir error".to_string());
        assert!(model.set_output_dir("D:\\Videos".to_string(), Some(10 * MIN_START_FREE_BYTES)));
        assert_eq!(model.last_error, None);

        // Refreshing with display 1, sys-0, and mic-1 unplugged prunes stale selections.
        model.fail_to_idle("stale error".to_string());
        let remaining_displays = vec![sample_displays()[0].clone()];
        let remaining_sys = vec![AudioDeviceInfo {
            id: "sys-1".to_string(),
            name: "HDMI".to_string(),
            flow: AudioFlow::Output,
            is_default: true,
        }];
        let remaining_mic = vec![sample_audio().1[0].clone()];

        assert!(model.refresh_devices(
            Some(remaining_displays),
            Some(remaining_sys),
            Some(remaining_mic),
        ));
        assert_eq!(model.last_error, None);
        assert_eq!(model.selected_display_index, 0);
        assert_eq!(model.selected_system_id, None);
        assert_eq!(model.selected_mic_id, None);

        // Refreshing is ignored while Recording.
        assert!(model.begin_recording().is_ok());
        assert!(!model.refresh_devices(Some(vec![]), Some(vec![]), Some(vec![])));
        assert_eq!(model.displays.len(), 1);
    }
}
