# Native Windows v1 UI & Live GPU Preview Recorder

## Sub-features
- Native Win32 window (`WindowsAppWindow` in `crates/platform/src/windows/window.rs`) with Per-Monitor DPI v2 scaling, dark theme, `WDA_EXCLUDEFROMCAPTURE`, and 30 Hz diffed controls
- Zero-copy D3D11 NV12 → BGRA GPU preview (`PreviewRenderer` + `PreviewFrameSlot`) driven on a dedicated child `HWND` (`IDXGISwapChain1` `FLIP_DISCARD`) outside the capture thread
- Monitor selection (`DesktopCapture::new_for_output`), WASAPI system loopback + microphone device selection (`WasapiCapture::system_loopback_device` / `microphone_device`), live mute/gain (`WindowsAudioMixer`), VoiceChain + Limiter, and VU meters
- Safe UI/engine state machine (`AppModel`, `RecorderState`, 2 GiB free-space guard, silent-desktop audio clock pacing) in `src/ui_windows.rs` under `#![forbid(unsafe_code)]`

## How to get to it (user POV)
- Launch `midulive` without flags to open the interactive Windows v1 recorder window.
- Or run `midulive --smoke-ui --secs 3 --out <dir>` from PowerShell to open the real Win32 window, render live GPU preview, record 3 seconds of A/V to MP4, stop cleanly, and exit.

## Driving it with `verify.py`
```powershell
python .agents/skills/verify-midulive/scripts/verify.py --smoke-ui
```
Expected end state:
- Exit code `0`
- `verify-report.json` shows `step: "smoke-ui"`, `ok: true`, `has_ftyp: true`, `has_moov: true`, `has_mdat: true`, `has_avc1: true`, `has_mp4a: true`
- Output `.mp4` exists in `dist/verify-evidence/smoke-ui/` and is playable in Windows Media Player / VLC.

## Gotchas
- **DXGI single-session limit:** Do not run `--smoke-ui` concurrently with `--selftest --display` (`--all` runs `step_smoke_ui` sequentially after `step_drive`).
- **Locked screen / RDP disconnected:** DXGI Desktop Duplication cannot acquire desktop frames when the session is locked or headless.
- **Static desktop before recording:** If the desktop has zero pixel changes during the initial 1 s preview warmup, `run_smoke` logs `[WARN]` and proceeds with recording cleanly.
- **No active default render endpoint:** If the default render endpoint fails (e.g., inactive HDMI audio), `ui_windows` falls back across active WASAPI output endpoints before giving up on loopback.
