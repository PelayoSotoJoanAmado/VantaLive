// SPDX-License-Identifier: GPL-3.0-only
//! Fuente navegador offscreen en Windows mediante Microsoft Edge WebView2.
//!
//! Renderiza una URL HTTP/HTTPS en un hilo STA dedicado con fondo transparente
//! (`DefaultBackgroundColor = 0`) y captura frames RGBA8 de forma continua vía
//! `ICoreWebView2::CapturePreview(PNG)` sin bloquear el hilo de UI ni el compositor D3D11.
//!
//! Todo el FFI `unsafe` vive encapsulado en este módulo dentro de `crates/platform/`
//! con comentarios `// SAFETY:`.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::io::Cursor;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG, COREWEBVIEW2_COLOR,
    CreateCoreWebView2EnvironmentWithOptions, GetAvailableCoreWebView2BrowserVersionString,
    ICoreWebView2, ICoreWebView2Controller, ICoreWebView2Controller2, ICoreWebView2Environment,
};
use webview2_com::{
    CapturePreviewCompletedHandler, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, take_pwstr,
};
use windows::Win32::Foundation::{HGLOBAL, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize, IStream, STREAM_SEEK_SET,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, KillTimer,
    MSG, PostMessageW, PostQuitMessage, RegisterClassW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOZORDER, SetTimer, SetWindowPos, ShowWindow, TranslateMessage, WM_APP,
    WM_TIMER, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{HSTRING, Interface, PCWSTR, PWSTR, w};

/// Ancho por defecto de una fuente navegador.
pub const DEFAULT_WEB_WIDTH: u32 = 1280;
/// Alto por defecto de una fuente navegador.
pub const DEFAULT_WEB_HEIGHT: u32 = 720;
/// Dimensión mínima permitida para el viewport WebView2.
pub const MIN_WEB_DIMENSION: u32 = 64;
/// Dimensión máxima permitida para el viewport WebView2.
pub const MAX_WEB_DIMENSION: u32 = 3840;

const CAPTURE_INTERVAL_MS: u32 = 66; // ~15 fps suaves para alertas/chat/widgets
const TIMER_CAPTURE_ID: usize = 1;
const WM_APP_WEB_CMD: u32 = WM_APP + 0x42;

static REGISTER_HOST_CLASS: Once = Once::new();
const HOST_CLASS_NAME: PCWSTR = w!("VantaLiveWebView2OffscreenHost");

/// Acota las dimensiones del viewport WebView2 a un rango seguro (`64..=3840`),
/// usando `1280×720` si alguna dimensión llega a 0.
pub fn sanitize_web_dimensions(width: u32, height: u32) -> (u32, u32) {
    let w = if width == 0 { DEFAULT_WEB_WIDTH } else { width };
    let h = if height == 0 { DEFAULT_WEB_HEIGHT } else { height };
    (
        w.clamp(MIN_WEB_DIMENSION, MAX_WEB_DIMENSION),
        h.clamp(MIN_WEB_DIMENSION, MAX_WEB_DIMENSION),
    )
}

/// Valida y normaliza una URL para WebView2 (acepta `http://`, `https://`, `about:blank`,
/// `data:text/html,...`; antepone `https://` si falta esquema y rechaza esquemas inseguros).
pub fn normalize_web_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Browser URL cannot be empty".to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower == "about:blank"
        || lower.starts_with("data:text/html")
    {
        return Ok(trimmed.to_string());
    }
    if lower.contains("://")
        || lower.starts_with("javascript:")
        || lower.starts_with("file:")
        || lower.starts_with("vbscript:")
    {
        return Err(format!(
            "Unsupported browser URL scheme (use http:// or https://): {trimmed}"
        ));
    }
    Ok(format!("https://{trimmed}"))
}

/// Devuelve la versión del Runtime de Microsoft Edge WebView2 instalado, o `None` si no está disponible.
pub fn webview2_runtime_version() -> Option<String> {
    let mut version_pwstr = PWSTR::null();
    // SAFETY: `GetAvailableCoreWebView2BrowserVersionString` acepta un puntero nulo para el runtime
    // del sistema y escribe una cadena `CoTaskMem` en `version_pwstr` si tiene éxito.
    let hr = unsafe {
        GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), &mut version_pwstr)
    };
    if hr.is_err() || version_pwstr.is_null() {
        return None;
    }
    let version = take_pwstr(version_pwstr);
    if version.trim().is_empty() {
        None
    } else {
        Some(version)
    }
}

