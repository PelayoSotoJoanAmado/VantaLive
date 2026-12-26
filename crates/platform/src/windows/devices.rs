// SPDX-License-Identifier: GPL-3.0-only
//! Enumeración de dispositivos en Windows (monitores DXGI, endpoints de audio
//! WASAPI, cámaras Media Foundation, ventanas visibles Win32) y consulta de
//! espacio libre en disco (`GetDiskFreeSpaceExW`).

use super::gpu::GpuDevice;
use super::mf::MfSession;
use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use windows::Win32::Foundation::{HWND, LPARAM, PROPERTYKEY, RECT, TRUE};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_NOT_FOUND, IDXGIAdapter, IDXGIDevice};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, GdiFlush, HALFTONE, HBITMAP, HDC, HGDIOBJ, ReleaseDC, SRCCOPY,
    SelectObject, SetBrushOrgEx, SetStretchBltMode, StretchBlt, GetDC,
};
use windows::Win32::Media::Audio::{
    DEVICE_STATE_ACTIVE, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, eCapture, eConsole,
    eRender,
};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_E_ATTRIBUTENOTFOUND,
    MFCreateAttributes, MFEnumDeviceSources,
};
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetForegroundWindow, GetWindowLongW, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow,
    IsWindowVisible, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, GUID, Interface, PCWSTR, PWSTR};

/// `PKEY_Device_FriendlyName` = `{a45c254e-df1c-4efd-8020-67d146a850e0}`, pid 14.
const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

/// Información de un monitor conectado al adaptador DXGI activo.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayInfo {
    pub index: u32,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub attached_to_desktop: bool,
    pub primary: bool,
}

/// Dirección de un dispositivo de audio WASAPI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioFlow {
    Output,
    Input,
}

/// Información de un endpoint de audio activo en WASAPI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub flow: AudioFlow,
    pub is_default: bool,
}

/// Información de una cámara web / dispositivo de captura de vídeo (Media Foundation).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraDeviceInfo {
    /// Enlace simbólico único del dispositivo en Media Foundation.
    pub id: String,
    /// Nombre legible de la cámara.
    pub name: String,
}

/// Información de una ventana de nivel superior visible y capturable (Win32).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowInfo {
    /// Identificador HWND como entero portable (`isize as u64`).
    pub hwnd_id: u64,
    /// Título visible de la ventana.
    pub title: String,
    /// Ancho actual de la ventana en píxeles.
    pub width: u32,
    /// Alto actual de la ventana en píxeles.
    pub height: u32,
}

struct ComGuard(bool);

