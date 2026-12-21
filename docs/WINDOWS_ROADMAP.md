# Midulive Windows Port — Roadmap

Estado vivo del port de Midulive (macOS → Windows) en la rama `windows-port`.
**Regla:** al cerrar cualquier hito, marca `[x]` aquí con su commit SHA y verifica con `python .agents/skills/verify-midulive/scripts/verify.py --all`.

## Fase 1 — Base de compilación y núcleo portable
- [x] **Hito 1:** Condicionar `build.rs` y `crates/platform` para Windows (`x86_64-pc-windows-msvc`). (`e5202a9`)
- [x] **Hito 2:** Compilar y pasar tests del núcleo portable (`config`, `i18n`, `oauth`, `flv`, `rtmp`, `output`, `recorder` MP4, `voice`) en Windows + corregir URLs `file:///` en `src/config.rs`. (`e5202a9`)

## Fase 2 — Grabador nativo GPU zero-copy en Windows (CLI / `--selftest`)
- [x] **Hito 3.1:** Dispositivo Direct3D 11 hardware (`video_support=true`) + detector Media Foundation H.264/HEVC (`AMDh264Encoder`). (`0ca3a4c`)
- [x] **Hito 3.2:** Encoder H.264 hardware (`IMFDXGIDeviceManager` zero-copy NV12 → AVCC) conectado al muxer MP4 nativo (`--selftest`). (`0ca3a4c`)
- [x] **Hito 3.3:** Captura real de pantalla DXGI Desktop Duplication + conversión BGRA→NV12 en GPU (`ID3D11VideoProcessor`, `--selftest --display`). (`135bccd`)
- [x] **Hito 3.4:** Audio real del sistema (WASAPI loopback) + encoder AAC-LC Media Foundation sincronizado en MP4 A/V. (`da8b86a`)
- [x] **Verificación:** Skill determinista `.agents/skills/verify-midulive/` con auditoría binaria de boxes MP4 (`ftyp`, `mdat`, `moov`, `avc1`, `mp4a`). (`d7e3599`)
- [x] **Hito 3.5:** Enumeración de dispositivos DXGI/WASAPI (`--selftest --list`) y comprobación real de espacio libre en disco (`GetDiskFreeSpaceExW`). (`f380b00`)
- [x] **Hito 3.6:** Mezclador de audio Windows (WASAPI loopback + micrófono `--mic`, integrando `src/engine/voice.rs` y protección anti-clipping). (`windows-port`)
- [x] **Hito 3.7:** Captura de cámara web (Media Foundation `IMFSourceReader`) y captura de ventana específica (`Windows.Graphics.Capture`). (`windows-port`)