/// Indica si el runtime de WebView2 está instalado y disponible en este equipo Windows.
pub fn is_webview2_available() -> bool {
    webview2_runtime_version().is_some()
}

/// Textura GPU D3D11 (`DXGI_FORMAT_R8G8B8A8_UNORM`) reutilizada entre frames de un `WebViewCapture`.
pub struct WebViewGpuTexture {
    texture: ID3D11Texture2D,
    width: u32,
    height: u32,
    last_seq: u64,
}

impl WebViewGpuTexture {
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }
}

struct WebViewFrame {
    seq: u64,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

enum WebCommand {
    SetUrl(String),
    Reload,
    Resize(u32, u32),
    Stop,
}

struct SharedWebViewState {
    latest_frame: Mutex<Option<WebViewFrame>>,
    frame_seq: AtomicU64,
    commands: Mutex<VecDeque<WebCommand>>,
    host_hwnd: AtomicU64,
    alive: AtomicBool,
    last_error: Mutex<Option<String>>,
}

/// Sesión offscreen de WebView2 ejecutada en un hilo STA dedicado con fondo transparente.
pub struct WebViewCapture {
    url: Mutex<String>,
    size: Mutex<(u32, u32)>,
    shared: Arc<SharedWebViewState>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl WebViewCapture {
    /// Abre una instancia offscreen de WebView2 apuntando a `url` con resolución `(width, height)`.
    /// Si el runtime de WebView2 no está instalado, devuelve un error amigable sin crashear.
    pub fn open(url: &str, width: u32, height: u32) -> Result<Self, String> {
        let normalized_url = normalize_web_url(url)?;
        let (w, h) = sanitize_web_dimensions(width, height);

        if webview2_runtime_version().is_none() {
            return Err(
                "Microsoft Edge WebView2 Runtime is not installed on this system. Install the Evergreen WebView2 Runtime to enable Browser sources."
                    .to_string(),
            );
        }

        let shared = Arc::new(SharedWebViewState {
            latest_frame: Mutex::new(None),
            frame_seq: AtomicU64::new(0),
            commands: Mutex::new(VecDeque::new()),
            host_hwnd: AtomicU64::new(0),
            alive: AtomicBool::new(true),
            last_error: Mutex::new(None),
        });

        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        let thread_shared = Arc::clone(&shared);
        let thread_url = normalized_url.clone();

        let worker = std::thread::Builder::new()
            .name("vantalive-webview".to_string())
            .spawn(move || {
                webview_worker_loop(thread_url, w, h, thread_shared, init_tx);
            })
            .map_err(|e| format!("Failed to spawn WebView2 worker thread: {e}"))?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                url: Mutex::new(normalized_url),
                size: Mutex::new((w, h)),
                shared,
                worker: Some(worker),
            }),
            Ok(Err(err)) => {
                let _ = worker.join();
                Err(err)
            }
            Err(_) => {
                let _ = worker.join();
                Err("WebView2 worker exited unexpectedly during initialization".to_string())
            }
        }
    }

    /// URL actual configurada en la sesión.
    pub fn url(&self) -> String {
        self.url
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Dimensiones actuales `(width, height)` del viewport.
    pub fn dimensions(&self) -> (u32, u32) {
        *self.size.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Indica si el hilo STA de WebView2 sigue activo.
    pub fn is_alive(&self) -> bool {
        self.shared.alive.load(Ordering::Acquire)
    }

    /// Último error reportado por el hilo STA, si hubo alguno.
    pub fn last_error(&self) -> Option<String> {
        self.shared
            .last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Navega a una nueva URL sin recrear la instancia WebView2.
    pub fn set_url(&self, url: &str) -> Result<(), String> {
        let normalized = normalize_web_url(url)?;
        *self.url.lock().unwrap_or_else(|e| e.into_inner()) = normalized.clone();
        self.push_command(WebCommand::SetUrl(normalized));
        Ok(())
    }

    /// Recarga la página actual (`ICoreWebView2::Reload`).
    pub fn reload(&self) {
        self.push_command(WebCommand::Reload);
    }

    /// Redimensiona el viewport offscreen de WebView2.
    pub fn resize(&self, width: u32, height: u32) {
        let (w, h) = sanitize_web_dimensions(width, height);
        *self.size.lock().unwrap_or_else(|e| e.into_inner()) = (w, h);
        self.push_command(WebCommand::Resize(w, h));
    }

    fn push_command(&self, cmd: WebCommand) {
        self.shared
            .commands
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(cmd);
        let raw_hwnd = self.shared.host_hwnd.load(Ordering::Acquire);
        if raw_hwnd != 0 {
            let hwnd = HWND(raw_hwnd as *mut c_void);
            // SAFETY: `hwnd` es el HWND del host offscreen mientras el worker está vivo;
            // `PostMessageW` es thread-safe y despierta `GetMessageW` en el hilo STA.
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_APP_WEB_CMD, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// Sube el frame RGBA8 más reciente a `target` en VRAM (`DXGI_FORMAT_R8G8B8A8_UNORM`).
    /// Devuelve `Ok(true)` si se subió un frame nuevo.
    pub fn upload_latest_to_gpu(
        &self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        target: &mut Option<WebViewGpuTexture>,
    ) -> Result<bool, String> {
        let cur_seq = self.shared.frame_seq.load(Ordering::Acquire);
        if cur_seq == 0 {
            return Ok(false);
        }
        if let Some(existing) = target.as_ref()
            && existing.last_seq == cur_seq
        {
            return Ok(false);
        }

        let frame_guard = self
            .shared
            .latest_frame
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(frame) = frame_guard.as_ref() else {
            return Ok(false);
        };
        if frame.width == 0 || frame.height == 0 {
            return Ok(false);
        }
        let expected_len = (frame.width as usize)
            .saturating_mul(frame.height as usize)
            .saturating_mul(4);
        if frame.rgba.len() < expected_len {
            return Ok(false);
        }

        let needs_alloc = target
            .as_ref()
            .is_none_or(|t| t.width != frame.width || t.height != frame.height);
        if needs_alloc {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: frame.width,
                Height: frame.height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex: Option<ID3D11Texture2D> = None;
            // SAFETY: `device` es COM válido; crea textura RGBA8 en VRAM para el frame WebView2.
            unsafe {
                device
                    .CreateTexture2D(&desc, None, Some(&mut tex))
                    .map_err(|e| format!("CreateTexture2D(WebView2 RGBA) failed: {e}"))?;
            }
            let texture = tex
                .ok_or_else(|| "CreateTexture2D(WebView2 RGBA) returned null".to_string())?;
            *target = Some(WebViewGpuTexture {
                texture,
                width: frame.width,
                height: frame.height,
                last_seq: 0,
            });
        }

        if let Some(gpu_tex) = target.as_mut() {
            // SAFETY: `gpu_tex.texture` tiene dimensiones `(frame.width, frame.height)` en `R8G8B8A8_UNORM`
            // y `frame.rgba` contiene al menos `frame.width * frame.height * 4` bytes válidos.
            unsafe {
                context.UpdateSubresource(
                    &gpu_tex.texture,
                    0,
                    None,
                    frame.rgba.as_ptr().cast::<c_void>(),
                    frame.width * 4,
                    0,
                );
            }
            gpu_tex.last_seq = frame.seq;
            return Ok(true);
        }
        Ok(false)
    }

    /// Detiene ordenadamente el hilo STA de WebView2 y libera el controlador.
    pub fn stop(&mut self) {
        self.push_command(WebCommand::Stop);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        self.shared.alive.store(false, Ordering::Release);
    }
}

impl Drop for WebViewCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Guardia RAII para `CoInitializeEx(COINIT_APARTMENTTHREADED)` en el hilo STA de WebView2.
struct StaComGuard;

impl StaComGuard {
    fn init() -> Result<Self, String> {
        // SAFETY: Inicializa COM en modo STA en el hilo dedicado de WebView2.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_err() {
            return Err(format!("CoInitializeEx(STA) for WebView2 failed: {hr:?}"));
        }
        Ok(Self)
    }
}

impl Drop for StaComGuard {
    fn drop(&mut self) {
        // SAFETY: Empareja el `CoInitializeEx` exitoso en este mismo hilo STA.
        unsafe {
            CoUninitialize();
        }
    }
}

unsafe extern "system" fn host_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Delega mensajes estándar Win32 a `DefWindowProcW`.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn create_offscreen_host_window(width: u32, height: u32) -> Result<HWND, String> {
    // SAFETY: `GetModuleHandleW(None)` devuelve el `HMODULE` del ejecutable actual.
    let hinstance = unsafe {
        GetModuleHandleW(None).map_err(|e| format!("GetModuleHandleW failed: {e}"))?
    };

    REGISTER_HOST_CLASS.call_once(|| {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(host_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: HOST_CLASS_NAME,
            ..Default::default()
        };
        // SAFETY: Registra la clase de ventana Win32 una sola vez por proceso.
        unsafe {
            let _ = RegisterClassW(&wc);
        }
    });

    // SAFETY: Crea una ventana offscreen sin entrada en barra de tareas ni robo de foco.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
            HOST_CLASS_NAME,
            w!("VantaLive WebView2 Host"),
            WS_POPUP,
            -32000,
            -32000,
            width as i32,
            height as i32,
            None,
            None,
            Some(hinstance.into()),
            None,
        )
        .map_err(|e| format!("CreateWindowExW(WebView2 host) failed: {e}"))?
    };

    let cloak: u32 = 1;
    // SAFETY: Oculta la ventana ante DWM (`DWMWA_CLOAK`) para que nunca aparezca en pantalla o Alt+Tab.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_CLOAK,
            (&raw const cloak).cast::<c_void>(),
            std::mem::size_of::<u32>() as u32,
        );
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    }

    Ok(hwnd)
}