impl ComGuard {
    fn init_multithreaded() -> Self {
        // SAFETY: Inicializa COM en el hilo actual en modo multihilo; sólo llamaremos
        // `CoUninitialize` en `Drop` si esta llamada devolvió éxito (`S_OK`/`S_FALSE`).
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self(hr.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: Balancea exactamente el `CoInitializeEx` exitoso de `ComGuard::init_multithreaded`
            // después de liberar todas las interfaces COM locales.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// Enumera los monitores conectados al adaptador DXGI del dispositivo `gpu`.
pub fn enumerate_displays(gpu: &GpuDevice) -> Result<Vec<DisplayInfo>, String> {
    let dxgi_device: IDXGIDevice = gpu
        .device()
        .cast()
        .map_err(|e| format!("ID3D11Device -> IDXGIDevice cast failed: {e}"))?;
    // SAFETY: `dxgi_device` es un puntero COM válido obtenido del `GpuDevice`.
    let adapter: IDXGIAdapter = unsafe {
        dxgi_device
            .GetAdapter()
            .map_err(|e| format!("IDXGIDevice::GetAdapter failed: {e}"))?
    };

    let mut displays = Vec::new();
    let mut index = 0u32;
    loop {
        // SAFETY: `adapter` es un puntero COM válido; `EnumOutputs` devuelve
        // `DXGI_ERROR_NOT_FOUND` cuando no quedan más salidas.
        let output = match unsafe { adapter.EnumOutputs(index) } {
            Ok(out) => out,
            Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(err) => return Err(format!("IDXGIAdapter::EnumOutputs({index}) failed: {err}")),
        };
        // SAFETY: `output` es un `IDXGIOutput` válido; `GetDesc` devuelve una estructura POD.
        let desc = unsafe {
            output
                .GetDesc()
                .map_err(|e| format!("IDXGIOutput::GetDesc({index}) failed: {e}"))?
        };
        let end = desc
            .DeviceName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(desc.DeviceName.len());
        let name = String::from_utf16_lossy(&desc.DeviceName[..end]);
        let rect = desc.DesktopCoordinates;
        let width = (rect.right - rect.left).max(0) as u32;
        let height = (rect.bottom - rect.top).max(0) as u32;
        let attached_to_desktop = desc.AttachedToDesktop.as_bool();
        let primary = attached_to_desktop && rect.left == 0 && rect.top == 0;

        displays.push(DisplayInfo {
            index,
            name,
            x: rect.left,
            y: rect.top,
            width,
            height,
            attached_to_desktop,
            primary,
        });
        index += 1;
    }

    Ok(displays)
}

/// Enumera los endpoints de audio WASAPI activos para `flow` (salida o entrada).
pub fn enumerate_audio_devices(flow: AudioFlow) -> Result<Vec<AudioDeviceInfo>, String> {
    let _com = ComGuard::init_multithreaded();

    // SAFETY: Instancia el enumerador de dispositivos multimedia de Windows tras inicializar COM.
    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| format!("CoCreateInstance(MMDeviceEnumerator) failed: {e}"))?
    };

    let data_flow = match flow {
        AudioFlow::Output => eRender,
        AudioFlow::Input => eCapture,
    };

    // SAFETY: Consulta el endpoint por defecto (puede fallar si no hay dispositivos de ese tipo).
    let default_id = unsafe { enumerator.GetDefaultAudioEndpoint(data_flow, eConsole) }
        .ok()
        .and_then(|dev| device_id(&dev).ok());

    // SAFETY: Enumera todos los endpoints activos para `data_flow`.
    let collection = unsafe {
        enumerator
            .EnumAudioEndpoints(data_flow, DEVICE_STATE_ACTIVE)
            .map_err(|e| format!("EnumAudioEndpoints failed: {e}"))?
    };
    // SAFETY: `collection` es un `IMMDeviceCollection` válido.
    let count = unsafe {
        collection
            .GetCount()
            .map_err(|e| format!("IMMDeviceCollection::GetCount failed: {e}"))?
    };

    let mut devices = Vec::with_capacity(count as usize);
    for i in 0..count {
        // SAFETY: `i < count`, por lo que `Item(i)` accede dentro de rango.
        let device = unsafe {
            collection
                .Item(i)
                .map_err(|e| format!("IMMDeviceCollection::Item({i}) failed: {e}"))?
        };
        let id = device_id(&device)?;
        let name = device_friendly_name(&device).unwrap_or_else(|| id.clone());
        let is_default = default_id.as_deref() == Some(id.as_str());
        devices.push(AudioDeviceInfo { id, name, flow, is_default });
    }

    Ok(devices)
}

fn device_id(device: &IMMDevice) -> Result<String, String> {
    // SAFETY: `device` es un `IMMDevice` válido; `GetId` devuelve un buffer UTF-16 asignado con CoTaskMem.
    let raw: PWSTR = unsafe {
        device
            .GetId()
            .map_err(|e| format!("IMMDevice::GetId failed: {e}"))?
    };
    // SAFETY: `raw` es una cadena UTF-16 terminada en nulo devuelta por `GetId`.
    let parsed = unsafe { raw.to_string() }.map_err(|e| format!("Invalid UTF-16 device id: {e}"));
    // SAFETY: Liberamos la memoria asignada por `IMMDevice::GetId` con `CoTaskMemFree`.
    unsafe {
        CoTaskMemFree(Some(raw.0 as *const std::ffi::c_void));
    }
    parsed
}

fn device_friendly_name(device: &IMMDevice) -> Option<String> {
    // SAFETY: `device` es un `IMMDevice` válido; abrimos su `IPropertyStore` en modo sólo lectura.
    let store = unsafe { device.OpenPropertyStore(STGM_READ) }.ok()?;
    // SAFETY: `store` es un `IPropertyStore` válido y `PKEY_DEVICE_FRIENDLY_NAME` es una clave estándar.
    let prop = unsafe { store.GetValue(&PKEY_DEVICE_FRIENDLY_NAME) }.ok()?;
    let name = prop.to_string();
    if name.is_empty() { None } else { Some(name) }
}

/// Devuelve los bytes libres disponibles para el usuario en el volumen que contiene `path`.
pub fn free_space_bytes(path: &Path) -> Option<u64> {
    if path.as_os_str().is_empty() {
        return None;
    }
    let target = if path.is_file() { path.parent().unwrap_or(path) } else { path };
    let wide: Vec<u16> = target
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    if wide[..wide.len() - 1].contains(&0) {
        return None;
    }
    let mut free_available: u64 = 0;
    // SAFETY: `wide` es una cadena UTF-16 terminada en nulo válida durante la llamada;
    // `free_available` es un puntero válido de salida y los otros dos parámetros son opcionales.
    let res = unsafe {
        GetDiskFreeSpaceExW(
            PCWSTR(wide.as_ptr()),
            Some(&mut free_available),
            None,
            None,
        )
    };
    res.ok().map(|()| free_available)
}

/// Enumera las cámaras web / dispositivos de captura de vídeo conectados mediante Media Foundation
/// (`MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID`). Devuelve una lista vacía si no hay cámaras.
pub fn enumerate_cameras() -> Result<Vec<CameraDeviceInfo>, String> {
    let _session = MfSession::start()?;

    let mut attrs: Option<IMFAttributes> = None;
    // SAFETY: `MFCreateAttributes` escribe un `IMFAttributes` válido con capacidad inicial 1.
    unsafe {
        MFCreateAttributes(&mut attrs, 1)
            .map_err(|e| format!("MFCreateAttributes(cameras) failed: {e}"))?;
    }
    let attrs = attrs.ok_or_else(|| "MFCreateAttributes(cameras) returned null".to_string())?;

    // SAFETY: `attrs` es un `IMFAttributes` válido; configura el filtro de dispositivos de captura de vídeo.
    unsafe {
        attrs
            .SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            )
            .map_err(|e| format!("SetGUID(VIDCAP) failed: {e}"))?;
    }