## Fase 3 — Interfaz gráfica (UI) en Windows
- [x] **Hito 4.1:** Plan técnico de UI Windows (`docs/WINDOWS_UI_PLAN.md`): evaluar GPUI backend Windows (D3D11/Direct2D) vs UI nativa ligera v1 para grabador. (`98d4708`)
- [x] **Hito 4.2:** Ventana funcional v1 en Windows (modo ligero Win32 + preview D3D11 zero-copy, selector de monitor/audio, botón Grabar/Detener). (`7cf51f4`)
- [x] **Hito 4.3 (UI-1):** Habilitar `gpui-kit` + `gpui-pre-windows` en Windows y ventana base `--gpui` con tema oscuro/morado y selector de calidad. (`windows-port`)
- [x] **Hito 4.4 (UI-2):** Conectar el motor real de grabación (calidad 1080p60/1080p30/720p60/720p30, audio sistema + mic, vúmetros reales) y preview en vivo dentro de la ventana GPUI (`--gpui`). (`windows-port`)
- [x] **Hito 4.5 (UI-3 — Paridad visual Midulive):** Cargar `AppAssets` (iconos SVG Lucide y logos), pulir bordes, tipografía, botones, sliders de volumen, toggles y vúmetros degradados para igualar la elegancia del Midulive original, y establecer GPUI como UI por defecto en Windows (`--lite` para Win32). (`windows-port`)
- [x] **Hito 4.6 (UI-4 — Compositor multicapa GPU, Escenas, 6 fuentes y Vista Dual):** Evolucionar `CanvasCompositor` D3D11 a compositor multicapa (`crates/platform/src/windows/compositor.rs`) con alpha blending, rotación, esquinas redondeadas SDF, caché GPU por `(id, version)` y lienzo secundario opcional Vertical (`1080×1920`); activar en `src/ui_gpui_windows.rs` + `src/overlay_raster.rs` escenas editables (inicial `"Coding"`), las 6 fuentes reales (`Background`, `Code editor`, `Logo`, `Title`, `Checklist`, `Chat`), lienzo interactivo de 8 manijas para cualquier fuente y vista dual Horizontal/Vertical lado a lado. (`windows-port`)
- [x] **Hito 4.7 (UI-5 — Pulido tipográfico, paridad 1:1 y Settings avanzado):** Tipografía moderna Windows (`Inter`/`Geist`/`Segoe UI Variable` a `14px` base + `tabular_figures()` + pesos consistentes en `overlay_raster.rs`), panel `SOURCES` limpio con 2 iconos por fila y acciones en cabecera, columna `DESTINATIONS` 1:1 (YouTube, Twitch, Kick, TikTok Vertical, Instagram Vertical), y modal de `Settings` con 4 pestañas (**Vídeo**, **Grabación**, **Audio**, **General**) conectado a resolución/FPS/bitrate H.264/AAC personalizados. (`windows-port`)
- [x] **Hito 4.8 (UI-6 — Fuente `Geist` TTF embebida, Settings Simple/Avanzado y Modo Gaming Valorant):** Fuentes oficiales `Geist` (Regular/Medium/SemiBold/Bold, SIL OFL) incrustadas vía `include_bytes!`, registradas en GPUI (`add_fonts`) y usadas en `overlay_raster.rs` + paridad tipográfica `SCENES`/`SOURCES` (`13.5px` Regular/Medium, cabeceras `11px` uppercase semibold con tracking); selector **Simple / Avanzado** en Settings con 4 presets en 1 clic (`Gaming / Valorant`, `Equilibrado`, `Alta calidad`, `Ligero`) y modo avanzado completo (`2,000–30,000 kbps`, WASAPI, `VoiceChain`, Modo Gaming); suspensión real de `preview_readback_loop` y copias `bgra_output` al minimizar o grabar en Modo Gaming (100% pipeline en VRAM + aviso discreto en lienzo). (`windows-port`)
- [x] **Hito 4.9 (Rebrand Val-Live + cumplimiento GPL-3.0 § 7 / NOTICE.md / TRADEMARKS.md):** Nombre propio **Val-Live** en ventana, `TitleBar` (`Val-Live / Coding`), grabaciones MP4 en Windows y textos UI; ícono SVG original `resources/icons/val-live.svg` usado en `TitleBar`, pestaña *Acerca de* y fuente `Logo` por defecto; pestaña **Acerca de / About** con atribución exacta `Based on Midulive by midudev (https://github.com/midudev/midulive)` y licencia GNU GPL v3; `README.md` actualizado para Val-Live. (`windows-port`)
- [x] **Hito 4.10 (Eficiencia de grabación, HEVC H.265, audio multipista MP4 y Noise Gate +20 dB):** Control de bitrate real en `h264_encoder.rs` (eliminado `CODECAPI_AVEncCommonQuality` en CBR, fijados `MeanBitRate`/`MaxBitRate`/`GOPSize = fps * 2`, verificado `1.00x` en AMD RX 7600); soporte hardware **HEVC (H.265)** (`MFVideoFormat_HEVC` con fallback a H.264, parser Annex-B VPS/SPS/PPS → `hvcC` + selector en Settings y preset `Gaming / Valorant` HEVC); grabación **MP4 multipista** opcional (3 pistas `mp4a`: Mezcla + Juego + Micrófono post-`VoiceChain`); ganancia de micrófono hasta `+20 dB` (`10.0x`, protegida por `Limiter`) y **Noise Gate DSP** ligero con umbral configurable en Settings → Audio. (`windows-port`)

## Fase 4 — Multistream y paridad completa
- [ ] **Hito 5.1:** Conectar `rtmp.rs`, `output.rs`, `twitch/` y `youtube/` al motor Windows (multistream simultáneo + grabación).
- [ ] **Hito 5.2:** Fuentes avanzadas (WebView2 para navegador, texto/overlays, segmentación de fondo opcional DirectML/ONNX).
- [ ] **Hito 5.3:** Preview zero-copy nativo en GPUI (`PaintSurface` con `HANDLE` DXGI compartido en `gpui-pre-windows`, eliminando por completo el readback GPU→CPU para 0 ms de latencia visual al arrastrar).
