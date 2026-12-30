# Guía Profesional de Trabajo con Agentes en Antigravity (Camino A · Estilo `pstack`)

Guía portátil para replicar en tu cuenta real todo el sistema de ingeniería con agentes que construimos y probamos en producción.

---

## 1. Filosofía base (estilo `pstack` de Lauren Tan)

1. **Separa lo determinista de lo no determinista:**
   - **Determinista → código / script dentro de una skill:** inventarios de archivos, compilación, tests, linters, verificación binaria de archivos (ej. boxes MP4), capturas de pantalla o migraciones repetitivas (AST / codemods). Un script lo hace en 1 segundo con 0% de error y sin gastar tokens.
   - **No determinista → juicio del agente:** diseñar arquitectura, elegir trade-offs, depurar errores complejos y escribir código limpio.
2. **Verificación real (`VERIFY`) es la pieza más importante del loop:**
   - Ninguna tarea está terminada solo porque "compiló" o porque el agente diga "listo".
   - Verifica contra el **runtime real** con evidencia observable: salida de tests, logs reales, **screenshots de UI**, **frames de video/audio** o inspección de archivos generados.
   - Crea la `verification skill` del proyecto **en cuanto exista algo real que ejecutar** (no en frío el minuto 0) para convertirla en un candado anti-regresiones permanente.
3. **Tamaño sano de una `SKILL.md`:**
   - Corta y directa (**30–150 líneas**).
   - Encabezado YAML (`name`, `description`) para carga progresiva (Antigravity solo carga el contenido completo bajo demanda).
   - Si pasa de ~300 líneas llenas de pasos mecánicos, saca lo mecánico a `scripts/*.py` o `*.mjs`.
4. **El estado del proyecto vive en el disco, no en el chat:**
   - Todo lo importante se guarda en `AGENTS.md`, `docs/ROADMAP.md`, `.agents/skills/` y commits locales de Git. Así cualquier chat nuevo se ubica en 5 segundos sin arrastrar historial viejo.

---

## 2. Setup Global (se hace 1 sola vez en tu cuenta real)

Antigravity carga automáticamente todo lo que configures a nivel global en cualquier proyecto nuevo que abras.

### Paso A — Instalar las 8 skills clave de `pstack` de forma global (`-g`)

Abre PowerShell en cualquier carpeta y ejecuta:

```powershell
npx -y skills add backnotprop/pstack -g -a antigravity -s create-verification-skill maintain-verification-skill architect arena tdd unslop interrogate show-me-your-work --copy -y
```

**Qué te da cada una:**
- `create-verification-skill` + `maintain-verification-skill`: el agente crea y mantiene la skill de verificación real de cada proyecto.
- `architect` + `arena`: evaluar decisiones grandes de arquitectura con criterio riguroso.
- `tdd`: escribir primero el test verificable antes de implementar.
- `unslop`: limpiar código innecesario o sobre-ingeniería.
- `interrogate`: hacerte las preguntas clave antes de construir algo ambiguo.
- `show-me-your-work`: llevar un registro TSV auditable de decisiones y evidencia en sesiones largas.

*(Nota: si alguna vez prefieres instalar el plugin completo con `/pstack:poteto-mode`, el comando es `agy plugin install https://github.com/backnotprop/pstack`, aunque las 8 skills selectivas son más ligeras para la cuota de Google AI Pro.)*

### Paso B — Crear tus reglas globales permanentes (`~/.gemini/config/GEMINI.md`)

Crea el archivo `C:\Users\<TU_USUARIO>\.gemini\config\GEMINI.md` con este contenido:

```markdown
# Reglas Personales de Ingeniería con Agentes

1. **Idioma:** Responde siempre en español (código, logs técnicos y CLI pueden ir en inglés si el proyecto lo usa).
2. **Inspecciona antes de editar:** Al iniciar en cualquier repo, lee `AGENTS.md`, `docs/ROADMAP.md` (si existe) y `git log -n 5 --oneline` antes de proponer o editar código.
3. **Determinista vs. juicio:** Extrae tareas mecánicas y repetitivas (auditorías, builds, verificación de salidas, codemods/AST) a scripts dentro de `.agents/skills/*/scripts/`. No escanees decenas de archivos a mano si un script puede hacerlo en 1 segundo.
4. **Verificación obligatoria (`VERIFY`):** Nunca declares una tarea terminada sin evidencia ejecutable real:
   - Compilación + linters + tests en verde.
   - Si existe `.agents/skills/verify-*/`, ejecútala obligatoriamente.
   - Cuando el cambio sea visual (web, desktop, gráficos o video), genera y revisa evidencia visual real (screenshots, frames PNG o video) antes de darlo por bueno.
5. **Progreso trazable:** Trabaja en hitos pequeños y verificables. Al cerrar un hito, marca `[x]` en `docs/ROADMAP.md` (si existe) y haz un commit local limpio en la rama de trabajo (nunca hagas `git push` salvo petición explícita).
6. **Cero código innecesario:** Arregla causas raíz en lugar de parches superficiales. Mantén los diffs enfocados y limpios.
```