    let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count: u32 = 0;
    // SAFETY: `MFEnumDeviceSources` asigna un array COM de `count` elementos `IMFActivate` en
    // `activates_ptr`, que liberamos con `CoTaskMemFree` tras leerlo.
    unsafe {
        MFEnumDeviceSources(&attrs, &mut activates_ptr, &mut count)
            .map_err(|e| format!("MFEnumDeviceSources(VIDCAP) failed: {e}"))?;
    }

    let mut cameras = Vec::with_capacity(count as usize);
    if !activates_ptr.is_null() {
        // SAFETY: `activates_ptr` apunta a `count` slots válidos asignados por `MFEnumDeviceSources`.
        let slice = unsafe { std::slice::from_raw_parts_mut(activates_ptr, count as usize) };
        for (idx, slot) in slice.iter_mut().enumerate() {
            if let Some(activate) = slot.take() {
                let name = mf_activate_string(&activate, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
                    .unwrap_or_else(|| format!("Camera {}", idx + 1));
                let id = mf_activate_string(
                    &activate,
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                )
                .unwrap_or_else(|| name.clone());
                cameras.push(CameraDeviceInfo { id, name });
            }
        }
        // SAFETY: `activates_ptr` fue asignado por `MFEnumDeviceSources` con el asignador COM.
        unsafe {
            CoTaskMemFree(Some(activates_ptr as *const c_void));
        }
    }

    Ok(cameras)
}

fn mf_activate_string(activate: &IMFActivate, key: &GUID) -> Option<String> {
    let mut raw = PWSTR::null();
    let mut len: u32 = 0;
    // SAFETY: `GetAllocatedString` devuelve una cadena UTF-16 asignada con `CoTaskMemAlloc`.
    let res = unsafe { activate.GetAllocatedString(key, &mut raw, &mut len) };
    match res {
        Ok(()) if !raw.is_null() => {
            // SAFETY: `raw` apunta a `len` code units UTF-16 válidos.
            let s = unsafe {
                String::from_utf16_lossy(std::slice::from_raw_parts(raw.0, len as usize))
            };
            // SAFETY: Liberamos la memoria asignada por `GetAllocatedString`.
            unsafe {
                CoTaskMemFree(Some(raw.0 as *const c_void));
            }
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Err(e) if e.code() == MF_E_ATTRIBUTENOTFOUND => None,
        _ => None,
    }
}

struct WindowEnumContext {
    self_pid: u32,
    windows: Vec<WindowInfo>,
}

const IGNORED_WINDOW_TITLES: &[&str] = &[
    "Program Manager",
    "Windows Input Experience",
    "Microsoft Text Input Application",
    "Settings",
];

fn is_ignored_system_title(title: &str) -> bool {
    IGNORED_WINDOW_TITLES
        .iter()
        .any(|ignored| title.eq_ignore_ascii_case(ignored))
}

unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    if lparam.0 == 0 {
        return TRUE;
    }
    // SAFETY: `lparam` es un puntero válido a `WindowEnumContext` creado en `enumerate_windows`
    // y vivo durante toda la llamada síncrona a `EnumWindows`.
    let ctx = unsafe { &mut *(lparam.0 as *mut WindowEnumContext) };

    // SAFETY: `hwnd` es entregado por `EnumWindows`; consulta visibilidad y estado minimizado.
    let visible = unsafe { IsWindowVisible(hwnd).as_bool() };
    if !visible {
        return TRUE;
    }
    // SAFETY: `hwnd` es válido; filtramos ventanas minimizadas.
    if unsafe { IsIconic(hwnd).as_bool() } {
        return TRUE;
    }

    // Excluimos las ventanas pertenecientes al propio proceso de VantaLive.
    let mut pid: u32 = 0;
    // SAFETY: `hwnd` es válido y `pid` es una variable local escribible.
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == ctx.self_pid {
        return TRUE;
    }

    // Excluimos ventanas auxiliares / tool windows invisibles al usuario.
    // SAFETY: `hwnd` es válido; `GetWindowLongW` lee los estilos extendidos de la ventana.
    let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
    if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
        return TRUE;
    }

