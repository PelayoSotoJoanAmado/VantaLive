# Plan Técnico de UI en Windows (`docs/WINDOWS_UI_PLAN.md`)

**Rama:** `windows-port`  
**Hito asociado:** `Hito 4.1` (evaluación y decisión de arquitectura UI antes de `Hito 4.2` y `Fase 4`)  
**Restricción invariante:** `src/main.rs` mantiene `#![forbid(unsafe_code)]`; todo FFI `unsafe` (Win32, COM, DXGI, Direct3D 11, Direct2D/DirectWrite) vive exclusivamente en `crates/platform/src/windows/` con comentarios `// SAFETY:`.

---

## 1. Auditoría técnica del código actual

### 1.1 `src/ui/` (23 archivos, 16,627 LOC)

Actualmente `src/ui` está compilado exclusivamente bajo `#[cfg(target_os = "macos")]` en `src/main.rs` (línea 25). Su inventario por archivo es:

| Archivo | LOC | Responsabilidad principal |
|---|---:|---|
| `src/ui/main_view.rs` | 4,267 | `Shell`, `MainView`, `Dock`, preview interactivo con manipulación de escenas/fuentes, barra superior (`TitleBar`) y barra de estado |
| `src/ui/dialogs.rs` | 1,884 | Diálogos para añadir/editar fuentes (pantalla, ventana, cámara, imagen, vídeo, texto, color, cuenta atrás, chat, navegador, alertas) |
| `src/ui/settings.rs` | 1,638 | Ajustes con 6 pestañas (Emisión, Salida, Vídeo, Audio, Grabación, General/Ratón) |
| `src/ui/live_panel.rs` | 1,294 | Panel lateral de directo, estado de chat Twitch/YouTube, envío de mensajes, zoom de chat |
| `src/ui/chat.rs` | 1,160 | Entidad `Chat` combinada (Twitch + YouTube), badges e insignias |
| `src/ui/twitch.rs` | 1,015 | Entidad `Twitch`, OAuth, chat IRC/EventSub, espectadores y alertas |
| `src/ui/ui_tests.rs` | 1,013 | Tests headless de integración UI (`#[gpui_kit::test]`) |
| `src/ui/youtube.rs` | 695 | Entidad `YouTube`, OAuth, LiveChat polling |
| `src/ui/update.rs` | 676 | Entidad `Updater` y UI de descarga/reinicio de versión |
| `src/ui/mod.rs` | 469 | Arranque `ui::run()`, `AppAssets`, tema `apply_theme()`, `bind_keys()`, `set_menus()`, `AppIcon`, utilidades (`dropdown`, `pick_path`, `steady`) |
| `src/ui/history.rs` | 414 | Pila `History` de deshacer/rehacer de escenas y fuentes |
| `src/ui/meters.rs` | 318 | Entidad `Meters` (~60 Hz), balística de picos (`hold`, `follow`) y escala de color dB |
| `src/ui/gpu.rs` | 281 | Indicador de estado GPU y panel `GpuPanel` |
| `src/ui/mouse_tests.rs` | 280 | Tests headless de ratón/teclado (`VisualTestContext`) |
| `src/ui/ui_tests/canvases.rs` | 258 | Tests headless de lienzo horizontal + vertical |
| `src/ui/ui_tests/editing.rs` | 215 | Tests headless de edición/recorte/copiar-pegar |
| `src/ui/chat/twitch_alerts.rs` | 189 | Renderizado de alertas de Twitch en chat |
| `src/ui/accounts.rs` | 143 | Helpers async (`blocking_named`) para hilos de API de cuentas |
| `src/ui/clipboard.rs` | 112 | Portapapeles interno `Clip::{Scene, Source}` |
| `src/ui/ui_tests/bench.rs` | 99 | Microbenchmarks de coste de frame (`ui_frame_costs`) |
| `src/ui/measured.rs` | 82 | Wrapper `Measured` para dimensionado de diálogos cacheados |
| `src/ui/about.rs` | 65 | Diálogo «Acerca de Midulive» (avisos GPL-3.0 y `NOTICE.md`) |
| `src/ui/test_support.rs` | 60 | Utilidades headless (`open_shell`, `frame`, `drawer`, `test_config`, `local_dest`) |

**Uso de `gpui-kit = "0.10.0"` y suite de pruebas:**
- La UI consume extensivamente `gpui_kit::component::*`: `Button`, `Slider`/`SliderState`, `Switch`, `Input`/`InputState`, `Tab`/`TabBar`, `DialogAction`/`DialogClose`/`DialogFooter`, `PopupMenu`/`PopupMenuItem`/`DropdownMenu`/`ContextMenuExt`, `ResizableState`/`h_resizable`/`resizable_panel`, `MessageScroller`/`MessageScrollerState`, `Notification`, `Tooltip`, `TitleBar`, `Theme`/`ThemeMode`, `ScrollableElement` y `WindowExt`.
- Dispone de **57 tests `#[gpui_kit::test]`** distribuidos entre `ui_tests.rs`, `mouse_tests.rs`, `live_panel.rs`, `chat.rs` y `ui_tests/{canvases,editing,bench}.rs`, ejecutados de forma headless con `TestAppContext` y `VisualTestContext` sin ventana del SO.

