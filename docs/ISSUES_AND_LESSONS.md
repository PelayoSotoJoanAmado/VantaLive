# VantaLive (Windows Port) — Diario de Issues y Lecciones Aprendidas

Registro técnico de los bugs reales más memorables que aparecieron durante el port nativo de **Midulive (macOS / Apple Silicon)** hacia **VantaLive (Windows / Direct3D 11 + Media Foundation + GPUI)**, su causa raíz y cómo se resolvieron de forma definitiva.

> *Un buen codebase se construye convirtiendo cada bug encontrado en una causa raíz resuelta y una prueba verificable para que nunca vuelva a pasar.*

---

## 1. Crash `STATUS_ACCESS_VIOLATION (0xc0000005)` al cerrar el encoder H.264
- **Síntoma:** Al terminar de codificar o destruir `WindowsH264Encoder`, el proceso cerraba abruptamente con violación de acceso.
- **Causa raíz:** En Rust los campos de un `struct` se destruyen en orden de declaración. `_mf: MfSession` (que llama a `MFShutdown()`) estaba declarado antes que el puntero COM `mft: IMFTransform`, descargando Media Foundation mientras el MFT seguía vivo.
- **Solución:** Mover `_mf: MfSession` al último campo del `struct` y llamar explícitamente a `IMFShutdown::Shutdown()` en `Drop` antes de soltar el COM.
- **Lección:** En FFI COM/Win32, el orden de los campos de un `struct` es parte de la seguridad de memoria.

## 2. Error `CreateVideoProcessorInputView (0x80070057)` en segundo monitor / HDR / pantalla rotada
- **Síntoma:** Al cambiar la captura al monitor secundario, el preview moría en bucle con `El parámetro no es correcto (0x80070057)`.
- **Causa raíz:** `ID3D11VideoProcessor` rechaza texturas DXGI crudas que vienen con `MiscFlags` o formatos distintos de `B8G8R8A8_UNORM` (muy común en monitores secundarios, HDR o rotados).
- **Solución:** Copiar/blittear siempre el frame adquirido a una textura privada limpia `last_desktop_tex` (`B8G8R8A8_UNORM`, `MiscFlags = 0`), delegar rotación/escala/multicapa al shader HLSL `CanvasCompositor`, y dejar `ID3D11VideoProcessor` exclusivamente como conversor 1:1 `BGRA → NV12 (BT.709)`.

## 3. Parpadeo negro al arrastrar fuentes en el lienzo
- **Síntoma:** Al arrastrar o redimensionar rápidamente en el preview, aparecían flashes negros intermitentes.
- **Causa raíz:** El hilo del motor (`DesktopCapture`) y el hilo de preview compartían el mismo `ID3D11DeviceContext` sin exclusión mutua, y el estado de blend quedaba activo en el pase de dibujo.
- **Solución:** Proteger el contexto con `ID3D11Multithread::Enter/Leave` (`D3d11ContextLock`) y restablecer `OMSetBlendState(None, ...)` en el renderizado de preview.

## 4. El misterio del bitrate 2× (`20,000 kbps` al pedir `10,000 kbps`) en AMD RX 7600
- **Síntoma:** Primero las grabaciones pesaban el doble de lo esperado (`1.43 GB` en 7 min); luego, al streamear a YouTube + Twitch a 60 fps con `10,000 kbps`, ambos destinos recibían **`20,000 kbps`** y Twitch marcaba `Unstable`.
- **Causa raíz (en dos actos):**
  1. Fijar `CODECAPI_AVEncCommonQuality = 85` junto con CBR hacía que `AMDh264Encoder` ignorase el techo de bitrate.
  2. Incluso tras quitar `CommonQuality`, a 30 fps daba `1.00×` exacto pero a **60 fps daba `2.00×` exacto** (`16,000 kbps` al pedir `8,000 kbps`): llamar a `ICodecAPI::SetValue(MeanBitRate)` **después** de `SetOutputType`/`SetInputType` hacía que el driver AMD reiniciara su rate controller asumiendo 30 fps por defecto.
- **Solución:** Mover `configure_codec_api(&mft, cfg)` **antes** de `SetOutputType`/`SetInputType` (el orden oficial de Media Foundation) + añadir test real en GPU a 1080p60 (`bitrate_control_bounds_output_size_at_60fps` → **`1.00×` exacto**, `8,000 kbps` reales) + tope automático por plataforma (Twitch `8,000 kbps`).

## 5. Vídeos de YouTube / Twitch en Chrome pillados en bucle de 3–4 frames
- **Síntoma:** Mientras VantaLive corría en segundo plano, los vídeos en Chrome se quedaban ciclando los mismos 3–4 frames.
- **Causa raíz:** En `capture_nv12` reteníamos el frame de `IDXGIOutputDuplication::AcquireNextFrame` durante todo el compositing D3D11 + VideoProcessor antes de llamar a `ReleaseFrame()`, bloqueando el swapchain MPO del DWM en AMD RDNA 3. Además, en reposo minimizado seguía capturando a 60 fps.
- **Solución:** Copiar a `last_desktop_tex` → `context.Flush()` → **`ReleaseFrame()` inmediato** *antes* de componer, pausar por completo la captura DXGI cuando VantaLive está minimizado en reposo, y bajar el idle visible a 30 fps (`33 ms`).