    // Excluimos ventanas UWP/sistema ocultas por DWM (`DWMWA_CLOAKED != 0`).
    let mut cloaked: u32 = 0;
    // SAFETY: `cloaked` es un `u32` (4 bytes) válido para `DWMWA_CLOAKED`.
    let dwm_res = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast::<c_void>(),
            std::mem::size_of::<u32>() as u32,
        )
    };
    if dwm_res.is_ok() && cloaked != 0 {
        return TRUE;
    }

    // SAFETY: `hwnd` es válido; consulta longitud del título.
    let title_len = unsafe { GetWindowTextLengthW(hwnd) };
    if title_len <= 0 {
        return TRUE;
    }
    let mut buf = vec![0u16; (title_len as usize) + 1];
    // SAFETY: `buf` tiene espacio para `title_len + 1` code units UTF-16.
    let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if copied <= 0 {
        return TRUE;
    }
    let title = String::from_utf16_lossy(&buf[..copied as usize])
        .trim()
        .to_string();
    if title.is_empty() || is_ignored_system_title(&title) {
        return TRUE;
    }

    let mut rect = RECT::default();
    // Usar los bordes visibles reales de DWM (`DWMWA_EXTENDED_FRAME_BOUNDS`) para descontar
    // los ~16 px invisibles de borde de redimensionado de Windows 11, con fallback a `GetWindowRect`.
    // SAFETY: `rect` es una estructura POD escribible del tamaño exacto de `RECT`.
    let dwm_bounds_res = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut rect as *mut RECT).cast::<c_void>(),
            std::mem::size_of::<RECT>() as u32,
        )
    };
    if dwm_bounds_res.is_err() {
        // SAFETY: `rect` es una estructura POD escribible.
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
            return TRUE;
        }
    }
    let width = (rect.right - rect.left).max(0) as u32;
    let height = (rect.bottom - rect.top).max(0) as u32;
    if width < 32 || height < 32 {
        return TRUE;
    }

    ctx.windows.push(WindowInfo {
        hwnd_id: (hwnd.0 as isize) as u64,
        title,
        width,
        height,
    });
    TRUE
}

/// Enumera las ventanas de nivel superior visibles y con título real en Windows,
/// excluyendo la propia ventana de VantaLive, ventanas minimizadas, tool windows y
/// ventanas UWP ocultas (`DWMWA_CLOAKED`).
pub fn enumerate_windows() -> Result<Vec<WindowInfo>, String> {
    // SAFETY: `GetCurrentProcessId` no tiene precondiciones.
    let self_pid = unsafe { GetCurrentProcessId() };
    let mut ctx = WindowEnumContext {
        self_pid,
        windows: Vec::new(),
    };
    let lparam = LPARAM((&mut ctx as *mut WindowEnumContext) as isize);
    // SAFETY: `enum_windows_proc` es un callback Win32 válido y `ctx` permanece vivo
    // durante toda la ejecución síncrona de `EnumWindows`.
    unsafe {
        EnumWindows(Some(enum_windows_proc), lparam)
            .map_err(|e| format!("EnumWindows failed: {e}"))?;
    }
    ctx.windows.sort_by_key(|a| a.title.to_lowercase());
    Ok(ctx.windows)
}