**Puntos concretos de acoplamiento a macOS en `src/ui/`:**
1. **Motor macOS-only (`crate::engine`):** `src/engine/mod.rs` compila condicionalmente bajo `#[cfg(target_os = "macos")]` los módulos `Engine`, `Stats`, `DestStats`, `FrameHealth`, `compositor`, `devices` (`DeviceInfo`, `ShareableContent`), `enhanced::EnhancedState`, `gpu` (`Renderer`, `Thermal`, `EncoderStatus`, `Finding`, `Fix`), `sys::PixelBuffer`, `capture`, `audio`, `browser`, `media` y `segment`. Hoy `main_view.rs`, `dialogs.rs`, `settings.rs`, `meters.rs`, `chat.rs` y `gpu.rs` importan directamente estos tipos, que no existen en `#[cfg(target_os = "windows")]`.
2. **Preview de vídeo acoplado a `CVPixelBuffer` (`Surface`):** En `src/ui/main_view.rs` (líneas 2452–2521), el preview obtiene `ArrayVec<(Canvas, crate::engine::sys::PixelBuffer), 2>` de `self.engine.preview_frame(*c)` y lo dibuja llamando `window.paint_surface(*rect, frame.0.clone())`. En `src/engine/sys.rs`, `PixelBuffer` es `platform::cv::PixelBuffer` (`CFRetained<CVPixelBuffer>`).
3. **FFI / frameworks Apple directos en `src/ui/`:**
   - `src/ui/main_view.rs`: llama a `objc2::rc::autoreleasepool(...)` (línea 333), `::platform::cg::{active_displays, display_uuid}` (líneas 659–663) y `::platform::input::MouseButtonHook` (línea 195, 985).
   - `src/ui/settings.rs`: usa `::platform::input::{has_permission, request_permission, PERMISSION_SETTINGS_URL}` (líneas 1460, 1524–1525).
   - `src/ui/gpu.rs`: define `const BATTERY_SETTINGS: &str = "x-apple.systempreferences:com.apple.Battery-Settings.extension"` (línea 17) y muestra cadenas fijas de Metal, VideoToolbox e IOSurface (`"GPU: sin Metal"`, `"VideoToolbox H.264"`, `"IOSurface"`).
4. **Convenciones de ventana, menú y teclado macOS:**
   - `src/ui/mod.rs`: `WindowOptions` pasa `traffic_light_position: Some(...)` dentro de `TitlebarOptions` (línea 366), registra barra de menú global estilo macOS con `cx.set_menus([Menu::new("Midulive")...])` (línea 321), y define atajos `cmd-*` (`cmd-q`, `cmd-,`, `cmd-shift-s`, `cmd-shift-r`, `cmd-1..9`, `cmd-+`, `cmd--`, `cmd-z`, `cmd-shift-z`, `cmd-c`, `cmd-v`). También aparecen `cmd-*` explícitos en `src/ui/live_panel.rs` (líneas 1157, 1159) y `src/ui/mouse_tests.rs` (líneas 93, 98, 100).
5. **Módulos de producto aún restringidos a macOS en `src/main.rs`:** `mod twitch`, `mod youtube`, `mod update`, `mod obs_import` están bajo `#[cfg(target_os = "macos")]` en `src/main.rs` (líneas 14–25) aunque gran parte de la lógica HTTP/OAuth de `twitch`/`youtube` sea Rust portable, lo que impide compilar `ui/{twitch,youtube,update,live_panel,chat}.rs` en Windows sin habilitar o desacoplar esos módulos.

---

### 1.2 `vendor/gpui-pre/` y `vendor/gpui-pre-apple/`

1. **`vendor/gpui-pre/` (`gpui-pre = "0.3.12"`, snapshot de `zed@d2a4fb6`):**
   - `MIDULIVE.md` documenta dos parches de rendimiento mantenidos en `[patch.crates-io]`:
     - `src/tab_stop.rs`: inserción O(1) en `Vec` y ordenación bajo demanda en `next`/`prev` (en lugar de mantener un `SumTree` ordenado en cada frame por cada elemento enfocable).
     - `src/view.rs`, `src/window.rs`, `src/text_system/line_layout.rs`: soporte de vistas cacheadas anidadas (`Window::reuse_prepaint` / `reuse_paint`) para evitar que reconstruir un contenedor (`Dock`) invalide sus columnas hijas cacheadas (`Meters`, controles de audio, estado de destinos).
   - `src/svg_renderer.rs`: rasterización portable con `usvg` + `resvg` (en Windows usa `Segoe UI Emoji`, `Segoe UI Symbol`).
   - `src/platform/scap_screen_capture.rs`: wrapper opcional detrás de `feature = "screen-capture"` (`zed-scap`) para Linux/Windows, orientado a `ScreenCaptureFrame` (`scap::frame::Frame`) por CPU/callbacks, ajeno al pipeline zero-copy `GpuDevice` / `DesktopCapture` de `midulive-platform`.
   - **Brecha bloqueante en `Surface` / `paint_surface`:** En `vendor/gpui-pre/src/elements/surface.rs` (`SurfaceSource`, `pub fn surface`), `vendor/gpui-pre/src/scene.rs` (`PaintSurface`) y `vendor/gpui-pre/src/window.rs` (`Window::paint_surface`), el primitivo de superficie de vídeo está compilado **únicamente** para `#[cfg(any(target_os = "macos", target_os = "ios"))]` con `CFRetained<CVPixelBuffer>`. En Windows, `fn surface(...)` y `Window::paint_surface(...)` **no existen**, y `Surface::paint` es un no-op (`_ => {}`).

