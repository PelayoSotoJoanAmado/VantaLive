// SPDX-License-Identifier: GPL-3.0-only
// Copyright © 2026 Miguel Ángel Durán (midudev). Additional terms under
// section 7 of the license (attribution, trademarks): see NOTICE.md.
//! Midulive: alternativa nativa a OBS para macOS. Todo el código `unsafe` (FFI con
//! los frameworks del sistema) vive en `crates/platform`, tras APIs seguras.
#![forbid(unsafe_code)]

#[macro_use]
mod i18n;
mod config;
mod engine;
mod logging;
mod oauth;
#[cfg(target_os = "macos")]
mod obs_import;
#[cfg(target_os = "macos")]
mod selftest;
#[cfg(target_os = "macos")]
mod twitch;
#[cfg(target_os = "macos")]
mod update;
#[cfg(target_os = "macos")]
mod youtube;
#[cfg(target_os = "macos")]
mod ui;

#[cfg(target_os = "macos")]
fn main() {
    // WebKit (fuentes de navegador) usa en este proceso su propio asignador, cuyo
    // hilo de limpieza suspende periódicamente todos los hilos (también los de
    // audio y composición) y gasta ~1,5 puntos de CPU con una página abierta. Con
    // el `malloc` del sistema (`Malloc=1`) no existe ese hilo. Sólo afecta a este
    // proceso (la página se ejecuta en el suyo).
    //
    // La variable tiene que estar en el entorno desde el principio: al abrir la
    // app la pone LaunchServices (`LSEnvironment` del Info.plist). Lanzada de otro
    // modo (`cargo run`, terminal), el proceso se reemplaza a sí mismo con ella
    // (`exec`, mismo PID): cambiar el entorno en marcha no es seguro, porque los
    // frameworks del sistema ya han creado hilos que podrían leerlo a la vez.
    if std::env::var_os("Malloc").is_none() {
        relaunch_with_env("Malloc", "1");
    }
    logging::init();
    log::info!(
        "Midulive {} · macOS {} · {}",
        env!("CARGO_PKG_VERSION"),
        platform::process::sysctl_string("kern.osproductversion").unwrap_or_default(),
        platform::process::sysctl_string("machdep.cpu.brand_string").unwrap_or_default(),
    );
    let args: Vec<String> = std::env::args().collect();
    if flag(&args, update::FINISH_FLAG) {
        let code = update::finish(&args);
        logging::flush();
        std::process::exit(code);
    }
    if flag(&args, "--import-obs") {
        std::process::exit(obs_import::cli(&args));
    }
    if flag(&args, "--selftest") {
        // La prueba corre en un hilo; el principal atiende el run loop como en la app real
        // (AVFoundation lo necesita para entregar muestras).
        std::thread::spawn(move || std::process::exit(selftest::run(&args)));
        // Las fuentes de navegador necesitan NSApplication (sin icono en el Dock).
        if let Some(mtm) = objc2::MainThreadMarker::new() {
            let app = objc2_app_kit::NSApplication::sharedApplication(mtm);
            app.setActivationPolicy(objc2_app_kit::NSApplicationActivationPolicy::Accessory);
        }
        objc2_core_foundation::CFRunLoop::run();
        return;
    }
    ui::run();
}

#[cfg(target_os = "windows")]
fn main() {
    logging::init();
    log::info!(
        "Midulive {} · Windows ({})",
        env!("CARGO_PKG_VERSION"),
        platform::windows::BACKEND_NAME,
    );
    let args: Vec<String> = std::env::args().collect();
    if flag(&args, "--selftest") {
        if flag(&args, "--list") {
            let code = match run_windows_list() {
                Ok(()) => 0,
                Err(err) => {
                    eprintln!("[ERROR] Windows device listing failed: {err}");
                    1
                }
            };
            logging::flush();
            std::process::exit(code);
        }
        let secs = arg_value(&args, "--secs")
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(3)
            .clamp(1, 60);
        let out_dir = arg_value(&args, "--out").unwrap_or_else(|| "dist".to_string());
        let capture_display = flag(&args, "--display");
        let fps = if flag(&args, "--60") { 60 } else { 30 };
        let code = match run_windows_selftest(&out_dir, secs, fps, capture_display) {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("[ERROR] Windows selftest failed: {err}");
                1
            }
        };
        logging::flush();
        std::process::exit(code);
    }
    println!(
        "Midulive {} — Windows port ({}) — usa `--selftest --display --secs 5` para grabar tu pantalla por GPU a MP4",
        env!("CARGO_PKG_VERSION"),
        platform::windows::BACKEND_NAME,
    );
    logging::flush();
}