fn webview2_user_data_dir() -> PathBuf {
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA")
        && !local_app_data.trim().is_empty()
    {
        return PathBuf::from(local_app_data)
            .join("VantaLive")
            .join("WebView2");
    }
    std::env::temp_dir().join("VantaLive-WebView2")
}

fn webview_worker_loop(
    initial_url: String,
    initial_w: u32,
    initial_h: u32,
    shared: Arc<SharedWebViewState>,
    init_tx: std::sync::mpsc::SyncSender<Result<(), String>>,
) {
    let _com = match StaComGuard::init() {
        Ok(g) => g,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            shared.alive.store(false, Ordering::Release);
            return;
        }
    };

    let hwnd = match create_offscreen_host_window(initial_w, initial_h) {
        Ok(h) => h,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            shared.alive.store(false, Ordering::Release);
            return;
        }
    };

    let user_data_dir = webview2_user_data_dir();
    let _ = std::fs::create_dir_all(&user_data_dir);
    let user_data_hstring = HSTRING::from(user_data_dir.as_os_str());

    let env_slot: Rc<RefCell<Option<ICoreWebView2Environment>>> = Rc::new(RefCell::new(None));
    let env_slot_cb = Rc::clone(&env_slot);
    let env_wait = CreateCoreWebView2EnvironmentCompletedHandler::wait_for_async_operation(
        Box::new(move |handler| {
            // SAFETY: `CreateCoreWebView2EnvironmentWithOptions` invoca `handler` en este hilo STA.
            unsafe {
                CreateCoreWebView2EnvironmentWithOptions(
                    PCWSTR::null(),
                    PCWSTR(user_data_hstring.as_ptr()),
                    None,
                    &handler,
                )
                .map_err(webview2_com::Error::from)
            }
        }),
        Box::new(move |hr, env| {
            hr?;
            *env_slot_cb.borrow_mut() = env;
            Ok(())
        }),
    )
    .map_err(|e| format!("Failed to initialize WebView2 environment: {e}"));

    let env = match env_wait.and_then(|()| {
        env_slot
            .borrow_mut()
            .take()
            .ok_or_else(|| "CreateCoreWebView2Environment returned null".to_string())
    }) {
        Ok(e) => e,
        Err(err) => {
            // SAFETY: Limpia la ventana host creada en este hilo STA.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            let _ = init_tx.send(Err(err));
            shared.alive.store(false, Ordering::Release);
            return;
        }
    };

    let env_for_ctrl = env.clone();
    let ctrl_slot: Rc<RefCell<Option<ICoreWebView2Controller>>> = Rc::new(RefCell::new(None));
    let ctrl_slot_cb = Rc::clone(&ctrl_slot);
    let ctrl_wait = CreateCoreWebView2ControllerCompletedHandler::wait_for_async_operation(
        Box::new(move |handler| {
            // SAFETY: `CreateCoreWebView2Controller` vincula el controlador a `hwnd` en este hilo STA.
            unsafe {
                env_for_ctrl
                    .CreateCoreWebView2Controller(hwnd, &handler)
                    .map_err(webview2_com::Error::from)
            }
        }),
        Box::new(move |hr, ctrl| {
            hr?;
            *ctrl_slot_cb.borrow_mut() = ctrl;
            Ok(())
        }),
    )
    .map_err(|e| format!("Failed to create WebView2 controller: {e}"));

    let controller = match ctrl_wait.and_then(|()| {
        ctrl_slot
            .borrow_mut()
            .take()
            .ok_or_else(|| "CreateCoreWebView2Controller returned null".to_string())
    }) {
        Ok(c) => c,
        Err(err) => {
            // SAFETY: Limpia la ventana host creada en este hilo STA.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            let _ = init_tx.send(Err(err));
            shared.alive.store(false, Ordering::Release);
            return;
        }
    };

    // Configurar fondo transparente (DefaultBackgroundColor = { A: 0, R: 0, G: 0, B: 0 }).
    if let Ok(controller2) = controller.cast::<ICoreWebView2Controller2>() {
        let transparent = COREWEBVIEW2_COLOR {
            A: 0,
            R: 0,
            G: 0,
            B: 0,
        };
        // SAFETY: `controller2` es COM válido en este hilo STA.
        unsafe {
            if let Err(err) = controller2.SetDefaultBackgroundColor(transparent) {
                log::warn!("WebView2 SetDefaultBackgroundColor(transparent) failed: {err}");
            }
        }
    }

    let bounds = RECT {
        left: 0,
        top: 0,
        right: initial_w as i32,
        bottom: initial_h as i32,
    };
    // SAFETY: `controller` es COM válido en este hilo STA.
    unsafe {
        let _ = controller.SetBounds(bounds);
        let _ = controller.SetIsVisible(true);
    }

    // SAFETY: `CoreWebView2()` devuelve la interfaz `ICoreWebView2` del controlador recién creado.
    let webview: ICoreWebView2 = match unsafe { controller.CoreWebView2() } {
        Ok(wv) => wv,
        Err(err) => {
            // SAFETY: Cierra el controlador y destruye la ventana host antes de abortar.
            unsafe {
                let _ = controller.Close();
                let _ = DestroyWindow(hwnd);
            }
            let _ = init_tx.send(Err(format!("ICoreWebView2Controller::CoreWebView2 failed: {err}")));
            shared.alive.store(false, Ordering::Release);
            return;
        }
    };

    // Ajustes limpios para overlay (sin menú contextual, sin barra de estado, sin zoom manual).
    // SAFETY: `Settings()` y sus setters son llamadas COM válidas en el hilo STA.
    unsafe {
        if let Ok(settings) = webview.Settings() {
            let _ = settings.SetAreDefaultContextMenusEnabled(false);
            let _ = settings.SetIsStatusBarEnabled(false);
            let _ = settings.SetIsZoomControlEnabled(false);
            let _ = settings.SetAreDevToolsEnabled(false);
        }
    }

    let initial_hurl = HSTRING::from(&initial_url);
    // SAFETY: `Navigate` inicia la carga de la URL en el hilo STA.
    if let Err(err) = unsafe { webview.Navigate(PCWSTR(initial_hurl.as_ptr())) } {
        log::warn!("WebView2 initial Navigate({initial_url}) failed: {err}");
    }

    shared
        .host_hwnd
        .store(hwnd.0 as usize as u64, Ordering::Release);

    // SAFETY: Inicia el temporizador de captura periódica (~15 fps) en `hwnd`.
    unsafe {
        SetTimer(Some(hwnd), TIMER_CAPTURE_ID, CAPTURE_INTERVAL_MS, None);
    }

    log::info!(
        "WebView2 offscreen source initialized ({}x{}, url={})",
        initial_w,
        initial_h,
        initial_url
    );
    let _ = init_tx.send(Ok(()));

    let capture_in_flight = Rc::new(Cell::new(false));
    let mut msg = MSG::default();

    loop {
        // SAFETY: Bucle de mensajes STA estándar de Win32 para despachar callbacks COM de WebView2.
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 <= 0 {
            break;
        }

        if msg.message == WM_APP_WEB_CMD {
            let mut should_stop = false;
            loop {
                let next_cmd = shared
                    .commands
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .pop_front();
                let Some(cmd) = next_cmd else {
                    break;
                };
                match cmd {
                    WebCommand::SetUrl(new_url) => {
                        let hurl = HSTRING::from(&new_url);
                        // SAFETY: `webview` es COM válido en este hilo STA.
                        if let Err(err) = unsafe { webview.Navigate(PCWSTR(hurl.as_ptr())) } {
                            log::warn!("WebView2 Navigate({new_url}) failed: {err}");
                        }
                    }
                    WebCommand::Reload => {
                        // SAFETY: `webview` es COM válido en este hilo STA.
                        if let Err(err) = unsafe { webview.Reload() } {
                            log::warn!("WebView2 Reload failed: {err}");
                        }
                    }
                    WebCommand::Resize(w, h) => {
                        let new_bounds = RECT {
                            left: 0,
                            top: 0,
                            right: w as i32,
                            bottom: h as i32,
                        };
                        // SAFETY: Redimensiona la ventana host y los límites del controlador en el hilo STA.
                        unsafe {
                            let _ = SetWindowPos(
                                hwnd,
                                None,
                                0,
                                0,
                                w as i32,
                                h as i32,
                                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                            );
                            let _ = controller.SetBounds(new_bounds);
                        }
                    }
                    WebCommand::Stop => {
                        should_stop = true;
                        break;
                    }
                }
            }
            if should_stop {
                break;
            }
            continue;
        }

        if msg.message == WM_TIMER && msg.wParam.0 == TIMER_CAPTURE_ID {
            if !capture_in_flight.get() {
                trigger_capture_preview(&webview, &shared, &capture_in_flight);
            }
            continue;
        }

        // SAFETY: Traduce y despacha mensajes estándar al procedimiento de ventana de WebView2.
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    shared.host_hwnd.store(0, Ordering::Release);
    // SAFETY: Limpieza ordenada de temporizador, controlador WebView2 y ventana host en el hilo STA.
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_CAPTURE_ID);
        let _ = controller.Close();
        let _ = DestroyWindow(hwnd);
        PostQuitMessage(0);
    }
    shared.alive.store(false, Ordering::Release);
}