2. **`vendor/gpui-pre-apple/` (`gpui-pre-apple = "0.3.12"`):**
   - `src/gpui_apple.rs`, `src/display_link.rs` (`MetalFrameSource` sobre `CAMetalDisplayLink`), `src/text_system.rs` (`AppleTextSystem` sobre CoreText + `zed-font-kit`).
   - `src/metal_renderer.rs` y `src/shaders.metal`: `draw_surfaces` y los shaders `surface_vertex` / `surface_fragment` implementan renderizado zero-copy de `CVPixelBuffer` mediante `CVMetalTextureCache`. Según `vendor/gpui-pre-apple/MIDULIVE.md`, Midulive parcheó `metal_renderer.rs` y `shaders.metal` para soportar **NV12 video-range BT.709** (salida directa del compositor/programa) además del BT.601 full-range de Zed upstream.

---

### 1.3 `Cargo.toml`, `Cargo.lock` y dependencias Windows de GPUI

- En `Cargo.toml`, `gpui-kit = "0.10.0"` y las dev-dependencies de `gpui-pre` están bajo `[target.'cfg(target_os = "macos")']`.
- En `Cargo.lock`, `gpui-kit 0.10.0` depende de `gpui-pre-platform 0.3.12` y `gpui-component 0.10.0`.
- `gpui-pre-platform 0.3.12` en Windows arrastra **`gpui-pre-windows 0.3.12`** (renderer Direct2D / Direct3D 11 / DirectWrite con ventana Win32 propia) y también aparece **`gpui-pre-wgpu 0.3.12`** en el grafo (vía `gpui-pre-web` / `gpui-pre-linux`).
- **Incompatibilidad de versiones del crate `windows` en `Cargo.lock`:**
  - `crates/platform/Cargo.toml` (`midulive-platform`) usa **`windows = "0.61"`** (`0.61.3` en `Cargo.lock`).
  - `gpui-pre-windows 0.3.12` usa **`windows = "0.62.2"`** (`windows-core 0.62.2`).
  - `gpui-component 0.10.0` usa **`windows = "0.58.0"`** (y otra dependencia transitiva usa `0.57.0`).
  - Debido a que `windows 0.61` y `windows 0.62` son tipos COM incompatibles a nivel de sistema de tipos de Rust (`windows::Win32::Graphics::Direct3D11::ID3D11Texture2D` de `0.61` != `ID3D11Texture2D` de `0.62`), **no es posible pasar directamente un `&ID3D11Texture2D` ni un `&ID3D11Device` de `midulive-platform` a `gpui-pre-windows`** sin puente FFI/handle compartido (`HANDLE` DXGI / puntero COM `Raw`) o alinear `midulive-platform` a `windows 0.62` y parchear/vendorear `gpui-pre-windows`.

---

### 1.4 `crates/platform/src/windows/` (infraestructura GPU y captura ya operativa)

El backend Windows ya dispone de captura, procesado, mezcla de audio y codificación hardware zero-copy verificados:
- **`gpu.rs` (`GpuDevice`):** Crea `ID3D11Device` + `ID3D11DeviceContext` hardware (`D3D_FEATURE_LEVEL_11_1` / `11_0`) con flags **`D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT`** y activa **`ID3D11Multithread::SetMultithreadProtected(true)`**. Expone `device() -> &ID3D11Device`, `context() -> &ID3D11DeviceContext` e `info() -> &AdapterInfo`.
- **`capture.rs` (`DesktopCapture`):** Usa `IDXGIOutput1::DuplicateOutput` y `ID3D11VideoProcessor::VideoProcessorBlt` para convertir BGRA → NV12 en VRAM. La textura resultante `nv12_output: ID3D11Texture2D` (`DXGI_FORMAT_NV12`, `D3D11_USAGE_DEFAULT`) se crea con **`BindFlags: D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE`** (`capture.rs:136`). Al tener `D3D11_BIND_SHADER_RESOURCE`, un pixel shader D3D11 en el mismo `GpuDevice` puede crear dos `ID3D11ShaderResourceView` (`DXGI_FORMAT_R8_UNORM` para el plano Y y `DXGI_FORMAT_R8G8_UNORM` para el plano UV) y renderizar directamente al backbuffer BGRA de un `IDXGISwapChain1` sin ninguna transferencia GPU→CPU→GPU.
- **`devices.rs`:** Ya expone `enumerate_displays(&GpuDevice) -> Result<Vec<DisplayInfo>, String>`, `enumerate_audio_devices(AudioFlow) -> Result<Vec<AudioDeviceInfo>, String>` y `free_space_bytes(&Path) -> Option<u64>`.
- **`h264_encoder.rs`, `aac.rs`, `audio_capture.rs`, `mixer.rs`:** `WindowsH264Encoder` acepta directamente `&ID3D11Texture2D` vía `IMFDXGIDeviceManager` + `MFCreateDXGISurfaceBuffer`; `WasapiCapture` (`system_loopback` y `microphone_device`) + `WindowsAudioMixer` + `WindowsAacEncoder` alimentan `crate::engine::recorder::Recorder` hacia MP4 nativo.

