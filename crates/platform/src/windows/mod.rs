// SPDX-License-Identifier: GPL-3.0-only
//! Capa segura sobre los frameworks nativos de Windows (Direct3D 11, DXGI,
//! Windows.Graphics.Capture, Media Foundation, WASAPI).
//!
//! Todo el FFI `unsafe` de Windows vive exclusivamente bajo este módulo con
//! comentario `// SAFETY:`.

pub mod aac;
pub mod audio_capture;
pub mod camera;
pub mod capture;
pub mod compositor;
pub mod devices;
pub mod gpu;
pub mod h264_encoder;
pub mod hotkeys;
pub mod mf;
pub mod mixer;
pub mod preview;
pub mod tray;
pub mod webview;
pub mod window;
pub mod window_capture;

/// Identifica el backend nativo activo en tiempo de compilación.
pub const BACKEND_NAME: &str = "windows-d3d11-mf";

/// Información y ajustes del proceso/hilos en Windows.
pub mod process {
    /// Clase de calidad de servicio (QoS) de un hilo.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum ThreadQos {
        UserInteractive,
        UserInitiated,
        Utility,
    }

    /// Fija la prioridad del hilo actual (pendiente de conectar a `SetThreadPriority` en Hito 3).
    pub fn set_thread_qos(_qos: ThreadQos) -> bool {
        true
    }

    /// Lanza un hilo separado con nombre legible para tareas de teardown o I/O.
    pub fn spawn_detached(name: &str, f: impl FnOnce() + Send + 'static) {
        let builder = std::thread::Builder::new().name(name.to_string());
        if let Err(err) = builder.spawn(f) {
            log::error!("failed to spawn thread '{name}': {err}");
        }
    }

    /// Guard RAII que solicita resolución de temporizador de 1 ms en Windows (`timeBeginPeriod(1)`)
    /// mientras hay grabación, directo o Replay Buffer activo, evitando el jitter de 15.6 ms de
    /// `std::thread::sleep` y manteniendo el pacing clavado a 60.0 fps sin deriva A/V.
    pub struct HighResTimerGuard {
        period_ms: u32,
    }

    impl HighResTimerGuard {
        /// Activa la resolución de temporizador de 1 ms si el SO la concede.
        pub fn acquire_1ms() -> Option<Self> {
            use windows::Win32::Media::{TIMERR_NOERROR, timeBeginPeriod};
            const PERIOD_MS: u32 = 1;
            // SAFETY: `timeBeginPeriod(1)` es una llamada WinMM segura sin punteros;
            // si devuelve `TIMERR_NOERROR`, `Drop` balanceará exactamente con `timeEndPeriod(1)`.
            let res = unsafe { timeBeginPeriod(PERIOD_MS) };
            if res == TIMERR_NOERROR {
                Some(Self {
                    period_ms: PERIOD_MS,
                })
            } else {
                log::debug!("timeBeginPeriod({PERIOD_MS}) returned {res}");
                None
            }
        }
    }

    impl Drop for HighResTimerGuard {
        fn drop(&mut self) {
            use windows::Win32::Media::timeEndPeriod;
            // SAFETY: Balancea exactamente la llamada exitosa a `timeBeginPeriod(self.period_ms)`.
            unsafe {
                let _ = timeEndPeriod(self.period_ms);
            }
        }
    }
}

pub use process::{HighResTimerGuard, spawn_detached};

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn backend_identifier_is_windows() {
        assert_eq!(BACKEND_NAME, "windows-d3d11-mf");
    }

    #[test]
    fn spawn_detached_executes_closure() {
        let (tx, rx) = mpsc::channel();
        spawn_detached("test-worker", move || {
            let _ = tx.send(42u32);
        });
        assert_eq!(rx.recv().expect("worker should reply"), 42);
    }

    #[test]
    fn high_res_timer_guard_acquires_and_drops_cleanly() {
        let guard = HighResTimerGuard::acquire_1ms();
        assert!(guard.is_some(), "Windows should grant 1 ms timer resolution");
        drop(guard);
    }

    #[test]
    fn d3d11_device_and_h264_encoders_are_detected() {
        let gpu = gpu::GpuDevice::new().expect("D3D11 hardware GPU should initialize on Windows");
        let info = gpu.info();
        assert!(!info.name.is_empty(), "GPU adapter name should not be empty");
        println!(
            "[GPU] {} (vendor=0x{:04x}, vram={} MB, video_support={})",
            info.name, info.vendor_id, info.dedicated_video_memory_mb, info.video_support
        );

        let h264 = mf::enumerate_video_encoders(false).expect("MF H.264 enumeration should succeed");
        assert!(!h264.is_empty(), "At least one H.264 MFT encoder should exist on Windows");
        for enc in &h264 {
            println!("[H.264] {} (hardware={})", enc.name, enc.hardware);
        }
    }
}
