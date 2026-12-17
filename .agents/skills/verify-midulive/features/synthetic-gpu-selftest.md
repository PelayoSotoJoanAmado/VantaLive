# Synthetic GPU H.264 Hardware Encode Selftest

## Sub-features
- Direct3D 11 hardware device initialization (`video_support=true`)
- GPU NV12 animated color-bar texture generation (`1280x720@30fps`)
- Hardware H.264 encoding + Annex-B → AVCC (`avcC` + 4-byte NALU framing)
- Native MP4 writing via `Recorder`

## How to get to it (user POV)
Run `midulive --selftest --secs 2 --out <dir>` without `--display` to benchmark GPU encoding independent of screen capture or audio devices.

## Driving it with `verify.py`
```powershell
python .agents/skills/verify-midulive/scripts/verify.py --drive-synthetic
```
Expected end state:
- Exit code `0`, `ok: true`, `has_ftyp`, `has_moov`, `has_mdat`, `has_avc1` all `true`.

## Gotchas
- Exercises video-only (`has_mp4a: false` is expected for synthetic mode).