---

## 2. Comparativa técnica concreta: Opción A vs Opción B

### Opción A — Portar GPUI (`gpui-pre-windows` + `gpui-kit`) para reutilizar/abstraer `src/ui/`

Consiste en habilitar `gpui-kit = "0.10.0"` en Windows, vendorear y parchear `gpui-pre-windows = "0.3.12"` (como ya se hizo con `gpui-pre-apple`) para implementar `Surface` / `PaintSurface` con texturas D3D11 NV12 BT.709, y abstraer `src/engine/` + `src/ui/` para que compilen en Windows y macOS.

- **Qué se reutiliza:** Layout declarativo, tema oscuro/paleta (`apply_theme`, `palette`), `gpui-kit` widgets, `History`, `Clipboard`, `Meters`, `About`, paneles de edición, lógica de `Settings`/`Dialogs` y gran parte de los 57 tests `#[gpui_kit::test]`.
- **Bloqueantes reales antes de ver el primer frame de preview en Windows:**
  1. `gpui-pre` (`surface.rs`, `scene.rs`, `window.rs`) y `gpui-pre-windows` (renderizador D3D11/Direct2D de Zed) **no implementan `PaintSurface` ni conversión NV12 BT.709 en Windows**. Además, `gpui-pre-windows` posee su propio `ID3D11Device` interno (`windows 0.62`), distinto del `GpuDevice` (`windows 0.61`) de `midulive-platform`.
  2. Compartir `nv12_output` sin copiar por CPU exige crear la textura con `D3D11_RESOURCE_MISC_SHARED` / `D3D11_RESOURCE_MISC_SHARED_NTHANDLE` + `IDXGIKeyedMutex` (o unificar `ID3D11Device` / alinear `windows` crate a `0.62`), e inyectar un pipeline D3D11 HLSL NV12→RGB BT.709 dentro de `gpui-pre-windows`.
  3. Compilar `src/ui/` en Windows exige abstraer `crate::engine::{Engine, Stats, compositor, devices, enhanced, gpu, sys::PixelBuffer}` (~16k LOC de UI dependen de ello), adaptar `TitleBar` (`traffic_light_position` es no-op en Windows pero el chrome de ventana Win32 necesita botones/hit-testing propios), mapear menús globales (`cx.set_menus` en macOS vs barra integrada en Windows) y convertir atajos `cmd-*` a `secondary-*` / `ctrl-*`.
  4. Habilitar o stubear `twitch`, `youtube`, `update`, `::platform::cg`, `::platform::input`, `objc2::rc::autoreleasepool` y URLs `x-apple.systempreferences:`.

### Opción B — UI nativa ligera v1 para el grabador Windows (Win32 + `IDXGISwapChain1` / D3D11 zero-copy + Direct2D/DirectWrite o controles Win32)

Consiste en implementar en `crates/platform/src/windows/` una ventana Win32 encapsulada tras una API 100% segura para `src/` (manteniendo `#![forbid(unsafe_code)]`), cuyo lienzo central es un **`IDXGISwapChain1`** (flip model `DXGI_SWAP_EFFECT_FLIP_DISCARD`) creado directamente sobre el **`GpuDevice` (`ID3D11Device`) ya existente**, con un panel de control lateral/inferior para selección de monitor, dispositivos de audio (sistema + micrófono + ganancia/mute), vúmetros en vivo (`MixerPeaks`) y botón Grabar/Detener conectado al pipeline A/V de `Hito 3.1–3.6` (`DesktopCapture` + `WindowsH264Encoder` + `WasapiCapture` + `WindowsAudioMixer` + `WindowsAacEncoder` + `Recorder`).

- **Cómo funciona el preview zero-copy:** El hilo de captura escribe `nv12_output` (ya creada con `D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE`). Un shader HLSL mínimo (vertex + pixel shader NV12 BT.709/BT.601 compilado con `D3DCompile` en init o bytecode precompilado) muestrea los planos Y (`R8_UNORM`) y UV (`R8G8_UNORM`) de la textura en VRAM y dibuja directamente sobre el `ID3D11RenderTargetView` del backbuffer de `IDXGISwapChain1` preservando aspect ratio (letterbox/pillarbox). Cero copias GPU→CPU, cero duplicación de `ID3D11Device`, cero conflicto `windows 0.61` vs `0.62`.
- **Controles UI:** En v1 (`Hito 4.2`), controles nativos Win32 (`ComboBox`, `Button`, `Static`, `TrackBar` o panel pintado con Direct2D/DirectWrite sobre una región hija/render target DXGI) con soporte de tema oscuro (`DWMWA_USE_IMMERSIVE_DARK_MODE` + `SetWindowTheme("DarkMode_Explorer")`) o dibujo Direct2D limpio para vúmetros y botones sin parpadeo.
- **Coste a medio plazo (divergencia):** Esta UI v1 no comparte código visual con `src/ui/` (16.6k LOC de macOS). Cuando se alcance la `Fase 4` (`Hito 5.1` multistream y `Hito 5.2` escenas múltiples, overlays, chat combinado), habrá que decidir si se evoluciona sobre GPUI (una vez exista `Engine` portable) o se consolida una UI nativa/WebView2.