---

## 3. Cómo arrancar cualquier proyecto nuevo (Día 1)

Gracias a tu configuración global, al abrir un proyecto nuevo solo necesitas pegar este prompt corto en el primer chat:

```text
Inspecciona este repositorio y prepáralo para trabajar con nuestro flujo:
1. Crea un `AGENTS.md` conciso en la raíz con arquitectura, fronteras de seguridad/módulos y comandos reales del proyecto.
2. Crea `docs/ROADMAP.md` con hitos pequeños y verificables (checkboxes `[ ]`).
3. En cuanto tengamos el primer hito ejecutable funcionando, usaremos `create-verification-skill` para generar `.agents/skills/verify-<app>/` con script determinista y evidencia real (tests + capturas visuales/video si hay UI).
```

---

## 4. Verificación con evidencia visual (imágenes, screenshots y video)

Antigravity es multimodal: **puede leer directamente `.png`, `.jpg`, `.mp4` y `.webm`**, y en apps web puede controlar Chrome mediante el subagente `browser` y Chrome DevTools.

Cómo diseñar tu `verify-<app>/scripts/verify.py` para que el agente verifique **sin que tú tengas que revisarlo todo a mano**:
- **Apps Web:** corre Playwright o el subagente `browser`, captura screenshots de los estados clave (`dist/verify-evidence/*.png`) y pide al agente que abra la imagen con `read_file` para auditar layout, contraste, tipografía y ausencia de errores en consola.
- **Apps Desktop / Video:** ejecuta un modo `--smoke-ui` o `--selftest` que guarde:
  - Un reporte estructurado (`verify-report.json`).
  - Un screenshot real de la ventana y/o frames extraídos del `.mp4` generado.
  - Auditoría binaria de las salidas (ej. comprobar boxes `ftyp`, `mdat`, `moov`, `avc1`, `mp4a` en MP4).
  - El agente abre el screenshot/frame para confirmar visualmente que no está negro, cortado ni deformado antes de entregarte el hito.

---

## 5. Gestión de chats, contexto y cuota (Google AI Pro)

Lo que medimos en la práctica en esta sesión:

| Modo | Consumo aproximado | Cuándo usarlo |
|---|---|---|
| **Chat normal (estrategia / retoques)** | Muy bajo | Dudas de arquitectura, revisar commits, retoques rápidos en el mismo archivo que acabas de tocar. |
| **`/compact`** | Muy bajo | Cuando tu chat de estrategia ya lleva 20+ turnos y quieres comprimir historial sin perder el hilo. |
| **`/goal <tarea>` (1 agente autónomo)** | **~2% de cuota semanal** | **El 90% de tus features e hitos.** Abre un chat nuevo limpio, dale criterio de terminado claro + tu script `verify.py`. **Tip:** NO escribas "Divide en workers / frentes" si quieres que se quede en 1 solo agente económico. |
| **`/teamwork <objetivo>` (Team Leader + paralelo)** | **~16% de cuota semanal** | Bloques grandes con 2–3 módulos independientes que no se pisan archivos (ej. backend + UI + documentación) o cuando quieras máxima velocidad en paralelo. |

### Reglas de oro operativas
1. **Patrón "1 Chat Estrategia + 1 Chat Limpio por Feature":**
   - Un chat de hilo para decidir qué sigue y auditar resultados.
   - Un chat nuevo limpio para ejecutar cada hito grande (evita reenviar 100k tokens de logs viejos en cada tool call y evita *context rot*).
2. **Nunca edites el mismo repo desde dos chats a la vez:** espera a que el chat ejecutor haga su commit local antes de que otro chat modifique archivos en la misma carpeta.
3. **Ramas locales como "puntos de guardado":** crea siempre una rama local (ej. `git checkout -b mi-feature`) para poder volver atrás en 1 segundo si un experimento no convence.
4. **Usa `in-your-own-words` antes de cambios ambiguos:** si un pedido tiene varios retoques de UX o requisitos largos, pídele al agente que resuma tu objetivo en sus propias palabras antes de tocar código; atrapa malentendidos en 1 turno.

### La Pirámide Invertida de Confianza (Lauren Tan / `pstack`)
Invierte la mayor parte del esfuerzo arriba (donde la máquina impide errores con 0 % de ambigüedad) y deja la revisión humana abajo solo para auditar producto y detectar qué pruebas faltan arriba:

