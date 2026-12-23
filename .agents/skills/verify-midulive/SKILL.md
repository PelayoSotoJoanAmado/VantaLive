---
name: verify-midulive
description: >-
  Verifies the Midulive Windows port end to end: Rust toolchain & unsafe clippy
  audit, workspace unit tests, and real GPU (Direct3D 11 + DXGI + Media Foundation
  H.264/AAC + WASAPI) recording to a binary-verified MP4 file. Use before
  claiming any Windows port task is complete or before committing a milestone.
---

# Verify Midulive (Windows)

Drives the real VantaLive Windows binary (`vantalive.exe`), checks safety invariants (`#![forbid(unsafe_code)]` + documented `// SAFETY:` blocks in `crates/platform`), runs all workspace tests, and validates real hardware-encoded MP4 output.

## Launch

Midulive on Windows is currently a short-lived native CLI/engine binary (no background server). Building and launching happens automatically via `cargo run`:

```powershell
cargo run --quiet -- --selftest --display --secs 3 --out dist/verify-evidence/av-display
```

Ready/success signal in stdout:
- `GPU: ... (VRAM ... MB, video_support=true)`
- `Capture: DXGI Desktop Duplication (...)`
- `Audio: WASAPI system loopback (...)`
- `Encoder: H.264 hardware (...)`
- `Selftest OK: <N> video frames + <M> AAC packets in ... -> <path>.mp4 (<bytes> bytes)`

**Isolation:** Each invocation writes to its own `--out <dir>` directory. Do not run two `--display` captures simultaneously on the same monitor (DXGI Desktop Duplication grants one duplication session per output per process).

## Doctor

Run this read-only check first if anything looks off (verifies Cargo toolchain and enforces `-D clippy::undocumented_unsafe_blocks` on `midulive-platform`):

```powershell
python .agents/skills/verify-midulive/scripts/verify.py --doctor
```

## Drive

Run the full verification suite (doctor + workspace unit tests + real 3s 1080p DXGI/WASAPI A/V recording + 3s native Win32 UI GPU preview recording + ISO BMFF MP4 box verification):

```powershell
python .agents/skills/verify-midulive/scripts/verify.py --all
```

Or run targeted checks:

```powershell
python .agents/skills/verify-midulive/scripts/verify.py --unit
python .agents/skills/verify-midulive/scripts/verify.py --drive-synthetic
python .agents/skills/verify-midulive/scripts/verify.py --drive-av
python .agents/skills/verify-midulive/scripts/verify.py --smoke-ui
```

See [features/README.md](features/README.md) for the mapped user journeys.

## Evidence

Proof artifacts are written to `dist/verify-evidence/` (gitignored):
- `dist/verify-evidence/verify-report.json`: structured JSON pass/fail report with timings, runtime stdout lines, and MP4 box audit (`ftyp`, `moov`, `mdat`, `avc1`, `mp4a`, `size_bytes`).
- `dist/verify-evidence/av-display/Midulive *.mp4`: real playable 1080p H.264 + 48 kHz AAC-LC recording from `--selftest --display`.
- `dist/verify-evidence/smoke-ui/Midulive *.mp4`: real playable 1080p H.264 + 48 kHz AAC-LC recording driven through the native Win32 UI (`--smoke-ui`).

Proof standards:
- Never claim a recording works from exit code alone: `verify.py` parses the MP4 binary boxes to prove `ftyp`, `moov`, `mdat`, `avc1`, and (for `--display`) `mp4a` are present.
- Never bypass `-D clippy::undocumented_unsafe_blocks` in `crates/platform`.

## Cleanup

Each `--selftest` process exits on its own after draining encoders and closing the MP4 `moov` index. No daemon processes remain. Re-running `verify.py` replaces only the previous run's subdirectory while preserving `dist/verify-evidence/verify-report.json` and the latest `.mp4` proof artifacts.

## Helpers

- `scripts/verify.py`: deterministic verifier for doctor, unit tests, synthetic GPU recording, real A/V screen recording, and ISO BMFF MP4 box inspection.
