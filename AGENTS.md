# Midulive Windows Port — AGENTS.md

Guía operativa para agentes trabajando en el port de **Midulive** (Rust, originalmente macOS 14+ / Apple Silicon) hacia **Windows**.

## 1. Arquitectura y fronteras
- **Regla de oro de seguridad:** `src/main.rs` declara `#![forbid(unsafe_code)]`. Todo FFI `unsafe` (macOS o futuro Windows Win32/COM/DirectX) vive exclusivamente en `crates/platform/` con comentario `// SAFETY:`.
- **Núcleo portable (Rust puro):** `src/config.rs`, `src/i18n.rs`, `src/oauth.rs`, `src/twitch/`, `src/youtube/`, `src/engine/rtmp.rs`, `src/engine/flv.rs`, `src/engine/output.rs`, `src/engine/recorder.rs`.
- **Capa nativa macOS a abstraer/reemplazar en Windows:**
  - Compositor GPU: `Metal` + `IOSurface` → Direct3D 11/12 o `wgpu`
  - Encoding: `VideoToolbox` → Media Foundation / NVENC / AMF / QuickSync
  - Captura: `ScreenCaptureKit` + `AVFoundation` → `Windows.Graphics.Capture` + WASAPI + Media Foundation
  - Audio AAC: `AudioToolbox` → Media Foundation AAC / encoder portable
  - Web source: `WKWebView` → WebView2
  - Segmentación de fondo: `Vision` → opcional en v1 (futuro ONNX Runtime / DirectML)
  - UI: `vendor/gpui-pre-apple` (Metal) → evaluar backend Windows de GPUI

## 2. Principios de ingeniería (estilo `pstack`)
1. **Inspecciona antes de editar:** lee `docs/WINDOWS_ROADMAP.md`, `docs/FEATURE_MAP.md` (mapa de pantallas, flags de prueba y archivos clave), revisa `git log -n 5 --oneline` y corre scripts de diagnóstico antes de proponer cambios. Al cerrar un hito, marca `[x]` en `docs/WINDOWS_ROADMAP.md`.
2. **Alinea antes de picar código (`in-your-own-words`):** ante pedidos ambiguos o con varios cambios de UX, resume el plan en tus propias palabras y confirma antes de editar.
3. **Separa lo determinista de lo no determinista:** nunca escanees manualmente 50 archivos si existe un script en `.agents/skills/*/scripts/`. Usa scripts para inventarios, compilación y tests; reserva el razonamiento para diseño de `trait`s y debugging.
4. **Escalera de verificación obligatoria (`VERIFY` + `show-me-your-work`):** ninguna tarea está terminada sin evidencia ejecutable del nivel adecuado (siempre el más barato que pruebe realmente el cambio):
   - **Nivel 1 (lógica / backend / refactor):** `python .agents/skills/verify-midulive/scripts/verify.py --doctor --unit` (`0` warnings, `0` errores de `clippy::undocumented_unsafe_blocks`, tests en verde).
   - **Nivel 2 (UI / modales / tipografía / colores / compositor):** Nivel 1 + captura real `.png` de la ventana abierta inspeccionada visualmente con `read_file`, comprobando explícitamente:
     - ningún texto cortado o desbordado (todo `flex_1()` con texto lleva `.min_w_0()`),
     - ningún botón con texto apretado (usar `.small()` en modales, nunca `.xsmall()` salvo iconos puros),
     - márgenes y aire suficientes dentro de paneles y modales (estilo limpio y minimalista con `gap` y `padding` generosos, evitando líneas huérfanas o controles pegados; mantener `Settings window size` y `Interface & text size` escalando `rem_size`).
   - **Nivel 3 (movimiento / drag / vídeo A/V / encoder):** Nivel 1 + `verify.py --all` (MP4 binario verificado) o clip corto `.mp4` (3–5 s a `1 FPS`) inspeccionado con `read_file`.
5. **Cambios incrementales y limpios:** arregla causas raíz, no parches superficiales. Mantén los diffs pequeños y enfocados por fase.
6. **Licencia y marca:** este repo es GPL-3.0 con términos adicionales (`NOTICE.md`, `TRADEMARKS.md`). El fork se llama **VantaLive**, usa `resources/icons/vantalive.svg` y acredita *"Based on Midulive by midudev (https://github.com/midudev/midulive)"*.

## 3. Convenciones del código
- **Idioma en UI:** toda cadena visible usa `tr("Español", "English")` o `trf!(...)`. Logs y CLI (`--selftest`) van en inglés.
- **Comandos de verificación (dejan evidencia visible en `dist/verify-evidence/`, ignorada por Git — no borrar al terminar):**
  - Rápido: `python .agents/skills/verify-midulive/scripts/verify.py --doctor --unit`
  - Completo (hitos / release): `python .agents/skills/verify-midulive/scripts/verify.py --all`
  - Clippy unsafe: `cargo clippy -p midulive-platform --all-targets -- -D clippy::undocumented_unsafe_blocks`
- **Auditoría determinista de acoplamiento macOS:**
  - `python .agents/skills/macos-port-audit/scripts/audit_macos_coupling.py`