## 6. La fuente que "parecía Calibri" y no igualaba la elegancia de Midulive
- **Síntoma:** Aunque el tema pedía `"Geist"`, la UI en Windows renderizaba con la fuente de fallback del sistema y se veía tosca.
- **Causa raíz:** En Windows `Geist` no viene preinstalada, así que DirectWrite caía en la fuente por defecto.
- **Solución:** Incrustar los 4 archivos TTF oficiales de **Geist** (`Regular`, `Medium`, `SemiBold`, `Bold`, SIL OFL) vía `include_bytes!`, registrarlos en GPUI al arrancar (`cx.text_system().add_fonts(...)`) y reutilizarlos también en el rasterizador CPU de overlays (`overlay_raster.rs`).

## 7. Toggle empujado fuera de la tarjeta en `Settings → Recording`
- **Síntoma:** En la tarjeta `Vertical Recording (9:16)`, el texto se cortaba a la derecha y el `Switch` (toggle) desaparecía completamente.
- **Causa raíz:** En el layout Flexbox (Taffy) de GPUI, un `v_flex().flex_1()` sin `.min_w_0()` no permite encogerse por debajo del ancho de su texto en una sola línea, empujando al hermano derecho (`Switch`) fuera de la tarjeta.
- **Solución:** Añadir `.min_w_0()` a los contenedores de texto `flex_1()` en todas las tarjetas de Settings y unificar todos los botones de modales a `.small()` (eliminando `.xsmall()` apretados).

## 8. `Suprimir` / `Backspace` no borraban fuentes seleccionadas
- **Síntoma:** Pulsar `Delete` o `Backspace` no hacía nada aunque hubiera una fuente seleccionada en `SOURCES`.
- **Causa raíz:** En GPUI, `.on_key_down(...)` solo recibe eventos si el elemento raíz (o un descendiente) tiene un `FocusHandle` activo.
- **Solución:** Añadir `focus_handle: FocusHandle` en `MiduliveWindowsShell`, vincular `.track_focus(&self.focus_handle)` en la raíz y devolver el foco (`window.focus(&self.focus_handle, cx)`) al arrancar, al hacer clic en `SOURCES`, al clicar el lienzo y al cerrar modales.

## 9. Arrastrar una capa debajo de `Display` agarraba siempre `Display`
- **Síntoma:** Al seleccionar `Web` en `SOURCES` mientras `Display` estaba encima, intentar mover `Web` en el lienzo agarraba y movía `Display`.
- **Causa raíz:** `preview_mouse_down` corría `hit_test_scene_source` de frente hacia atrás antes de comprobar si el clic caía dentro de la fuente ya seleccionada.
- **Solución:** Priorizar siempre el rectángulo y las 8 manijas de la fuente seleccionada (estilo OBS), ignorar `Background` en clics de espacio vacío, añadir doble clic en borde/manija = *Ajustar a pantalla (100%)*, y añadir menú contextual con clic derecho (*Traer al frente / Enviar al fondo / Ajustar / Editar / Eliminar*).

## 10. Duración del Replay Buffer volvía a `60 s` cuando estaba apagado
- **Síntoma:** Con el Replay Buffer desactivado, pulsar `30 s`, `90 s` o `120 s` parecía no hacer nada (volvía instantáneamente a `60 s`).
- **Causa raíz:** `set_replay_buffer_secs` solo enviaba `EngineCommand::SetReplayBuffer` si `replay_buffer_enabled == true`. Al siguiente tick de 16 ms, `poll_engine` copiaba el `EngineSnapshot` del motor (que seguía en `60 s`) y sobrescribía el estado local de la UI.
- **Solución:** Enviar siempre `EngineCommand::SetReplayBuffer { enabled: self.state.replay_buffer_enabled, secs }` al motor para mantener la fuente de verdad sincronizada.

## 11. El gran salto final: Preview 100 % Zero-Copy en GPU (`PaintSurface` DXGI)
- **Síntoma:** Arrastrar rápido en círculos tenía un pequeño retraso visual debido al readback GPU→CPU (`staging texture` → `RenderImage`).
- **Causa raíz:** `gpui-pre-windows` 0.3.12 no implementaba `PaintSurface` en Windows (solo `CVPixelBuffer` en macOS).
- **Solución:** Vendorear `gpui-pre-windows` vía `[patch.crates-io]`, exportar `bgra_output` y `vertical_bgra_output` con `D3D11_RESOURCE_MISC_SHARED` + `GetSharedHandle()`, abrirlos en el `DirectXRenderer` de GPUI con `OpenSharedResource` (cacheado por handle) y pintarlos directamente con un shader bicúbico Catmull-Rom de 5 muestras (`readback=off`, 0 copias CPU, verificado visualmente en `preview-zerocopy-h53.png`).

---

## Arquitectura final lograda (VantaLive Windows)
- **Seguridad:** `#![forbid(unsafe_code)]` en todo `src/`; todo `unsafe` FFI confinado a `crates/platform/src/windows/` con comentarios `// SAFETY:` auditados por `clippy::undocumented_unsafe_blocks`.
- **Rendimiento en juegos (Valorant):** 100 % pipeline en VRAM (DXGI → D3D11 Compositor → Media Foundation H.264/HEVC HW → MP4 / RTMP / Replay Buffer en RAM), preview zero-copy `PaintSurface` y pausa automática en Modo Gaming.
- **Metodología agéntica:** Pirámide Invertida de Confianza (`AGENTS.md`, `verify-midulive`, `in-your-own-words`, `show-me-your-work`, `docs/GUIA_TRABAJO_AGENTES.md`).