fn trigger_capture_preview(
    webview: &ICoreWebView2,
    shared: &Arc<SharedWebViewState>,
    in_flight: &Rc<Cell<bool>>,
) {
    // SAFETY: Crea un `IStream` respaldado por memoria `HGLOBAL` que se libera al soltar el COM.
    let stream: IStream = match unsafe { CreateStreamOnHGlobal(HGLOBAL::default(), true) } {
        Ok(s) => s,
        Err(err) => {
            log::debug!("CreateStreamOnHGlobal(WebView2) failed: {err}");
            return;
        }
    };

    in_flight.set(true);
    let in_flight_cb = Rc::clone(in_flight);
    let shared_cb = Arc::clone(shared);
    let stream_cb = stream.clone();

    let handler = CapturePreviewCompletedHandler::create(Box::new(move |hr| {
        in_flight_cb.set(false);
        if hr.is_err() {
            return Ok(());
        }
        if let Ok(png_bytes) = read_all_istream(&stream_cb)
            && let Ok((width, height, rgba)) = decode_png_to_rgba(&png_bytes)
        {
            let seq = shared_cb.frame_seq.fetch_add(1, Ordering::AcqRel) + 1;
            let mut guard = shared_cb
                .latest_frame
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *guard = Some(WebViewFrame {
                seq,
                width,
                height,
                rgba,
            });
        }
        Ok(())
    }));

    // SAFETY: `webview`, `stream` y `handler` son punteros COM válidos en el hilo STA.
    let res = unsafe {
        webview.CapturePreview(
            COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
            &stream,
            &handler,
        )
    };
    if res.is_err() {
        in_flight.set(false);
    }
}