/// Normaliza un título de ventana o nombre de proceso a una etiqueta corta y segura para
/// nombres de archivo en Windows (por ejemplo, `"FortniteClient-Win64-Shipping"` → `"Fortnite"`,
/// `"VALORANT  "` → `"VALORANT"`, `"YouTube - Google Chrome"` → `"Google Chrome"`).
pub fn normalize_app_label_for_filename(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || is_ignored_system_title(trimmed) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let known: &[(&str, &str)] = &[
        ("fortnite", "Fortnite"),
        ("valorant", "VALORANT"),
        ("league of legends", "League of Legends"),
        ("counter-strike 2", "CS2"),
        ("minecraft", "Minecraft"),
        ("overwatch", "Overwatch"),
        ("apex legends", "Apex Legends"),
        ("grand theft auto v", "GTA V"),
        ("gta v", "GTA V"),
        ("call of duty", "Call of Duty"),
        ("rocket league", "Rocket League"),
        ("roblox", "Roblox"),
        ("elden ring", "Elden Ring"),
        ("dota 2", "Dota 2"),
        ("marvel rivals", "Marvel Rivals"),
        ("osu!", "osu"),
    ];
    for &(needle, canonical) in known {
        if lower.contains(needle) {
            return Some(canonical.to_string());
        }
    }

    // Si es un título compuesto de navegador/editor ("Algo - Visual Studio Code"), toma la
    // última parte corta cuando identifica la aplicación, o la primera si es más representativa.
    let candidate = if let Some((_, app_suffix)) = trimmed.rsplit_once(" - ") {
        let s = app_suffix.trim();
        if !s.is_empty() && s.len() <= 28 {
            s
        } else {
            trimmed
        }
    } else if let Some((_, app_suffix)) = trimmed.rsplit_once(" — ") {
        let s = app_suffix.trim();
        if !s.is_empty() && s.len() <= 28 {
            s
        } else {
            trimmed
        }
    } else {
        trimmed
    };

    // Elimina caracteres ilegales de nombres de archivo en Windows y colapsa espacios.
    let mut clean = String::with_capacity(candidate.len().min(32));
    let mut prev_space = false;
    for ch in candidate.chars() {
        let forbidden = matches!(
            ch,
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '\0'..='\x1f'
        );
        if forbidden || ch.is_whitespace() {
            if !prev_space && !clean.is_empty() {
                clean.push(' ');
                prev_space = true;
            }
        } else {
            clean.push(ch);
            prev_space = false;
        }
        if clean.chars().count() >= 28 {
            break;
        }
    }
    let clean = clean.trim_matches(|c: char| c.is_whitespace() || c == '.');
    if clean.is_empty() {
        None
    } else {
        Some(clean.to_string())
    }
}

/// Lee el título visible de un `HWND` ignorando el propio proceso de VantaLive.
fn window_title_if_foreign(hwnd: HWND, self_pid: u32) -> Option<String> {
    if hwnd.0.is_null() {
        return None;
    }
    // SAFETY: `hwnd` no es nulo; consulta visibilidad y PID sin escribir en memoria ajena.
    let visible = unsafe { IsWindowVisible(hwnd).as_bool() };
    if !visible {
        return None;
    }
    let mut pid: u32 = 0;
    // SAFETY: `pid` es un `u32` válido en la pila para `GetWindowThreadProcessId`.
    let _ = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 || pid == self_pid {
        return None;
    }
    // SAFETY: `hwnd` es válido; obtiene longitud del título.
    let title_len = unsafe { GetWindowTextLengthW(hwnd) };
    if title_len <= 0 {
        return None;
    }
    let mut buf = vec![0u16; (title_len as usize) + 1];
    // SAFETY: `buf` tiene capacidad para `title_len + 1` unidades UTF-16.
    let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if copied <= 0 {
        return None;
    }
    let title = String::from_utf16_lossy(&buf[..copied as usize]);
    normalize_app_label_for_filename(&title)
}

/// Detecta de forma ligera (1 sola consulta Win32 al iniciar grabación o guardar clip)
/// el juego o aplicación activa en primer plano, saltando la propia ventana de VantaLive.
///
/// Devuelve `None` si el usuario está en el escritorio sin ninguna ventana activa relevante.
pub fn detect_active_app_label() -> Option<String> {
    // SAFETY: `GetCurrentProcessId` y `GetForegroundWindow` no tienen precondiciones.
    let (self_pid, fg) = unsafe { (GetCurrentProcessId(), GetForegroundWindow()) };
    if let Some(label) = window_title_if_foreign(fg, self_pid) {
        return Some(label);
    }

    // Si el foco está en VantaLive (p. ej. el usuario pulsó el botón Start recording),
    // `EnumWindows` devuelve las ventanas visibles en Z-order de arriba hacia abajo
    // excluyendo `self_pid`, minimizadas, tool windows y ventanas UWP ocultas.
    let mut ctx = WindowEnumContext {
        self_pid,
        windows: Vec::new(),
    };
    let lparam = LPARAM((&mut ctx as *mut WindowEnumContext) as isize);
    // SAFETY: `enum_windows_proc` es un callback Win32 válido y `ctx` vive durante toda la llamada.
    let _ = unsafe { EnumWindows(Some(enum_windows_proc), lparam) };
    ctx.windows
        .iter()
        .find_map(|w| normalize_app_label_for_filename(&w.title))
}

