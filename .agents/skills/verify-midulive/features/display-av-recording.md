# Real 1080p Screen + System Audio MP4 Recording

## Sub-features
- Zero-copy DXGI Desktop Duplication (`1920x1080` BGRA → NV12 via `ID3D11VideoProcessor` in VRAM)
- Hardware H.264 encoding via Media Foundation (`IMFDXGIDeviceManager` + `AMDh264Encoder`/NVENC/QSV)
- WASAPI system loopback audio capture (`48 kHz` stereo) + Media Foundation AAC-LC encoding
- Crash-safe native MP4 muxing via `src/engine/recorder.rs`

## How to get to it (user POV)
Run `midulive --selftest --display --secs 3 --out <dir>` from PowerShell on a Windows desktop session with an active monitor and audio output device.

## Driving it with `verify.py`
```powershell
python .agents/skills/verify-midulive/scripts/verify.py --drive-av
```
Expected end state:
- Exit code `0`
- `verify-report.json` shows `ok: true`, `has_ftyp: true`, `has_moov: true`, `has_mdat: true`, `has_avc1: true`, `has_mp4a: true`
- Output `.mp4` exists in `dist/verify-evidence/av-display/` and is playable in Windows Media Player / VLC.

## Gotchas
- **Locked screen / RDP disconnected:** DXGI Desktop Duplication fails if the Windows desktop session is locked or headless.
- **Concurrent runs:** Do not run two `--display` captures at the same time on the same monitor.
- **No audio output device:** If Windows has no active default render endpoint, WASAPI loopback falls back to video-only and `has_mp4a` will fail as expected so the gap is visible.