#[cfg(target_os = "windows")]
fn run_windows_list() -> Result<(), String> {
    use platform::windows::devices::{AudioFlow, enumerate_audio_devices, enumerate_displays};
    use platform::windows::gpu::GpuDevice;

    let gpu = GpuDevice::new()?;
    let ginfo = gpu.info();
    println!(
        "GPU: {} (vendor=0x{:04x}, VRAM {} MB, video_support={})",
        ginfo.name, ginfo.vendor_id, ginfo.dedicated_video_memory_mb, ginfo.video_support
    );

    let displays = enumerate_displays(&gpu)?;
    println!("Monitors ({}):", displays.len());
    if displays.is_empty() {
        println!("  (none)");
    } else {
        for d in &displays {
            let primary = if d.primary { " [primary]" } else { "" };
            let attached = if d.attached_to_desktop { "" } else { " [detached]" };
            println!(
                "  [{}] {} — {}x{} at ({}, {}){}{}",
                d.index, d.name, d.width, d.height, d.x, d.y, primary, attached
            );
        }
    }

    let outputs = enumerate_audio_devices(AudioFlow::Output)?;
    println!("Audio outputs ({}):", outputs.len());
    if outputs.is_empty() {
        println!("  (none)");
    } else {
        for dev in &outputs {
            let def = if dev.is_default { " [default]" } else { "" };
            println!("  - {}{}", dev.name, def);
        }
    }

    let inputs = enumerate_audio_devices(AudioFlow::Input)?;
    println!("Audio inputs ({}):", inputs.len());
    if inputs.is_empty() {
        println!("  (none)");
    } else {
        for dev in &inputs {
            let def = if dev.is_default { " [default]" } else { "" };
            println!("  - {}{}", dev.name, def);
        }
    }

    Ok(())
}