/// Bandera Win32 `PW_RENDERFULLCONTENT` (Windows 8.1+): captura contenido DWM/DirectComposition
/// (navegadores Chromium, apps Electron, GPUI, etc.) además de GDI clásico.
const PW_RENDERFULLCONTENT: u32 = 0x0000_0002;
const MAX_CAPTURE_DIM: u32 = 16_384;

struct ScreenDcGuard(HDC);

impl Drop for ScreenDcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` fue obtenido con `GetDC(None)` y se libera una sola vez.
            unsafe {
                let _ = ReleaseDC(None, self.0);
            }
        }
    }
}

struct MemDcGuard(HDC);

impl Drop for MemDcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` fue creado con `CreateCompatibleDC` y no tiene objetos seleccionados activos.
            unsafe {
                let _ = DeleteDC(self.0);
            }
        }
    }
}

struct DibSectionGuard {
    dc: HDC,
    bitmap: HBITMAP,
    prev: HGDIOBJ,
    bits: *mut u8,
}

impl DibSectionGuard {
    fn new(dc: HDC, width: u32, height: u32) -> Result<Self, String> {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                // Altura negativa: DIB top-down en orden BGRA (coincide con GPUI RenderImage).
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut raw_bits: *mut c_void = std::ptr::null_mut();
        // SAFETY: `dc` es un `HDC` válido, `bmi` está completamente inicializado y `raw_bits`
        // recibe el puntero al búfer de píxeles asignado por GDI si la llamada tiene éxito.
        let bitmap = unsafe {
            CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut raw_bits, None, 0)
                .map_err(|e| format!("CreateDIBSection({width}x{height}) failed: {e}"))?
        };
        if bitmap.is_invalid() || raw_bits.is_null() {
            if !bitmap.is_invalid() {
                // SAFETY: Libera el bitmap recién creado si `raw_bits` fuera nulo.
                unsafe {
                    let _ = DeleteObject(HGDIOBJ(bitmap.0));
                }
            }
            return Err(format!("CreateDIBSection({width}x{height}) returned null buffer"));
        }
        // SAFETY: `dc` y `bitmap` son handles GDI válidos; guardamos el objeto previo para restaurarlo en `Drop`.
        let prev = unsafe { SelectObject(dc, HGDIOBJ(bitmap.0)) };
        if prev.is_invalid() {
            // SAFETY: Si `SelectObject` falla, liberamos `bitmap` de inmediato.
            unsafe {
                let _ = DeleteObject(HGDIOBJ(bitmap.0));
            }
            return Err("SelectObject(DIBSection) failed".into());
        }
        Ok(Self {
            dc,
            bitmap,
            prev,
            bits: raw_bits.cast::<u8>(),
        })
    }
}

impl Drop for DibSectionGuard {
    fn drop(&mut self) {
        // SAFETY: Restaura el objeto GDI previo en `self.dc` antes de destruir `self.bitmap`.
        unsafe {
            let _ = SelectObject(self.dc, self.prev);
            let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
        }
    }
}