fn read_all_istream(stream: &IStream) -> Result<Vec<u8>, String> {
    // SAFETY: Rebobina el `IStream` al inicio antes de leer.
    unsafe {
        stream
            .Seek(0, STREAM_SEEK_SET, None)
            .map_err(|e| format!("IStream::Seek failed: {e}"))?;
    }
    let mut out = Vec::new();
    let mut chunk = [0u8; 32 * 1024];
    loop {
        let mut read_bytes = 0u32;
        // SAFETY: `chunk` es un buffer válido de `chunk.len()` bytes; `Read` escribe como máximo `chunk.len()`.
        let hr = unsafe {
            stream.Read(
                chunk.as_mut_ptr().cast::<c_void>(),
                chunk.len() as u32,
                Some(&mut read_bytes),
            )
        };
        if hr.is_err() {
            return Err(format!("IStream::Read failed: {hr:?}"));
        }
        if read_bytes == 0 {
            break;
        }
        out.extend_from_slice(&chunk[..read_bytes as usize]);
    }
    Ok(out)
}

/// Decodifica bytes PNG en un buffer RGBA8 straight `(width, height, pixels)` preservando el canal alfa.
pub(crate) fn decode_png_to_rgba(png_bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("PNG read_info failed: {e}"))?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("PNG next_frame failed: {e}"))?;
    let bytes = &buf[..info.buffer_size()];
    let (w, h) = (info.width, info.height);
    let pixel_count = (w as usize).saturating_mul(h as usize);

    let rgba = match info.color_type {
        png::ColorType::Rgba => bytes.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity(pixel_count * 4);
            for px in bytes.chunks_exact(3) {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity(pixel_count * 4);
            for px in bytes.chunks_exact(2) {
                out.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity(pixel_count * 4);
            for &g in bytes {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        other => {
            return Err(format!("Unsupported PNG color type: {other:?}"));
        }
    };
    Ok((w, h, rgba))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_web_url_handles_schemes_and_rejects_invalid() {
        assert_eq!(
            normalize_web_url("https://streamelements.com/overlay/123").unwrap(),
            "https://streamelements.com/overlay/123"
        );
        assert_eq!(
            normalize_web_url("  http://localhost:8080/chat  ").unwrap(),
            "http://localhost:8080/chat"
        );
        assert_eq!(
            normalize_web_url("example.com/alerts").unwrap(),
            "https://example.com/alerts"
        );
        assert_eq!(normalize_web_url("about:blank").unwrap(), "about:blank");
        assert!(normalize_web_url("   ").is_err());
        assert!(normalize_web_url("javascript:alert(1)").is_err());
        assert!(normalize_web_url("file:///C:/Windows/win.ini").is_err());
    }

    #[test]
    fn sanitize_web_dimensions_clamps_and_defaults() {
        assert_eq!(
            sanitize_web_dimensions(0, 0),
            (DEFAULT_WEB_WIDTH, DEFAULT_WEB_HEIGHT)
        );
        assert_eq!(
            sanitize_web_dimensions(10, 99999),
            (MIN_WEB_DIMENSION, MAX_WEB_DIMENSION)
        );
        assert_eq!(sanitize_web_dimensions(800, 600), (800, 600));
    }

    #[test]
    fn decode_png_to_rgba_preserves_alpha_transparency() {
        let mut png_data = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_data, 2, 2);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().expect("write png header");
            let pixels: [u8; 16] = [
                0, 0, 0, 0, // fully transparent
                255, 0, 128, 128, // semi-transparent
                10, 20, 30, 255, // opaque
                255, 255, 255, 0, // transparent white
            ];
            writer.write_image_data(&pixels).expect("write png data");
        }
        let (w, h, rgba) = decode_png_to_rgba(&png_data).expect("decode rgba png");
        assert_eq!((w, h), (2, 2));
        assert_eq!(rgba.len(), 16);
        assert_eq!(&rgba[0..4], &[0, 0, 0, 0]);
        assert_eq!(&rgba[4..8], &[255, 0, 128, 128]);
        assert_eq!(&rgba[8..12], &[10, 20, 30, 255]);
        assert_eq!(&rgba[12..16], &[255, 255, 255, 0]);
    }

    #[test]
    fn webview2_runtime_detection_is_graceful() {
        // Debe devolver Some(version) o None sin crashear en cualquier entorno Windows.
        let version = webview2_runtime_version();
        assert_eq!(is_webview2_available(), version.is_some());
    }
}
