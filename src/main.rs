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
    println!(
        "Midulive {} — Windows port ({}) — portable core ready",
        env!("CARGO_PKG_VERSION"),
        platform::windows::BACKEND_NAME,
    );
    logging::flush();
}

/// ¿Está la opción `name` entre los argumentos?
#[cfg(target_os = "macos")]
fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

/// El valor de la opción `name` (el argumento que la sigue).
#[cfg(target_os = "macos")]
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
