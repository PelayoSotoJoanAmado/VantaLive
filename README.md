<p align="center">
  <img src="resources/icons/vantalive.svg" width="128" height="128" alt="VantaLive icon">
</p>

<h1 align="center">VantaLive</h1>

<p align="center">
  <b>Native, ultra-low-overhead Windows recording &amp; multistreaming studio written in Rust.</b><br>
  Direct3D 11 zero-copy GPU compositor · Media Foundation H.264/HEVC · DXGI PaintSurface · Replay Buffer · WASAPI + RNNoise.
</p>

<p align="center">
  <i>Independent Windows port &amp; fork — not official and not affiliated with or endorsed by midudev.</i><br>
  <b>Based on Midulive by midudev (<a href="https://github.com/midudev/midulive">https://github.com/midudev/midulive</a>)</b>
</p>

<p align="center">
  <a href="docs/GUIA_USUARIO_VANTALIVE.md">User Guide (ES)</a>
  &nbsp;·&nbsp;
  <a href="docs/WINDOWS_ROADMAP.md">Windows Roadmap</a>
  &nbsp;·&nbsp;
  <a href="docs/ISSUES_AND_LESSONS.md">Engineering Devlog</a>
  &nbsp;·&nbsp;
  <a href="NOTICE.md">NOTICE</a>
  &nbsp;·&nbsp;
  <a href="LICENSE">GNU GPL v3</a>
</p>

---

## About VantaLive

**VantaLive** is a native Windows 10/11 port and evolution of [Midulive](https://github.com/midudev/midulive) (originally macOS / Apple Silicon), built in **Rust** with a 100% VRAM zero-copy video pipeline designed for competitive gaming (**~0% FPS impact**) and clean multistreaming.

- **Strict memory-safety boundary:** `#![forbid(unsafe_code)]` is enforced across the entire application (`src/`). Every Win32, COM, Direct3D 11, DXGI, Media Foundation, WASAPI, and WebView2 FFI call is isolated inside `crates/platform/src/windows/` with mandatory `// SAFETY:` comments verified by `cargo clippy -- -D clippy::undocumented_unsafe_blocks`.
- **Hardware compatibility:** Built on standard Windows APIs (**Direct3D 11 + Media Foundation + WASAPI + WebView2**), so it runs on **AMD Radeon (VCN)**, **NVIDIA GeForce / RTX (NVENC)**, and **Intel Arc / UHD (QuickSync)** with automatic software fallback. *(Verified on AMD Radeon RX 7600 RDNA 3; NVIDIA & Intel feedback welcome.)*

---

## What Was Built & Adapted for Windows

Because the original macOS codebase relied on Apple frameworks (`Metal`, `IOSurface`, `ScreenCaptureKit`, `VideoToolbox`, `AudioToolbox`, `WKWebView`, `gpui-pre-apple`), the entire native platform layer and Windows studio experience were engineered from the ground up:

### Video, Compositor & Zero-Copy GPU Pipeline
- **DXGI Desktop Duplication + Multi-layer D3D11 Compositor (`crates/platform/src/windows/compositor.rs`, `capture.rs`):** HLSL multi-layer compositor with alpha blending, arbitrary rotation, SDF rounded corners, zero-cost GPU cropping (`Alt + drag` edge), Catmull-Rom bicubic scaling, and automatic DXGI recovery across Exclusive Fullscreen transitions.
- **Zero-Copy GPUI Preview (`PaintSurface` DXGI):** Vendored and extended `gpui-pre-windows` (`vendor/gpui-pre-windows`) to render shared D3D11 textures (`D3D11_RESOURCE_MISC_SHARED` + `OpenSharedResource`) directly inside GPUI's DirectX renderer (`readback=off`, 0 CPU copies).
- **Hardware H.264 & HEVC (H.265) Encoding (`h264_encoder.rs`):** Zero-copy NV12 VRAM input via `IMFDXGIDeviceManager`, exact 1.00× CBR rate control at 1080p60, Annex-B → AVCC/HVCC packaging, and **Gaming Presets** (*Gaming / Valorant*, *Gaming Chill 1080p*, *Gaming Ultra-Light 720p60*, *Ultra 25 Mbps*, *Max 1440p60 40 Mbps*).
- **Additional Live Captures:** Specific window capture via `Windows.Graphics.Capture` (`DWMWA_EXTENDED_FRAME_BOUNDS` + thumbnail preview), webcam capture via Media Foundation (`IMFSourceReader`), and offscreen transparent **Browser Source** via **WebView2** (`DefaultBackgroundColor = 0`) for StreamElements/Streamlabs alerts and live chat.

### Streaming, Replay Buffer & Studio Workflow
- **Hybrid 1-Encoder Multistream & Recording:** A single hardware encode feeds YouTube, Twitch, Kick, Custom RTMP, MP4 recording, and Replay Buffer simultaneously (~0% extra GPU), with automatic platform bitrate capping (Twitch 8,000 kbps), Twitch **Bandwidth Test Mode**, optional **2nd independent encoder**, and simultaneous **Vertical 9:16 (`1080×1920`)** output for TikTok/Instagram/Shorts.
- **RAM Replay Buffer (`30 / 60 / 90 / 120 s`) & MP4 Pause/Resume:** Circular encoded packet buffer in RAM with 0 disk writes until saved, keyframe-aligned cuts, and seamless timestamp rebasing.
- **Global Win32 Hotkeys, System Tray & Single-Instance Guard:** Editable global hotkeys (`RegisterHotKey`) that work inside fullscreen games with subtle audio feedback tones, dynamic status icon badges (red REC / cyan LIVE / dual-dot / amber Replay) in both the System Tray and Taskbar, Minimize-to-Tray on close, and 1-click Desktop shortcut generator.
- **Pro Windows Audio (`WASAPI` + `VoiceChain` + `RNNoise`):** System loopback + microphone capture, up to `+20 dB` mic gain with anti-clipping limiter, Noise Gate DSP, real-time AI noise suppression (`nnnoiseless`), and optional 3-track MP4 audio (Mix + Game + Mic).
- **Native GPUI Dark Studio UI:** Embedded `Geist` TTF typography, atomic scene/layout persistence (`windows-scenes.json`), OBS-style smart layer selection, right-click layer menu, configurable Settings window size (`Compact / Normal / Large`), and full Spanish/English i18n.

---

## Build & Run (Windows 10/11 x64)

Requires Windows 10/11 (x64) and a Rust MSVC toolchain (`x86_64-pc-windows-msvc`).

```powershell
# Optimized release build (no console window, LTO enabled)
cargo build --release
.\target\release\vantalive.exe

# Fast development run (with console logs)
cargo run
```

### Verification & Diagnostic CLI

```powershell
# Full verification suite (Clippy unsafe audit + unit tests + real GPU MP4 A/V check)
python .agents/skills/verify-midulive/scripts/verify.py --all

# Fast check (Clippy unsafe audit + unit tests)
python .agents/skills/verify-midulive/scripts/verify.py --doctor --unit

# Hardware enumeration & 3-second real GPU H.264 + AAC selftest
cargo run -- --selftest --list
cargo run -- --selftest --display --secs 3
```

---

## Credits & License

Thanks to [midudev](https://github.com/midudev/midulive) for creating the original **Midulive** project, and to [OBS Studio](https://obsproject.com) and the open-source streaming community.

**VantaLive** is free software under the [GNU GPL v3](LICENSE), subject to the additional terms in [NOTICE.md](NOTICE.md) (GPL-3.0 section 7):

- **Attribution (section 7b):**
  > Based on Midulive by midudev (https://github.com/midudev/midulive)
- **Modified versions & trademarks (sections 7c / 7e):** VantaLive is an independent fork with its own name and icon, and is not official or endorsed by midudev. See [TRADEMARKS.md](TRADEMARKS.md).

Third-party notices are listed in [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md). Platform logos are trademarks of their respective owners.