```text
[══════════════════════════════════════════════════]  1. CÓDIGO BASE Y TIPOS ESTRICTOS (rustc / tsc / javac)
    [══════════════════════════════════════════]      2. ANÁLISIS ESTÁTICO Y LINTERS (clippy / ESLint / Checkstyle)
          [══════════════════════════════]            3. VERIFICACIÓN EN EJECUCIÓN (verify.py + PNG + MP4 en dist/verify-evidence/)
                [══════════════════]                  4. PROSA + FEATURE MAP (AGENTS.md + docs/FEATURE_MAP.md + skills)
                       [════]                         5. REVISIÓN HUMANA (auditas evidencia real y UX)
```

- **¿El análisis estático es solo para React?** **No — existe en todos los ecosistemas:**
  - En **Rust (VantaLive):** `rustc` + `#![forbid(unsafe_code)]` es la Capa 1 (tipos y fronteras); **`cargo clippy -D clippy::undocumented_unsafe_blocks`** es la Capa 2 (análisis estático/linter).
  - En **TypeScript / React / Angular:** `tsc --noEmit` es la Capa 1; **`ESLint` / `Biome`** es la Capa 2.
  - En **Java / Spring Boot:** `javac` es la Capa 1; **`Checkstyle` / `SpotBugs` / `SonarLint`** es la Capa 2.
  - En **Python / FastAPI:** `mypy` / `pyright` es la Capa 1; **`ruff`** es la Capa 2.
- **Regla de oro de Lauren Tan:** cada vez que corrijas al agente dos veces por el mismo patrón, súbelo de la Capa 4 (prosa) a la Capa 2 (regla de linter) o Capa 3 (script `verify.py`).
- **Evidencia visible para el humano:** el script de verificación deja sus artefactos reales (`verify-report.json`, capturas `.png` y clips `.mp4`) en `dist/verify-evidence/` (ignorado por Git) para que puedas inspeccionarlos cuando quieras.

### Escalera de Verificación (`VERIFY` + `show-me-your-work`)
Elige siempre el nivel más económico que **pruebe de verdad** el cambio:

| Tipo de cambio | Evidencia mínima obligatoria | Coste en tokens |
| :--- | :--- | :--- |
| **Nivel 1 — Lógica / backend / refactor** | Compilación + linter (`clippy`/`eslint`) + unit tests / CLI | Mínimo |
| **Nivel 2 — UI / botones / fuentes / colores** | Nivel 1 + **1–2 screenshots `.png`** reales inspeccionadas con `read_file` | Bajo (~1–2 imágenes; ahorra vueltas) |
| **Nivel 3 — Movimiento / drag / animaciones / vídeo A/V** | Nivel 1 + **clip corto `.mp4` (3–5 s a 1 FPS)** inspeccionado con `read_file` | Medio (solo 3–5 frames; nunca vídeos largos) |

---

## 6. Siguiente paso de aprendizaje futuro (Camino B — opcional)

Cuando más adelante quieras entender el motor por dentro (sin prisa):
- Crea un laboratorio aparte en Node.js con `@google/genai`.
- Construye un mini loop ReAct (~80 líneas) con 2 herramientas (`read_file` y `run_command`) y un estado explícito de verificación (`PLAN → ACT → VERIFY`).
- Eso te dará comprensión total de cómo funcionan por dentro Antigravity, Cursor, Claude Code y los grafos de agentes.

---

## 7. Referencia de tu proyecto actual (`VantaLive` — Windows Port)

- **Repositorio propio:** `origin` → `VantaLive` (fork GPL-3.0 con atribución a Midulive en `NOTICE.md` y pestaña *Acerca de*).
- **Rama local:** `windows-port` (Roadmap Hito 1 → Hito 5.3 completado al 100%, verificado en `4a5ea49` con preview 100% zero-copy `PaintSurface` DXGI).
- **Archivos clave del sistema agéntico ya creados en el repo:**
  - `AGENTS.md`
  - `docs/FEATURE_MAP.md` (Mapa de funcionalidades y puntos de verificación determinista)
  - `docs/WINDOWS_ROADMAP.md`
  - `docs/WINDOWS_UI_PLAN.md`
  - `dist/verify-evidence/` (Carpeta local ignorada por Git con reportes JSON, capturas `.png` y clips `.mp4` reales)
  - `.agents/skills/macos-port-audit/`
  - `.agents/skills/verify-midulive/`
  - `.agents/skills/in-your-own-words/` (+ paquete curado `pstack`: `interrogate`, `show-me-your-work`, `architect`, `arena`, `tdd`, `unslop`, `create-verification-skill`, `maintain-verification-skill`)
- **Tip Windows + Antivirus:** excluye `target\` y `dist\` en tu antivirus (ej. Avast CyberCapture) para que `cargo run` abra en < 1 segundo sin congelamientos de sandbox.