### Tabla comparativa

| Criterio | Opción A: GPUI (`gpui-pre-windows` + `gpui-kit`) | Opción B: UI nativa ligera v1 (Win32 + D3D11 `IDXGISwapChain1` + Direct2D/Win32) |
|---|---|---|
| **Esfuerzo hasta Hito 4.2 funcional** | **Alto (6–10 semanas):** requiere abstraer `Engine`/dispositivos/GPU, portar/desacoplar `src/ui/`, vendorear `gpui-pre-windows`, implementar `PaintSurface` NV12 BT.709 y resolver `windows 0.61/0.62`. | **Bajo–Medio (1–2 semanas):** se apoya directamente en `GpuDevice`, `DesktopCapture`, `devices.rs`, `WindowsH264Encoder`, `WindowsAacEncoder`, `WindowsAudioMixer` y `Recorder` ya terminados. |
| **Preview GPU zero-copy** | **Complejo:** `gpui-pre` restringe `Surface` a macOS/iOS; `gpui-pre-windows` crea otro `ID3D11Device` (`windows 0.62`). Requiere `CreateSharedHandle` + `IDXGIKeyedMutex` + shader HLSL nuevo en un fork de `gpui-pre-windows`. | **Nativo e inmediato:** usa el mismo `ID3D11Device` de `GpuDevice`; `nv12_output` ya tiene `D3D11_BIND_SHADER_RESOURCE`; shader HLSL NV12→BGRA directo al backbuffer del swapchain. |
| **Reutilización vs divergencia con `src/ui/`** | **Alta reutilización a largo plazo** (escenas, drag/crop, chat, ajustes, i18n, tema), aunque exige refactorizar `src/ui/` para eliminar `CVPixelBuffer`, `cmd-*` y `objc2`. | **Divergencia temporal en `Fase 3`:** UI dedicada al grabador v1 (preview + dispositivos + vúmetros + grabar). No reutiliza los 16.6k LOC de `src/ui/` hasta una posible convergencia en `Fase 4`. |
| **Riesgo de dependencias / version skew** | **Alto:** `Cargo.lock` mezclaría `windows 0.57`, `0.58` (`gpui-component`), `0.61` (`midulive-platform`) y `0.62` (`gpui-pre-windows`), además de `gpui-pre-wgpu`, `resvg` x2 (`0.45.1` y `0.46.0`) y `core-text`/`objc2` transitivos en `gpui-component`. | **Muy bajo:** cero crates nuevos externos; sólo añadir features de Win32/Direct2D/DirectWrite al `windows = "0.61"` ya presente en `crates/platform/Cargo.toml`. |
| **Frontera `#![forbid(unsafe_code)]`** | **Preservada con coste de parche:** `src/` sigue 100% safe, pero el nuevo código D3D11/HLSL `unsafe` viviría en un fork `vendor/gpui-pre-windows` fuera de `crates/platform/`. | **Preservada limpiamente:** todo el `unsafe` Win32/DXGI/D3D11/D2D queda auditado dentro de `crates/platform/src/windows/` bajo `#![deny(unsafe_op_in_unsafe_fn)]` y `clippy::undocumented_unsafe_blocks`. |
| **Testabilidad (headless / UI)** | **Excelente para lógica de UI** si se migran los 57 `#[gpui_kit::test]` (`TestAppContext`), aunque las pruebas reales de `PaintSurface` D3D11 en Windows siguen requiriendo adaptador/WARP. | **Modular:** la máquina de estados, selección de dispositivos y reloj de grabación se testean en Rust puro dentro de `src/`; la conversión NV12→BGRA se testea en GPU/WARP offscreen dentro de `crates/platform/src/windows/`. |
| **Tamaño del binario y arranque** | **Mayor:** arrastra `gpui-pre`, `gpui-pre-windows`, `gpui-component`, `taffy`, `lyon`, `usvg`/`resvg`, fuentes y assets embebidos. | **Mínimo y arranque instantáneo:** binario ligero (~pocos MB adicionales), sin runtime de navegador ni árbol de dependencias UI externo. |

---

## 3. Esfuerzo estimado, riesgos técnicos y mitigaciones

