<p align="center">
  <img src="resources/icons/val-live.svg" width="128" height="128" alt="Val-Live icon">
</p>

<h1 align="center">Val-Live</h1>

<p align="center">
  <b>Native Windows recording and streaming studio written in Rust.</b><br>
  Powered by Direct3D 11, DXGI Desktop Duplication, Media Foundation (H.264/AAC), WASAPI, and GPUI.
</p>

<p align="center">
  <i>Independent Windows fork — not official and not affiliated with or endorsed by midudev.</i><br>
  <b>Based on Midulive by midudev (<a href="https://github.com/midudev/midulive">https://github.com/midudev/midulive</a>)</b>
</p>

<p align="center">
  <a href="docs/WINDOWS_ROADMAP.md">Windows Roadmap</a>
  &nbsp;·&nbsp;
  <a href="NOTICE.md">NOTICE</a>
  &nbsp;·&nbsp;
  <a href="TRADEMARKS.md">Trademarks</a>
  &nbsp;·&nbsp;
  <a href="LICENSE">GNU GPL v3</a>
</p>

## About Val-Live

**Val-Live** is an independent Windows port and fork of Midulive, built in Rust with a native GPU pipeline and `#![forbid(unsafe_code)]` enforced across `src/` (all Win32/COM/Direct3D FFI is isolated and safety-documented in `crates/platform`).

- **Zero-copy Direct3D 11 pipeline**: DXGI Desktop Duplication capture, multi-layer GPU compositing (alpha blending, rounded corners, rotation), and hardware H.264 encoding via Media Foundation (`IMFDXGIDeviceManager`).
- **Native Windows audio**: WASAPI system loopback + microphone capture, real-time audio mixer with voice processing chain and anti-clipping limiter, encoded to 48 kHz stereo AAC-LC via Media Foundation.
- **Native GPUI studio interface**: dark studio theme with embedded Geist fonts, scenes and 6 source types (`Background`, `Code editor`, `Logo`, `Title`, `Checklist`, `Chat`), interactive 8-handle canvas framing, optional dual Horizontal (16:9) + Vertical (9:16) view, and Simple / Advanced settings including Gaming Mode (pauses preview readback to keep the recording pipeline 100% in VRAM).
- **In English and Spanish**.

## Build from source (Windows)

Requires Windows 10/11 (x64) and a Rust MSVC toolchain (`x86_64-pc-windows-msvc`).

```powershell
cargo run --release
```

CLI / diagnostic modes:

- `cargo run -- --lite` — lightweight Win32 native UI mode.
- `cargo run -- --selftest --list` — enumerate GPUs, displays, and WASAPI audio devices.
- `cargo run -- --selftest --display --secs 3` — record a 3-second 1080p H.264 + AAC-LC MP4 selftest.

## Thanks

To [midudev](https://github.com/midudev/midulive) for creating the original Midulive project, and to [OBS Studio](https://obsproject.com) and everyone who has built open-source live streaming tools over the years.

## License & Attribution

Val-Live is free software under the [GNU GPL v3](LICENSE), subject to the additional terms in [NOTICE.md](NOTICE.md) (GPL-3.0 section 7):

- **Attribution (section 7b)**:
  > Based on Midulive by midudev (https://github.com/midudev/midulive)
- **Modified versions & trademarks (sections 7c / 7e)**: Val-Live is an independent fork with its own name and icon, and is not official or endorsed by midudev. See [TRADEMARKS.md](TRADEMARKS.md).

Third-party notices are in [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md). Platform logos are trademarks of their respective owners.
