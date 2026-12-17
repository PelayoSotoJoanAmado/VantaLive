// SPDX-License-Identifier: GPL-3.0-only
//! Capa segura sobre los frameworks nativos de Windows (Direct3D 11, DXGI,
//! Windows.Graphics.Capture, Media Foundation, WASAPI).
//!
//! Todo el FFI `unsafe` de Windows vive exclusivamente bajo este módulo con
//! comentario `// SAFETY:`.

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
}

pub use process::spawn_detached;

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
}
