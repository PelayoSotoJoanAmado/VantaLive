---
name: macos-port-audit
description: >-
  Audita de forma determinista el acoplamiento a macOS (objc2, dispatch2,
  crates/platform, frameworks Apple) en Midulive para planificar y verificar
  el progreso del port a Windows. Usar antes de planificar una fase del port
  o después de refactorizar módulos para comprobar reducción de dependencias.
---

# macOS → Windows Port Audit

Esta skill aplica la regla de **separar lo determinista del juicio**: el inventario exacto de archivos acoplados a macOS lo calcula un script en Python, y el agente usa el reporte estructurado para tomar decisiones de arquitectura.

## Paso 1: Ejecutar el auditor determinista (obligatorio)

Desde la raíz del repositorio:

```powershell
python .agents/skills/macos-port-audit/scripts/audit_macos_coupling.py
```

Para salida JSON procesable o filtrar un subdirectorio:

```powershell
python .agents/skills/macos-port-audit/scripts/audit_macos_coupling.py --json
python .agents/skills/macos-port-audit/scripts/audit_macos_coupling.py --path src/engine
```

## Paso 2: Interpretar con criterio de ingeniería

Con el reporte en mano:
1. **Clasifica en 3 cubetas:**
   - **Portable ya:** 0 referencias a macOS/Apple/platform (candidatos a compilar primero en Windows).
   - **Acoplamiento ligero (1-5 referencias):** normalmente rutas de sistema, `platform::fs`/`process`, o `#[cfg]` fáciles de abstraer.
   - **Acoplamiento fuerte (motor nativo):** Metal, CoreVideo, VideoToolbox, ScreenCaptureKit, AVFoundation, Vision, WKWebView, GPUI Apple.
2. **Define el siguiente hito verificable:** elige un módulo o `trait` concreto cuyo avance reduzca el conteo de archivos acoplados en el siguiente escaneo.
3. **Verifica:** después de cualquier refactor, vuelve a correr el script y confirma que el número de referencias acopladas bajó (o quedó correctamente aislado tras `#[cfg(target_os = "macos")]`).
