# Guía de Usuario — VantaLive (Windows)

**VantaLive** es un grabador de vídeo y multistreamer nativo para Windows (escrito en Rust + Direct3D 11 + Media Foundation + GPUI), diseñado para ofrecer **máximo rendimiento en juegos competitivos (~0 % pérdida de FPS)** con una interfaz oscura, limpia y minimalista.

> *Based on Midulive by midudev (https://github.com/midudev/midulive) — GNU GPL v3.*

---

## 1. Primeros pasos en 1 minuto

1. **Abre VantaLive** desde `VantaLive` en tu Escritorio (o `target\release\vantalive.exe`).
   - Para crear el acceso directo con ícono propio en tu Escritorio: abre **`Settings → General`** y pulsa **`Crear acceso directo en el Escritorio`**.
2. **Elige tu calidad según lo que vas a hacer** (`Settings → Recording`):
   - **Gaming / Valorant** *(0 % pérdida FPS)*: `1080p · 60 fps · 10,000 kbps · HEVC HW` (~45 % menos espacio en disco que H.264) + pausa automática del preview.
   - **Gaming Chill (1080p ligero)**: `1080p · 60 fps · 5,500 kbps · HEVC HW` (~2.4 GB/h, ideal para sesiones largas).
   - **Gaming Ultra-Light (720p60)**: `720p · 60 fps · 4,000 kbps · HEVC HW` (~1.8 GB/h, mínimo uso de VRAM).
   - **Ultra / YouTube (25 Mbps)** y **Máxima / Edición (1440p60 · 40 Mbps)** para calidad de edición.
3. **Pulsa `Start recording`** o usa el atajo global **`Alt+F9`** directamente dentro del juego.

---

## 2. Cómo funciona el motor (el secreto del 0 % pérdida de FPS)

- **100 % en la GPU (zero-copy):** la captura de pantalla (DXGI), el compositor multicapa (Direct3D 11), el preview (`PaintSurface` DXGI) y el encoder de vídeo (H.264 / HEVC hardware) ocurren dentro de la VRAM de tu tarjeta gráfica sin copiar frames por la CPU.
- **Un solo encoder para todo (Modo Híbrido):**
  - **Si solo grabas:** usa tu preset de `Settings → Recording` (1 encoder, ~0 % FPS).
  - **Si solo streameas:** usa tu bitrate de `Settings → Stream` (1 encoder, ~0 % FPS).
  - **Si grabas + streameas + usas Replay Buffer a la vez:** por defecto **todos comparten 1 único encoder hardware** (así streamear a YouTube + Twitch + grabar MP4 cuesta exactamente la misma GPU que grabar solo).
  - **¿Quieres que tu MP4 local se grabe en otra calidad/códec (ej. HEVC 20 Mbps) mientras streameas a Twitch en H.264 8 Mbps?** Activa **`Encoder separado al grabar + streamear`** en `Settings → Stream` *(usa 2 encoders simultáneos, ~1–3 % GPU)*.
- **Modo Gaming (pausa de preview):** al minimizar VantaLive o al grabar con un preset Gaming, se pausa el refresco de la ventana para no competir con tu juego.

---

## 3. Trucos del lienzo y fuentes (estilo OBS)

Todas tus escenas, fuentes, posiciones, tamaños y recortes se guardan automáticamente al cerrar (`windows-scenes.json`).

| Acción | Qué hace |
| :--- | :--- |
| **Arrastrar fuente** | Mover (con imán suave al centro) |
| **Arrastrar esquina** | Redimensionar manteniendo proporción |
| **`Shift` + arrastrar esquina** | Redimensionar con aspecto libre |
| **`Alt` + arrastrar cualquier borde o esquina** | **Recortar (Crop)** la fuente con 0 % coste GPU (ideal para quitar pestañas de Chrome o encuadrar tu cámara) |
| **Doble clic en el borde / manija** | Ajustar la fuente a pantalla completa (`100 % Fit`) |
| **Doble clic en el centro o en `SOURCES`** | Abrir el editor de propiedades de esa fuente |
| **Clic derecho** (en `SOURCES` o en el lienzo) | Menú rápido: *Editar*, *Ajustar a pantalla*, *Restablecer tamaño*, *Traer al frente*, *Enviar al fondo*, *Eliminar* |
| **`Suprimir` (`Delete`) / `Backspace`** | Eliminar la fuente seleccionada |
| **Candado 🔒** | Bloquea una fuente para no moverla por accidente |

### Fuentes disponibles (`+` en `SOURCES`)
- **Pantalla completa (`Display`)**: captura tu monitor principal o secundario en GPU.
- **Ventana (`Window`)**: captura una app o juego específico (`Windows.Graphics.Capture`) con vista previa antes de aplicar.
- **Cámara (`Camera`)**: captura tu webcam vía Media Foundation.
- **Navegador (`Web` / WebView2)**: pega cualquier URL de alertas (**StreamElements**, **Streamlabs**), chat en vivo o widgets de **Valorant Tracker** con **fondo transparente real**.
- **Overlays integrados**: `Logo` (PNG/JPG/SVG), `Title`, `Checklist`, `Chat` y `Background` (degradados de estudio).

---

## 4. Replay Buffer (Clips rápidos) y Atajos Globales

Pensado para guardar jugadas (un Ace o clutch en Valorant) sin llenar tu SSD grabando 4 horas seguidas:

1. Activa **Replay Buffer** en **`Settings → Recording`** y elige duración: **`30 s · 60 s · 90 s · 120 s`**.
   - Guarda los últimos segundos **en RAM** (~75 MB para 60 s, ~150 MB para 120 s) con **0 escrituras en disco** hasta que pulses tu tecla.
   - Al pulsar **`Alt+F10`**, guarda el clip limpio en `<tu carpeta de vídeos>/clips/vantalive-clip-....mp4`.
2. **Atajos globales editables (`Settings → Hotkeys`)** — funcionan **dentro de juegos en pantalla completa** sin hacer Alt+Tab:
   - **`Alt+F10`** → Guardar clip (Replay Buffer)
   - **`Alt+F9`** → Iniciar / detener grabación
   - **`Alt+M`** → Silenciar / activar micrófono
   - **Iniciar / detener transmisión** → configurable al gusto
   - Incluye **sonido sutil de confirmación** (opcional) para saber que grabó/muteó sin salir del juego.

---

## 5. Audio profesional (`Settings → Audio` y `AUDIO MIXER`)

- **Ganancia de micrófono hasta `+20 dB`** con limitador anti-clipping automático.
- **VoiceChain:** filtro pasa-altos (80 Hz) + compresor suave + limitador.
- **Noise Gate (~0 % CPU):** silencia ventiladores/teclado cuando no hablas (umbral configurable en dB).
- **Supresión de ruido IA (RNNoise):** elimina ruido de fondo incluso mientras hablas (~1 % CPU, 0 % GPU).
- **Audio multipista en MP4 (`Settings → Recording`):** guarda 3 pistas AAC independientes (*Mezcla + Juego + Micrófono*) para editar el volumen de tu voz y del juego por separado en Premiere / DaVinci / CapCut.

---

## 6. Multistream RTMP y Salida Vertical 9:16

- **Multistream simultáneo:** configura tus claves en **`Settings → Stream`** (YouTube, Twitch, Kick, TikTok, Instagram o Custom RTMP), enciende los toggles que quieras y pulsa **`Start streaming`**.
- **Estabilidad automática en Twitch:** aunque tu preset de grabación sea 10,000–40,000 kbps, si Twitch está activo VantaLive limita el bitrate de directo a **8,000 kbps** automáticamente (y usa H.264) para mantener el ingest estable (`Excellent`).
- **Modo prueba de Twitch (`Bandwidth Test`):** activa el toggle en la tarjeta de Twitch para probar tu bitrate real en `inspector.twitch.tv` **sin salir en vivo ni avisar a seguidores**.
- **Horizontal (16:9) + Vertical (9:16) a la vez:**
  - Enciende el botón **`Vertical`** en la barra superior para diseñar tu encuadre 9:16 independiente.
  - Emite en directo a **TikTok / Instagram** al mismo tiempo que YouTube/Twitch, o activa **`Grabar también MP4 Vertical (1080×1920)`** en `Settings → Recording` para guardar clips listos para Reels/Shorts en la subcarpeta `vertical/`.

---

## 7. Pausa de grabación y Bandeja del sistema (System Tray)

- **Pausar / Reanudar grabación:** mientras grabas, pulsa **`Pausar`** en `CONTROLS` (ideal para colas largas o entre partidas) y **`Reanudar`** para continuar en el mismo archivo `.mp4` sin cortes.
- **Bandeja del sistema:** VantaLive mantiene un icono junto al reloj de Windows. Desde `Settings → General` puedes pulsar **`Ocultar a la bandeja`** para quitarlo de la barra de tareas; clic izquierdo en el icono lo restaura y clic derecho te deja grabar, guardar clip o salir.
- **Tamaño de Ajustes:** en `Settings → General` puedes cambiar el tamaño de la ventana de Ajustes entre **`Compacto · Normal · Grande`** según la resolución de tu monitor.
