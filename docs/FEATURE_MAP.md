# Mapa de Funcionalidades (Feature Map) — VantaLive Windows

Mapa determinista de superficies de interfaz, atajos, variables de entorno y comandos CLI para que cualquier agente navegue, depure y verifique **VantaLive** sin adivinar.

---

## 1. Carpeta visible de evidencias (`dist/verify-evidence/`)

Toda ejecución de verificación guarda sus artefactos reales en `dist/verify-evidence/` (ignorada por Git en `.gitignore`, visible localmente para revisión humana):
- `dist/verify-evidence/verify-report.json` — resumen determinista de cada etapa (`doctor`, `unit`, `drive-av`, `smoke-ui`).
- `dist/verify-evidence/av-display/*.mp4` — grabación real en GPU desde `--drive-av` con validación binaria (`ftyp`, `mdat`, `moov`, `avc1`/`hvc1`, `mp4a`).
- `dist/verify-evidence/smoke-ui/*.mp4` — grabación real lanzada desde el motor UI (`--smoke-ui`).
- `dist/verify-evidence/*.png` — capturas reales Win32 (`PrintWindow` con `PW_RENDERFULLCONTENT`) de la ventana principal y modales verificados en Nivel 2.

---

## 2. Puntos de entrada CLI y Variables de Verificación

| Objetivo de prueba | Comando / Variable exacta | Qué verifica |
| :--- | :--- | :--- |
| **Auditoría estática + tests (Nivel 1)** | `python .agents/skills/verify-midulive/scripts/verify.py --doctor --unit` | `clippy::undocumented_unsafe_blocks` + suite completa de tests unitarios. |
| **Suite completa GPU E2E (Nivel 3)** | `python .agents/skills/verify-midulive/scripts/verify.py --all` | Nivel 1 + grabación GPU real `--drive-av` y `--smoke-ui` a `.mp4` validados. |
| **Abrir directo una pestaña de Ajustes** | `VANTALIVE_VERIFY_TAB=<tab> target\release\vantalive.exe` | Abre `Settings` directamente en `video`, `stream`, `recording`, `audio`, `hotkeys`, `general` o `about` (omite guardia single-instance para capturas automatizadas). |
| **Selftest sin UI (GPU + encoder)** | `cargo run -- --selftest` | Valida D3D11, enumeración MFT H.264/HEVC/AAC y pipeline NV12 en consola. |

---

## 3. Mapa de Interfaz y Archivos Responsables

| Superficie / Función | Ubicación en la UI | Archivo(s) clave | Notas de verificación |
| :--- | :--- | :--- | :--- |
| **Barra superior y Preview rápido** | Top bar (`Horizontal`, `Vertical`, `Preview` / `Preview paused`, `Settings`) | `src/ui_gpui_windows.rs`, `crates/platform/src/windows/preview.rs` | Preview zero-copy vía `PaintSurface` DXGI (`B8G8R8A8_UNORM`). Al pausar en espera libera `IDXGIOutputDuplication`. |
| **Lienzo / Stage interactivo** | Centro (`● Horizontal` 16:9 / `Vertical` 9:16) | `src/ui_gpui_windows.rs`, `crates/platform/src/windows/compositor.rs` | Drag, 8 manijas de escala, `Alt + drag` para recorte GPU, prioridad de clic sobre fuente seleccionada y menú contextual. |
| **Captura y conversión NV12** | Motor GPU D3D11 + DXGI | `crates/platform/src/windows/capture.rs`, `compositor.rs` | Conversión `BGRA → NV12` BT.709 mediante Pixel Shaders HLSL (`Nv12ShaderConverter`), sin `ID3D11VideoProcessor` (evita contención VCN en AMD RX 7000) y omitida en espera. |
| **Escenas y Fuentes (`SCENES` / `SOURCES`)** | Columnas 1 y 2 del dock inferior | `src/overlay_raster.rs`, `src/ui_gpui_windows.rs`, `crates/platform/src/windows/webview.rs`, `window_capture.rs`, `camera.rs` | Fuentes: `Display`, `Window` (WGC), `Camera` (MF), `Image`, `Text`, `Badge`, `Web` (WebView2 transparente). Persistencia en `windows-scenes.json`. |
| **Mezclador de audio (`AUDIO MIXER`)** | Columna 3 del dock inferior | `crates/platform/src/windows/audio_capture.rs`, `mixer.rs`, `src/engine/voice.rs` | WASAPI loopback + micrófono a 48 kHz, puerta de ruido, supresión IA (`nnnoiseless`), limitador y multipista opcional (3 pistas MP4). |
| **Destinos y Directo (`DESTINATIONS`)** | Columna 4 + `Settings → Stream` (`VANTALIVE_VERIFY_TAB=stream`) | `src/engine/output.rs`, `src/engine/rtmp.rs`, `src/config.rs` | Multistreaming con 1 solo encoder compartido (o `Separate encoder` opcional en modo híbrido). |
| **Grabación, Presets y Replay (`CONTROLS`)** | Columna 5 + `Settings → Recording` (`VANTALIVE_VERIFY_TAB=recording`) | `src/engine/recorder.rs`, `src/engine/replay_buffer.rs`, `crates/platform/src/windows/devices.rs` | MP4 con checkpoints anti-apagones, Pausa/Reanudar, Replay Buffer en RAM (30/60/90/120 s) y nombres inteligentes con detección del juego activo (`Fortnite 2026-12-25 04h03m [Gaming · 1080p60 · HEVC · 10M].mp4`). |
| **Sincronización A/V y Encoder HW** | Pipeline activo (`ActivePipeline`) | `src/ui_gpui_windows.rs`, `crates/platform/src/windows/h264_encoder.rs`, `aac.rs`, `mod.rs` | `0` B-frames (`DefaultBPictureCount=0`), `LowLatencyMode=true`, `HighResTimerGuard` (`1 ms`) y timestamps anclados al reloj monotónico real incluso durante reconexiones DXGI. |
| **Atajos globales y tonos (`Hotkeys`)** | `Settings → Hotkeys` (`VANTALIVE_VERIFY_TAB=hotkeys`) | `crates/platform/src/windows/hotkeys.rs` | Win32 `RegisterHotKey` en hilo dedicado (`Alt+F10` clip, `Alt+F9` grabar, `Alt+M` mute mic). |
| **Escala UI, Idioma y Bandeja (`General`)** | `Settings → General` (`VANTALIVE_VERIFY_TAB=general`) | `src/config.rs`, `src/ui_gpui_windows.rs`, `crates/platform/src/windows/tray.rs` | `Settings window size` (`Compact/Normal/Large`), `Interface & text size` (`92%–125%` vía `rem_size`), System Tray con icono de estado dinámico y guardia single-instance. |