#[cfg(target_os = "windows")]
fn run_windows_selftest(
    out_dir: &str,
    secs: u32,
    fps: u32,
    capture_display: bool,
) -> Result<(), String> {
    use engine::flv::{self, StreamInfo};
    use engine::output::{Headers, OutputWorkers};
    use engine::recorder::Recorder;
    use platform::windows::aac::{AUDIO_SAMPLE_RATE, WindowsAacEncoder};
    use platform::windows::audio_capture::WasapiCapture;
    use platform::windows::capture::DesktopCapture;
    use platform::windows::gpu::GpuDevice;
    use platform::windows::h264_encoder::{H264EncoderConfig, WindowsH264Encoder};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let (width, height, bitrate_kbps) = if capture_display {
        (1920u32, 1080u32, if fps >= 60 { 8_000u32 } else { 6_000u32 })
    } else {
        (1280u32, 720u32, 4_000u32)
    };
    let audio_kbps = 160u32;

    let gpu = GpuDevice::new()?;
    let ginfo = gpu.info();
    println!(
        "GPU: {} (VRAM {} MB, video_support={})",
        ginfo.name, ginfo.dedicated_video_memory_mb, ginfo.video_support
    );

    let mut desktop = if capture_display {
        let cap = DesktopCapture::new(&gpu, width, height)?;
        let (dw, dh) = cap.desktop_size();
        println!("Capture: DXGI Desktop Duplication ({dw}x{dh} -> {width}x{height} NV12 on GPU)");
        Some(cap)
    } else {
        None
    };

    let mut wasapi = if capture_display {
        match WasapiCapture::system_loopback() {
            Ok(cap) => {
                let (rate, ch) = cap.format_info();
                println!("Audio: WASAPI system loopback ({rate} Hz, {ch} ch -> 48 kHz stereo AAC-LC {audio_kbps} kbps)");
                Some(cap)
            }
            Err(err) => {
                eprintln!("[WARN] WASAPI loopback unavailable ({err}); recording video only");
                None
            }
        }
    } else {
        None
    };
    let mut aac_encoder = if wasapi.is_some() {
        Some(WindowsAacEncoder::new(audio_kbps * 1000)?)
    } else {
        None
    };

    let cfg = H264EncoderConfig {
        width,
        height,
        fps,
        bitrate_bps: bitrate_kbps * 1000,
    };
    let mut encoder = WindowsH264Encoder::new(&gpu, cfg)?;
    println!(
        "Encoder: H.264 {} ({}x{}@{}fps, {} kbps)",
        if encoder.is_hardware() { "hardware" } else { "software" },
        width,
        height,
        fps,
        bitrate_kbps
    );

    let info = StreamInfo {
        width,
        height,
        fps,
        video_kbps: bitrate_kbps,
        audio_kbps: if aac_encoder.is_some() { audio_kbps } else { 0 },
        hevc: false,
    };
    let mut headers = Headers::default();
    if aac_encoder.is_some() {
        headers.update(&flv::audio_sequence_header());
    }
    let workers = OutputWorkers::default();
    let noop_kf = Arc::new(|_, _| {});
    let recorder = Recorder::start(out_dir, info, headers, noop_kf, &workers)
        .map_err(|e| format!("Recorder::start failed: {e}"))?;
    let mp4_path = recorder.path.clone();

    let total_input_frames = secs * fps;
    let frame_period = Duration::from_nanos(1_000_000_000 / u64::from(fps));
    let started = Instant::now();
    let mut encoded_frames = 0u32;
    let mut encoded_audio = 0u32;
    let mut pcm_buf: Vec<i16> = Vec::with_capacity(AUDIO_SAMPLE_RATE as usize);

    let push_encoded = |frames: Vec<platform::windows::h264_encoder::EncodedFrame>,
                        encoded_frames: &mut u32| {
        for f in frames {
            if let Some(avcc) = f.avcc_header {
                let hdr = flv::video_sequence_header_track(&avcc, false, 0);
                recorder.push(&hdr);
            }
            if let Some(pkt) = flv::video_frame_track(
                f.avcc_data.len(),
                f.keyframe,
                f.pts_ms,
                0,
                false,
                0,
                |dst| {
                    dst.extend_from_slice(&f.avcc_data);
                    true
                },
            ) {
                recorder.push(&pkt);
                *encoded_frames += 1;
            }
        }
    };

    if let Some(cap) = desktop.as_mut() {
        // Espera breve inicial para asegurar que el primer frame real del escritorio esté en VRAM.
        for _ in 0..10 {
            let _ = cap.capture_nv12(20)?;
            if cap.has_captured_frame() {
                break;
            }
        }
        // Descarta cualquier audio acumulado antes de t=0.
        if let Some(aud) = wasapi.as_mut() {
            pcm_buf.clear();
            let _ = aud.drain_into(&mut pcm_buf);
            pcm_buf.clear();
        }
        let rec_start = Instant::now();
        for i in 0..total_input_frames {
            let target_time = rec_start + frame_period * i;
            let now = Instant::now();
            if target_time > now {
                std::thread::sleep(target_time - now);
            }
            let tex = cap.capture_nv12(4)?;
            let pts_ms = (u64::from(i) * 1000 / u64::from(fps)) as u32;
            let frames = encoder.encode_texture(tex, pts_ms)?;
            push_encoded(frames, &mut encoded_frames);

            if let (Some(aud), Some(aac)) = (wasapi.as_mut(), aac_encoder.as_mut()) {
                pcm_buf.clear();
                let _ = aud.drain_into(&mut pcm_buf);
                // Si Windows no entrega paquetes en silencio total, generamos silencio exacto
                // para mantener el reloj de audio continuo sin huecos.
                if pcm_buf.is_empty() {
                    let frame_samples = (AUDIO_SAMPLE_RATE / fps) as usize * 2;
                    pcm_buf.resize(frame_samples, 0);
                }
                for pkt in aac.encode_pcm_i16(&pcm_buf)? {
                    recorder.push(&flv::audio_frame_track(&pkt.data, pkt.pts_ms, 0));
                    encoded_audio += 1;
                }
            }
        }
    } else {
        for i in 0..total_input_frames {
            let tex = WindowsH264Encoder::make_test_nv12_texture(&gpu, width, height, i)?;
            let pts_ms = (u64::from(i) * 1000 / u64::from(fps)) as u32;
            let frames = encoder.encode_texture(&tex, pts_ms)?;
            push_encoded(frames, &mut encoded_frames);
        }
    }
    let tail = encoder.finish()?;
    push_encoded(tail, &mut encoded_frames);
    if let Some(aac) = aac_encoder.as_mut() {
        for pkt in aac.finish()? {
            recorder.push(&flv::audio_frame_track(&pkt.data, pkt.pts_ms, 0));
            encoded_audio += 1;
        }
    }

    drop(recorder);
    workers.wait();

    let elapsed = started.elapsed().as_secs_f64();
    let file_bytes = std::fs::metadata(&mp4_path).map(|m| m.len()).unwrap_or(0);
    println!(
        "Selftest OK: {} video frames + {} AAC packets in {:.2}s ({:.1} fps) -> {} ({} bytes)",
        encoded_frames,
        encoded_audio,
        elapsed,
        f64::from(encoded_frames) / elapsed.max(0.001),
        mp4_path.display(),
        file_bytes
    );
    if encoded_frames == 0 || file_bytes == 0 {
        return Err("MP4 output is empty".to_string());
    }
    Ok(())
}

/// ¿Está la opción `name` entre los argumentos?
fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

/// El valor de la opción `name` (el argumento que la sigue).
fn arg_value(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

/// Reemplaza el proceso por el mismo ejecutable, con los mismos argumentos y
/// `key=value` en el entorno. Sólo vuelve si no se pudo (y se sigue sin ella).
#[cfg(target_os = "macos")]
fn relaunch_with_env(key: &str, value: &str) {
    use std::os::unix::process::CommandExt;
    let Ok(exe) = std::env::current_exe() else { return };
    let mut args = std::env::args_os();
    let arg0 = args.next().unwrap_or_else(|| exe.clone().into_os_string());
    let error = std::process::Command::new(&exe).arg0(arg0).args(args).env(key, value).exec();
    eprintln!("[WARN] No se pudo relanzar con {key}={value}: {error}");
}
