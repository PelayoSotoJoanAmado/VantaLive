# Portable Core & Platform Unit Suite

## Sub-features
- MP4 muxer crash checkpoints, >4 GiB chunk offsets, mid-recording codec reconfiguration (`src/engine/recorder.rs`)
- FLV/AMF0 framing, RTMP client chunking, voice DSP chain, OAuth, i18n, config URL normalization
- Windows platform tests: D3D11 GPU detection, H.264 MFT enumeration & encode, DXGI capture, WASAPI loopback, Media Foundation AAC encoder

## How to get to it (user POV)
Developer runs `cargo test --workspace` and `cargo clippy -p midulive-platform -- -D clippy::undocumented_unsafe_blocks`.

## Driving it with `verify.py`
```powershell
python .agents/skills/verify-midulive/scripts/verify.py --doctor --unit
```
Expected end state:
- Zero clippy warnings/errors on undocumented `unsafe` blocks
- All workspace unit tests pass (`0 failed`).

## Gotchas
- `day_long_recording_writes_full_index_in_blocks` is `#[ignore]` by default (26-hour accelerated index benchmark).