### 3.1 Estimación de esfuerzo
- **Opción A completa hasta tener ventana grabando en Windows:** ~35–50 días-persona (1.5–2.5 meses):
  - Unificación/puente `windows 0.61` ↔ `0.62` + vendoring/parche de `gpui-pre-windows` con `PaintSurface` NV12 BT.709 HLSL: 8–12 días.
  - Capa de abstracción cross-platform de `src/engine/` (`Engine`, `Stats`, `devices`, `gpu`, `FrameHandle` opaco reemplazando `PixelBuffer`): 15–20 días.
  - Desacoplamiento de `src/ui/` (`cmd-*`, `Menu`, `traffic_light_position`, `gpu.rs`, `settings.rs`, `objc2`, habilitar `twitch`/`youtube`/`update`): 10–15 días.
  - Verificación de compatibilidad de `gpui-kit 0.10.0` en Windows y estabilización de la suite de 57 tests: 3–5 días.
- **Opción B (`Hito 4.2` grabador nativo v1 funcional):** ~6–10 días-persona (1.5–2 semanas):
  - Renderer D3D11 `PreviewSwapChain` (NV12 `SRV` → `IDXGISwapChain1` BGRA con shader HLSL BT.709 y soporte resize/DPI): 2–3 días.
  - Ventana Win32 + controles nativos / overlay Direct2D para vúmetros y estado (`devices.rs` + `WDA_EXCLUDEFROMCAPTURE`): 2–3 días.
  - Controlador safe en `src/` que orquesta hilos de captura/preview/grabación y pruebas automatizadas: 2–4 días.

### 3.2 Riesgos técnicos concretos y mitigaciones

1. **Incompatibilidad `windows 0.61` vs `0.62` y aislamiento de `ID3D11Device` en GPUI**
   - *Riesgo:* `crates/platform` usa `windows = "0.61"` (`0.61.3`) mientras `gpui-pre-windows 0.3.12` usa `windows = "0.62.2"`. Además GPUI instancia su propio `ID3D11Device` sin `D3D11_CREATE_DEVICE_VIDEO_SUPPORT`, por lo que no puede ejecutar `ID3D11VideoProcessor` ni recibir punteros `ID3D11Texture2D` directos de `DesktopCapture`.
   - *Mitigación:* En **Opción B**, todo corre en `windows 0.61` sobre el mismo `GpuDevice` (`D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT`), eliminando el problema de raíz. Si en el futuro (`Fase 4`) se adopta **Opción A**, actualizar `crates/platform` a `windows = "0.62"` y añadir en `gpui-pre-windows` apertura de texturas compartidas (`CreateSharedHandle` + `OpenSharedResource1` + `IDXGIKeyedMutex`) o inyección del `ID3D11Device` externo.

2. **Auto-captura recursiva («efecto espejo infinito») en DXGI Desktop Duplication**
   - *Riesgo:* Cuando la ventana de Midulive está visible sobre el mismo monitor que captura `IDXGIOutputDuplication`, el preview se captura a sí mismo recursivamente.
   - *Mitigación:* Aplicar `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)` (`windows::Win32::UI::WindowsAndMessaging`) inmediatamente tras crear el `HWND` (disponible desde Windows 10 v2004 / build 19041). Si la llamada falla (build antiguo o entorno virtualizado sin DWM compatible), registrar `[WARN]` y mostrar aviso discreto en la UI sin abortar la ejecución.

3. **Contención entre el hilo de UI (Win32 message loop) y el hilo de captura/codificación**
   - *Riesgo:* En Win32, arrastrar la ventana, abrir un menú nativo (`ComboBox`) o redimensionar dispara bucles modales en el hilo de la ventana (`WM_ENTERSIZEMOVE`), lo que congelaría la captura DXGI, el audio WASAPI o los timestamps del encoder H.264 si compartieran hilo.
   - *Mitigación:* Separar estrictamente:
     - **Hilo de captura/grabación dedicado (alta prioridad):** ejecuta el bucle determinista de 30/60 fps (`DesktopCapture::capture_nv12`, `WasapiCapture::drain_f32_into`, `VoiceChain`, `WindowsAudioMixer`, `Limiter`, `WindowsH264Encoder`, `WindowsAacEncoder`, `Recorder`) y actualiza un slot de textura compartida en VRAM protegido o un `CopyResource` a una textura NV12 de staging GPU para preview + snapshot atómico de `MixerPeaks` y contadores (`frames`, `bytes`, `elapsed`).
     - **Hilo de UI (Win32 `GetMessageW`/`PeekMessageW`):** sólo lee el último frame NV12 disponible del slot de preview (bajo `ID3D11Multithread::SetMultithreadProtected(true)` ya habilitado en `GpuDevice::new()`), ejecuta el shader NV12→BGRA hacia el swapchain y llama `Present(1, 0)` (o `0, DXGI_PRESENT_DO_NOT_WAIT` si el swapchain está ocupado). Un resize o menú modal nunca bloquea la grabación ni introduce desincronización A/V.