/// Toma **1 solo snapshot BGRA** de la ventana identificada por `hwnd_id` usando
/// `PrintWindow(hwnd, hdc, PW_RENDERFULLCONTENT)` (sin abrir streams continuos),
/// escalado preservando relación de aspecto dentro de `(max_w, max_h)`.
///
/// Devuelve un error descriptivo (fallback limpio) si la ventana está minimizada,
/// cerrada, oculta o protegida por el sistema.
pub fn capture_window_thumbnail(
    hwnd_id: u64,
    max_w: u32,
    max_h: u32,
) -> Result<(u32, u32, Vec<u8>), String> {
    if hwnd_id == 0 {
        return Err("Invalid window handle (0)".into());
    }
    if max_w == 0 || max_h == 0 {
        return Err("Thumbnail max dimensions must be greater than zero".into());
    }

    let hwnd = HWND(hwnd_id as isize as *mut c_void);

    // SAFETY: `IsWindow` comprueba de forma segura si el handle sigue existiendo.
    if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        return Err("Window no longer exists".into());
    }
    // SAFETY: `hwnd` fue validado con `IsWindow`; rechazamos ventanas minimizadas.
    if unsafe { IsIconic(hwnd).as_bool() } {
        return Err("Window is minimized".into());
    }
    // SAFETY: `hwnd` fue validado con `IsWindow`; rechazamos ventanas no visibles.
    if !unsafe { IsWindowVisible(hwnd).as_bool() } {
        return Err("Window is not visible".into());
    }

    let mut rect = RECT::default();
    // SAFETY: `hwnd` es válido y `rect` es una estructura POD escribible.
    unsafe {
        GetWindowRect(hwnd, &mut rect)
            .map_err(|e| format!("GetWindowRect failed: {e}"))?;
    }
    let src_w = (rect.right - rect.left).max(0) as u32;
    let src_h = (rect.bottom - rect.top).max(0) as u32;
    if src_w < 2 || src_h < 2 || src_w > MAX_CAPTURE_DIM || src_h > MAX_CAPTURE_DIM {
        return Err(format!("Window has unsupported dimensions ({src_w}x{src_h})"));
    }

    let scale = (max_w as f64 / src_w as f64)
        .min(max_h as f64 / src_h as f64)
        .min(1.0);
    let dst_w = ((src_w as f64 * scale).round() as u32).clamp(1, max_w);
    let dst_h = ((src_h as f64 * scale).round() as u32).clamp(1, max_h);

    // SAFETY: `GetDC(None)` devuelve el contexto de dispositivo de pantalla; se libera en `ScreenDcGuard`.
    let screen_dc = ScreenDcGuard(unsafe { GetDC(None) });
    if screen_dc.0.is_invalid() {
        return Err("GetDC(None) failed".into());
    }

    // SAFETY: `screen_dc.0` es válido; `CreateCompatibleDC` crea un DC en memoria que se libera en `MemDcGuard`.
    let src_dc = MemDcGuard(unsafe { CreateCompatibleDC(Some(screen_dc.0)) });
    if src_dc.0.is_invalid() {
        return Err("CreateCompatibleDC(src) failed".into());
    }
    let src_dib = DibSectionGuard::new(src_dc.0, src_w, src_h)?;

    // SAFETY: `hwnd` y `src_dc.0` (con `src_dib` seleccionado) son válidos.
    let printed = unsafe {
        PrintWindow(hwnd, src_dc.0, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool()
            || PrintWindow(hwnd, src_dc.0, PRINT_WINDOW_FLAGS(0)).as_bool()
    };
    if !printed {
        return Err("PrintWindow failed (window may be minimized or protected)".into());
    }

    let byte_len = (dst_w as usize)
        .checked_mul(dst_h as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "Thumbnail byte size overflow".to_string())?;

    let mut bytes = if dst_w == src_w && dst_h == src_h {
        // SAFETY: `GdiFlush` garantiza que las escrituras GDI en `src_dib.bits` finalizaron.
        unsafe {
            let _ = GdiFlush();
        }
        // SAFETY: `src_dib.bits` apunta a `src_w * src_h * 4 == byte_len` bytes válidos mientras `src_dib` viva.
        let slice = unsafe { std::slice::from_raw_parts(src_dib.bits, byte_len) };
        slice.to_vec()
    } else {
        // SAFETY: `screen_dc.0` es válido; crea el DC destino para el reescalado HALFTONE.
        let dst_dc = MemDcGuard(unsafe { CreateCompatibleDC(Some(screen_dc.0)) });
        if dst_dc.0.is_invalid() {
            return Err("CreateCompatibleDC(dst) failed".into());
        }
        let dst_dib = DibSectionGuard::new(dst_dc.0, dst_w, dst_h)?;

        // SAFETY: Configura modo HALFTONE y origen de brocha en `dst_dc` antes de `StretchBlt`.
        unsafe {
            let _ = SetStretchBltMode(dst_dc.0, HALFTONE);
            let _ = SetBrushOrgEx(dst_dc.0, 0, 0, None);
        }
        // SAFETY: Ambos DCs tienen DIBs válidos del tamaño indicado; `StretchBlt` escala de src a dst.
        let blt_ok = unsafe {
            StretchBlt(
                dst_dc.0,
                0,
                0,
                dst_w as i32,
                dst_h as i32,
                Some(src_dc.0),
                0,
                0,
                src_w as i32,
                src_h as i32,
                SRCCOPY,
            )
            .as_bool()
        };
        if !blt_ok {
            return Err("StretchBlt failed while scaling window thumbnail".into());
        }
        // SAFETY: `GdiFlush` garantiza que `StretchBlt` escribió todos los píxeles en `dst_dib.bits`.
        unsafe {
            let _ = GdiFlush();
        }
        // SAFETY: `dst_dib.bits` apunta a `dst_w * dst_h * 4 == byte_len` bytes válidos mientras `dst_dib` viva.
        let slice = unsafe { std::slice::from_raw_parts(dst_dib.bits, byte_len) };
        slice.to_vec()
    };

    // Si todos los bytes son 0, la ventana está protegida (DRM/WDA_EXCLUDEFROMCAPTURE) o sin contenido.
    if bytes.iter().all(|&b| b == 0) {
        return Err("Window content is protected or empty".into());
    }

    // GDI suele dejar el canal alfa en 0; fijamos opacidad completa (BGRA con A=255) para GPUI.
    for px in bytes.as_chunks_mut::<4>().0 {
        px[3] = 0xFF;
    }

    Ok((dst_w, dst_h, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumerate_displays_returns_at_least_one_monitor() {
        let gpu = GpuDevice::new().expect("D3D11 hardware GPU should initialize");
        let displays = enumerate_displays(&gpu).expect("DXGI output enumeration should succeed");
        assert!(!displays.is_empty(), "Expected at least one DXGI display output");
        for d in &displays {
            assert!(!d.name.is_empty(), "Display device name should not be empty");
            if d.attached_to_desktop {
                assert!(d.width > 0 && d.height > 0, "Attached display should have positive size");
            }
        }
    }

    #[test]
    fn enumerate_audio_devices_succeeds_for_outputs_and_inputs() {
        let outputs = enumerate_audio_devices(AudioFlow::Output)
            .expect("WASAPI output enumeration should succeed");
        let inputs = enumerate_audio_devices(AudioFlow::Input)
            .expect("WASAPI input enumeration should succeed");
        for dev in outputs.iter().chain(inputs.iter()) {
            assert!(!dev.id.is_empty(), "Audio device id should not be empty");
            assert!(!dev.name.is_empty(), "Audio device name should not be empty");
        }
        assert!(
            outputs.iter().all(|d| d.flow == AudioFlow::Output),
            "All output devices must have AudioFlow::Output"
        );
        assert!(
            inputs.iter().all(|d| d.flow == AudioFlow::Input),
            "All input devices must have AudioFlow::Input"
        );
    }

    #[test]
    fn free_space_bytes_works_for_valid_and_invalid_paths() {
        let temp = std::env::temp_dir();
        let bytes = free_space_bytes(&temp).expect("temp_dir should report free disk space");
        assert!(bytes > 0, "Expected non-zero free disk space on temp volume");

        let nonexistent = temp.join("midulive_nonexistent_dir_8a9f2b1c");
        assert!(
            free_space_bytes(&nonexistent).is_none(),
            "Non-existent directory should return None"
        );
        assert!(
            free_space_bytes(Path::new("")).is_none(),
            "Empty path should return None"
        );
    }

    #[test]
    fn enumerate_cameras_succeeds_without_panicking() {
        let cameras = enumerate_cameras().expect("MF camera enumeration should succeed");
        for cam in &cameras {
            assert!(!cam.id.is_empty(), "Camera id should not be empty");
            assert!(!cam.name.is_empty(), "Camera name should not be empty");
        }
    }

    #[test]
    fn enumerate_windows_succeeds_and_excludes_empty_titles() {
        let windows = enumerate_windows().expect("Win32 EnumWindows should succeed");
        for w in &windows {
            assert_ne!(w.hwnd_id, 0, "Window HWND id should be non-zero");
            assert!(!w.title.trim().is_empty(), "Window title should not be empty");
            assert!(w.width >= 32 && w.height >= 32, "Window dimensions should be >= 32x32");
        }
    }

    #[test]
    fn capture_window_thumbnail_rejects_invalid_inputs_cleanly() {
        assert!(capture_window_thumbnail(0, 460, 260).is_err());
        assert!(capture_window_thumbnail(1, 0, 260).is_err());
        assert!(capture_window_thumbnail(1, 460, 0).is_err());
        assert!(capture_window_thumbnail(0xDEAD_BEEF_u64, 460, 260).is_err());
    }

    #[test]
    fn normalize_app_label_handles_games_browsers_and_illegal_chars() {
        assert_eq!(
            normalize_app_label_for_filename("FortniteClient-Win64-Shipping"),
            Some("Fortnite".to_string())
        );
        assert_eq!(
            normalize_app_label_for_filename("  VALORANT  "),
            Some("VALORANT".to_string())
        );
        assert_eq!(
            normalize_app_label_for_filename("YouTube - Google Chrome"),
            Some("Google Chrome".to_string())
        );
        assert_eq!(
            normalize_app_label_for_filename("Game: Boss/Fight?*<>|"),
            Some("Game Boss Fight".to_string())
        );
        assert_eq!(normalize_app_label_for_filename("Program Manager"), None);
        assert_eq!(normalize_app_label_for_filename("   "), None);
    }

    #[test]
    fn detect_active_app_label_runs_without_panicking() {
        if let Some(label) = detect_active_app_label() {
            assert!(!label.is_empty());
            assert!(label.chars().count() <= 28);
            assert!(!label.chars().any(|c| matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')));
        }
    }
}