4. **Cambio de monitor en caliente / pérdida de `IDXGIOutputDuplication` (`DXGI_ERROR_ACCESS_LOST`)**
   - *Riesgo:* Un cambio de resolución, UAC, bloqueo de sesión o cambio de monitor seleccionado por el usuario invalida `IDXGIOutputDuplication`.
   - *Mitigación:* Añadir en `DesktopCapture` un constructor por índice de monitor (`new_for_output(gpu, output_index, out_width, out_height)`) y gestionar la recreación limpia de `DesktopCapture` desde el hilo de captura cuando cambie el monitor elegido o ante `DXGI_ERROR_ACCESS_LOST`, manteniendo viva la UI.

5. **Compatibilidad de `gpui-kit 0.10.0` en Windows (en caso de Opción A futura)**
   - *Riesgo:* En `Cargo.lock`, `gpui-component 0.10.0` declara dependencias como `core-text` y `objc2` (aunque condicionadas por plataforma en su `Cargo.toml` original) y `windows 0.58.0`; además `src/ui/` usa `cmd-*` y `TitleBar` orientados a macOS.
   - *Mitigación:* Antes de cualquier migración a GPUI en `Fase 4`, ejecutar un spike aislado (`cargo check` de `gpui-kit = "0.10.0"` en `x86_64-pc-windows-msvc`) y sustituir `cmd-*` por modificadores portables (`secondary-*` en GPUI).

---

## 4. Recomendación arquitectónica

**Recomendación: adoptar la Opción B (UI nativa ligera v1 en Win32 + `IDXGISwapChain1` / D3D11 zero-copy) para `Fase 3` (`Hito 4.2`), desacoplando el estado del motor de grabación para no bloquear el camino hacia `Fase 4`.**

### Justificación alineada con `docs/WINDOWS_ROADMAP.md`

1. **Coherencia con el estado actual del roadmap:** En `docs/WINDOWS_ROADMAP.md`, la **Fase 2** ya entrega un grabador GPU zero-copy funcional por CLI (`Hito 3.1` a `Hito 3.6`), y falta `Hito 3.7` (cámara web + `Windows.Graphics.Capture` por ventana). Aún **no existe** el compositor multi-fuente en D3D11 ni el motor unificado `Engine` en Windows. Intentar levantar `src/ui/` (16.6k LOC acoplados a `crate::engine::Engine`, `compositor`, `CVPixelBuffer` y `Surface`) en `Hito 4.2` obligaría a construir primero toda la abstracción de `Fase 4` antes de poder mostrar una ventana que grabe la pantalla.
2. **Zero-copy real desde el día 1:** `GpuDevice` (`D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT`) y `DesktopCapture::nv12_output` (`D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE`) están diseñados precisamente para alimentar tanto al encoder Media Foundation como a un shader D3D11 de preview sobre el mismo dispositivo GPU. La Opción B aprovecha esta inversión al 100% sin duplicar dispositivos ni depender de parches externos.
3. **Respeto estricto a `#![forbid(unsafe_code)]`:** Toda la superficie Win32/DXGI/D3D11 queda contenida y auditada dentro de `crates/platform/src/windows/`, con `clippy::undocumented_unsafe_blocks` en verde.
4. **Opcionalidad abierta para `Fase 4` (`Hito 5.1`–`5.2`):** Si al implementar el compositor multi-fuente y multistream en `Fase 4` se desea recuperar la paridad visual exacta con macOS (`src/ui/`), para entonces ya existirá un `Engine` cross-platform real y la inversión en `gpui-pre-windows` (`PaintSurface` NV12 + `windows 0.62`) estará amortizada; alternativamente, si la UI nativa v1 + WebView2 resulta más ligera y estable en Windows, no hay deuda de vendorización de Zed que mantener.

---

## 5. Primer hito verificable (`Hito 4.2`)

### 5.1 Alcance exacto de `Hito 4.2`
Entregar una aplicación de escritorio Windows funcional (al ejecutar `midulive.exe` sin `--selftest`) con:
1. **Ventana nativa Win32** (tema oscuro, min-size 960×600, DPI-aware, excluida de la captura DXGI mediante `SetWindowDisplayAffinity(..., WDA_EXCLUDEFROMCAPTURE)`).
2. **Preview en vivo zero-copy en GPU:** región principal renderizada vía `IDXGISwapChain1` + shader HLSL NV12 (BT.709 / full-o-video range parametrizado) → BGRA sobre el `GpuDevice` compartido, mostrando en tiempo real el monitor seleccionado incluso cuando no se está grabando.
3. **Selectores de dispositivos reales (`crates/platform/src/windows/devices.rs`):**
   - Desplegable de **Monitor** (`enumerate_displays(&gpu)`), permitiendo cambiar de salida capturada (`DesktopCapture`).
   - Desplegable de **Audio del sistema** (`enumerate_audio_devices(AudioFlow::Output)`) con toggle de mute y control de ganancia (`MixerConfig::system_gain` / `system_muted`).
   - Desplegable de **Micrófono** (`enumerate_audio_devices(AudioFlow::Input)` + opción «Ninguno») con toggle de mute y control de ganancia (`MixerConfig::mic_gain` / `mic_muted`).
   - Selección de carpeta de salida y consulta previa de espacio libre (`free_space_bytes`).
4. **Vúmetros en tiempo real y telemetría básica:** barras de nivel para Sistema, Micrófono y Máster alimentadas por `WindowsAudioMixer::take_peaks()` (~30–60 Hz) más estado de grabación (tiempo `HH:MM:SS`, MB escritos desde `Recorder::bytes`, FPS y nombre de GPU).
5. **Botón Grabar / Detener:** conectado en hilo dedicado a `WindowsH264Encoder` + `WindowsAacEncoder` + `WasapiCapture` (`system_loopback` + `microphone_device`) + `src/engine/voice.rs` (`VoiceChain`, `ClipDetector`, `Limiter`) + `WindowsAudioMixer` + `src/engine/recorder.rs` (`Recorder::start`), produciendo un `.mp4` válido y reproducible al detener.

*(Quedan explícitamente fuera de `Hito 4.2`: múltiples escenas/fuentes en lienzo, cámara web/`Hito 3.7`, multistream RTMP/`Hito 5.1`, chat/OAuth Twitch/YouTube y WebView2/`Hito 5.2`.)*

### 5.2 Disposición de módulos preservando `#![forbid(unsafe_code)]`

```text
crates/platform/src/windows/
  ├── mod.rs              # Exporta `pub mod preview; pub mod window;`
  ├── capture.rs          # Ampliar `DesktopCapture::new_for_output(&GpuDevice, output_index, w, h)` + getter de textura compartida/NV12
  ├── preview.rs          # `PreviewRenderer`: `IDXGISwapChain1`, `ID3D11VertexShader`/`ID3D11PixelShader` (NV12→BGRA), SRVs Y/UV, resize y `render_nv12(&ID3D11Texture2D)` (todo `unsafe` documentado con `// SAFETY:`)
  └── window.rs           # `WindowsAppWindow`: clase Win32, `HWND`, `WDA_EXCLUDEFROMCAPTURE`, controles nativos/D2D, cola de eventos seguros (`UiCommand` / `UiSnapshot`) y message loop

src/
  ├── main.rs             # Mantiene `#![forbid(unsafe_code)]`; en `#[cfg(target_os = "windows")]`, si no hay `--selftest`, llama `ui_windows::run()`
  └── ui_windows.rs       # 100% Rust seguro: estado de app (`Config`), máquina de estados IDLE/RECORDING, orquestación del hilo de captura/grabación, envío de `UiSnapshot` y manejo de `UiCommand`
```

**Frontera de seguridad entre `src/ui_windows.rs` y `crates/platform/src/windows/window.rs`:**
- `src/ui_windows.rs` nunca toca `HWND`, punteros COM ni tipos de `windows::*`. Sólo intercambia tipos seguros (`DisplayInfo`, `AudioDeviceInfo`, `MixerPeaks`, `UiSnapshot`, `UiCommand`, y un handle opaco seguro de frame/textura dentro de `platform::windows` si el renderer corre en el callback de pintado).
- Todo bloqueo COM/Win32 queda aislado en `crates/platform/src/windows/{preview,window}.rs` bajo `#![deny(unsafe_op_in_unsafe_fn)]`.

### 5.3 Criterios de aceptación deterministas para `Hito 4.2`

1. **Auditoría de seguridad y toolchain:**
   - `src/main.rs` conserva `#![forbid(unsafe_code)]` y `cargo check --workspace` pasa sin `unsafe` fuera de `crates/platform/`.
   - `cargo clippy -p midulive-platform --all-targets -- -D clippy::undocumented_unsafe_blocks` pasa con 0 errores.
2. **Tests unitarios y GPU offscreen (`cargo test --workspace`):**
   - Test unitario en `crates/platform/src/windows/preview.rs`: inicializa `GpuDevice::new()`, crea una textura NV12 sintética (o de `DesktopCapture`) con `D3D11_BIND_SHADER_RESOURCE`, ejecuta el shader de conversión NV12→BGRA hacia una textura `DXGI_FORMAT_B8G8R8A8_UNORM` de render target offscreen y verifica que los píxeles BGRA leídos en staging coinciden con la conversión BT.709 esperada (prueba determinista sin requerir interacción humana).
   - Test unitario en `src/ui_windows.rs`: transiciones de estado (`Idle -> Recording -> Stopping -> Idle`), selección de monitor/micrófono y validación de espacio libre antes de iniciar grabación.
3. **Verificación de regresión existente:**
   - `python .agents/skills/verify-midulive/scripts/verify.py --all` sigue pasando íntegro (`--doctor`, `--unit`, `--drive-av`).
4. **Prueba de humo real de ventana y grabación (`--smoke-ui` o manual guiado):**
   - Lanzar la ventana v1 durante ≥ 3 s (o modo `--smoke-ui --secs 3` que abre `WindowsAppWindow`, renderiza frames reales en `IDXGISwapChain1`, inicia/detiene `Recorder` y cierra limpiamente), comprobando exit code `0`, `WDA_EXCLUDEFROMCAPTURE` activo (sin error fatal), ausencia de caídas de frames por bloqueo de UI y generación de un `.mp4` válido verificado con el inspector ISO BMFF (`ftyp`, `mdat`, `moov`, `avc1`, `mp4a`).
