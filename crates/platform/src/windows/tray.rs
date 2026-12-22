// SPDX-License-Identifier: GPL-3.0-only
//! Icono nativo en la bandeja del sistema de Windows (System Tray) usando
//! `Shell_NotifyIconW`, menú contextual Win32 (`CreatePopupMenu` / `TrackPopupMenu`)
//! y control de visibilidad de la ventana principal de Val-Live.
//!
//! Todo FFI `unsafe` vive encapsulado aquí con comentarios `// SAFETY:`.

use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject, HBITMAP, HDC, HGDIOBJ,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateMutexW, GetCurrentProcessId};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, EnumWindows, GW_OWNER,
    GWLP_USERDATA, GetCursorPos, GetMessageW, GetWindow, GetWindowLongPtrW,
    GetWindowThreadProcessId, HICON, ICON_BIG, ICON_SMALL, ICONINFO, IDI_APPLICATION, IsIconic,
    IsWindowVisible, LoadIconW, MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage,
    RegisterClassExW, SW_HIDE, SW_RESTORE, SW_SHOW, SetForegroundWindow,
    SetWindowLongPtrW, ShowWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RETURNCMD, TrackPopupMenu,
    TranslateMessage, WM_APP, WM_CLOSE, WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NCCREATE,
    WM_NCDESTROY, WM_RBUTTONUP, WM_SETICON, WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_OVERLAPPED,
};
use windows::core::{BOOL, PCWSTR, w};

const WM_TRAY_ICON: u32 = WM_APP + 42;
const WM_TRAY_UPDATE_STATUS: u32 = WM_APP + 43;
const TRAY_ICON_ID: u32 = 1;

const CMD_TOGGLE_VISIBLE: usize = 1001;
const CMD_TOGGLE_RECORD: usize = 1002;
const CMD_SAVE_REPLAY: usize = 1003;
const CMD_QUIT: usize = 1004;

/// Estado visual del icono en la bandeja del sistema (bolita de estado en la esquina).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TrayStatus {
    #[default]
    Idle,
    /// Grabando MP4 (bolita roja).
    Recording,
    /// Transmitiendo en directo (bolita cian).
    Streaming,
    /// Grabando y transmitiendo a la vez (bolita roja + bolita cian).
    LiveAndRecording,
    /// Solo Replay Buffer armado en RAM (bolita ámbar sutil).
    ReplayOnly,
}

/// Acciones emitidas por el icono de la bandeja del sistema.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayAction {
    ToggleVisible,
    ToggleRecording,
    SaveReplay,
    Quit,
}

/// Etiquetas localizadas del menú contextual de la bandeja del sistema.
#[derive(Clone, Debug)]
pub struct TrayLabels {
    pub toggle_visible: String,
    pub toggle_recording: String,
    pub save_replay: String,
    pub quit: String,
}

impl Default for TrayLabels {
    fn default() -> Self {
        Self {
            toggle_visible: "Show / Hide Val-Live".to_string(),
            toggle_recording: "Start / Stop recording".to_string(),
            save_replay: "Save clip (Replay)".to_string(),
            quit: "Quit Val-Live".to_string(),
        }
    }
}

struct TrayWindowState {
    tx: Sender<TrayAction>,
    labels: TrayLabels,
    base_icon_rgba: Option<(Vec<u8>, u32, u32)>,
    current_custom_icon: Option<HICON>,
    pending_status: std::sync::Arc<std::sync::Mutex<Option<(TrayStatus, String)>>>,
}

/// Gestor RAII del icono en la bandeja del sistema de Windows.
pub struct SystemTrayManager {
    tray_hwnd: AtomicIsize,
    pending_status: std::sync::Arc<std::sync::Mutex<Option<(TrayStatus, String)>>>,
    worker: Option<JoinHandle<()>>,
}

impl SystemTrayManager {
    /// Arranca el icono de bandeja en un hilo Win32 dedicado y devuelve el receptor de acciones.
    ///
    /// `icon_rgba` acepta un buffer RGBA8 (`width * height * 4`) para construir un `HICON` nítido;
    /// si es `None`, usa el ícono estándar de aplicación.
    pub fn start(
        tooltip: &str,
        icon_rgba: Option<(Vec<u8>, u32, u32)>,
        labels: TrayLabels,
    ) -> Result<(Self, Receiver<TrayAction>), String> {
        let (action_tx, action_rx) = mpsc::channel::<TrayAction>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<isize, String>>(1);
        let pending_status = std::sync::Arc::new(std::sync::Mutex::new(None));
        let pending_worker = std::sync::Arc::clone(&pending_status);
        let tooltip_owned = tooltip.to_string();

        let worker = std::thread::Builder::new()
            .name("val-live-tray".to_string())
            .spawn(move || {
                run_tray_thread(
                    tooltip_owned,
                    icon_rgba,
                    labels,
                    action_tx,
                    pending_worker,
                    ready_tx,
                );
            })
            .map_err(|e| format!("Failed to spawn val-live-tray thread: {e}"))?;

        let hwnd_raw = match ready_rx.recv() {
            Ok(Ok(raw)) => raw,
            Ok(Err(err)) => {
                let _ = worker.join();
                return Err(err);
            }
            Err(_) => {
                let _ = worker.join();
                return Err("Tray thread exited before initialization".to_string());
            }
        };

        Ok((
            Self {
                tray_hwnd: AtomicIsize::new(hwnd_raw),
                pending_status,
                worker: Some(worker),
            },
            action_rx,
        ))
    }

    /// Actualiza el icono de la bandeja con la bolita de estado (`Recording`/`Streaming`/`LiveAndRecording`/`ReplayOnly`)
    /// y el tooltip visible al pasar el cursor.
    pub fn set_status(&self, status: TrayStatus, tooltip: &str) {
        if let Ok(mut guard) = self.pending_status.lock() {
            *guard = Some((status, tooltip.to_string()));
        }
        let raw = self.tray_hwnd.load(Ordering::Acquire);
        if raw != 0 {
            let hwnd = HWND(raw as *mut c_void);
            // SAFETY: `PostMessageW` notifica al hilo del tray que aplique el nuevo estado.
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_TRAY_UPDATE_STATUS, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// Alterna la visibilidad de la ventana principal de Val-Live (ocultar a bandeja / restaurar).
    pub fn toggle_main_window(&self) -> bool {
        let own_tray = self.tray_hwnd.load(Ordering::Acquire);
        toggle_process_main_window(own_tray)
    }

    /// Muestra u oculta explícitamente la ventana principal de Val-Live.
    pub fn set_main_window_visible(&self, visible: bool) {
        let own_tray = self.tray_hwnd.load(Ordering::Acquire);
        set_process_main_window_visible(own_tray, visible);
    }
}

impl Drop for SystemTrayManager {
    fn drop(&mut self) {
        let raw = self.tray_hwnd.swap(0, Ordering::AcqRel);
        if raw != 0 {
            let hwnd = HWND(raw as *mut c_void);
            // SAFETY: `PostMessageW(WM_CLOSE)` despierta `GetMessageW` en el hilo de bandeja
            // para eliminar el icono (`NIM_DELETE`) y destruir la ventana limpiamente.
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn create_hicon_from_rgba(rgba: &[u8], width: u32, height: u32) -> Option<HICON> {
    let expected = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    if width == 0 || height == 0 || rgba.len() < expected {
        return None;
    }

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(height as i32), // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut bits_ptr: *mut c_void = std::ptr::null_mut();
    // SAFETY: `CreateDIBSection` asigna un bitmap ARGB32 de `width x height` y escribe
    // la dirección del buffer en `bits_ptr`.
    let color_bmp: HBITMAP = unsafe {
        CreateDIBSection(
            Some(HDC::default()),
            &bmi,
            DIB_RGB_COLORS,
            &mut bits_ptr,
            None,
            0,
        )
        .ok()?
    };
    if bits_ptr.is_null() {
        // SAFETY: `color_bmp` es un handle GDI válido recién creado.
        unsafe {
            let _ = DeleteObject(HGDIOBJ(color_bmp.0));
        }
        return None;
    }

    // SAFETY: `bits_ptr` apunta a `width * height * 4` bytes escribibles del DIB BGRA32.
    unsafe {
        let dst = std::slice::from_raw_parts_mut(bits_ptr.cast::<u8>(), expected);
        for (src_px, dst_px) in rgba[..expected]
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst.as_chunks_mut::<4>().0.iter_mut())
        {
            dst_px[0] = src_px[2]; // B
            dst_px[1] = src_px[1]; // G
            dst_px[2] = src_px[0]; // R
            dst_px[3] = src_px[3]; // A
        }
    }

    // SAFETY: `CreateBitmap` crea la máscara monocroma vacía requerida por `ICONINFO`.
    let mask_bmp = unsafe { CreateBitmap(width as i32, height as i32, 1, 1, None) };
    let icon_info = ICONINFO {
        fIcon: BOOL(1),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask_bmp,
        hbmColor: color_bmp,
    };
    // SAFETY: `CreateIconIndirect` duplica los bitmaps en un nuevo `HICON` propiedad del llamador.
    let icon = unsafe { CreateIconIndirect(&icon_info).ok() };
    // SAFETY: Liberamos ambos bitmaps temporales GDI.
    unsafe {
        let _ = DeleteObject(HGDIOBJ(color_bmp.0));
        if !mask_bmp.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(mask_bmp.0));
        }
    }
    icon
}

/// Dibuja un círculo anti-aliased con borde oscuro sobre un buffer RGBA8 para indicar estado en el tray.
fn paint_status_dot(
    rgba: &mut [u8],
    width: u32,
    height: u32,
    cx: f32,
    cy: f32,
    radius: f32,
    fill_rgb: [u8; 3],
) {
    let border_r = radius + 1.6;
    let w = width as usize;
    let h = height as usize;
    for y in 0..h {
        for x in 0..w {
            let dx = (x as f32 + 0.5) - cx;
            let dy = (y as f32 + 0.5) - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist <= border_r + 0.7 {
                let idx = (y * w + x) * 4;
                if dist <= radius {
                    rgba[idx] = fill_rgb[0];
                    rgba[idx + 1] = fill_rgb[1];
                    rgba[idx + 2] = fill_rgb[2];
                    rgba[idx + 3] = 255;
                } else if dist <= border_r {
                    // Anillo oscuro (#0D0F14) para alto contraste sobre el ícono Val-Live.
                    rgba[idx] = 13;
                    rgba[idx + 1] = 15;
                    rgba[idx + 2] = 20;
                    rgba[idx + 3] = 255;
                }
            }
        }
    }
}

fn build_status_icon_rgba(
    base: &(Vec<u8>, u32, u32),
    status: TrayStatus,
) -> (Vec<u8>, u32, u32) {
    let (ref src, w, h) = *base;
    let mut px = src.clone();
    let wf = w as f32;
    let hf = h as f32;
    let r = (wf.min(hf) * 0.21).max(3.2);
    let br_x = wf - r - 1.5;
    let br_y = hf - r - 1.5;
    let bl_x = r + 1.5;

    match status {
        TrayStatus::Idle => {}
        TrayStatus::Recording => {
            paint_status_dot(&mut px, w, h, br_x, br_y, r, [239, 68, 68]); // Rojo REC
        }
        TrayStatus::Streaming => {
            paint_status_dot(&mut px, w, h, br_x, br_y, r, [34, 211, 238]); // Cian LIVE
        }
        TrayStatus::LiveAndRecording => {
            paint_status_dot(&mut px, w, h, br_x, br_y, r, [239, 68, 68]); // Rojo REC (der)
            paint_status_dot(&mut px, w, h, bl_x, br_y, r, [34, 211, 238]); // Cian LIVE (izq)
        }
        TrayStatus::ReplayOnly => {
            paint_status_dot(&mut px, w, h, br_x, br_y, r * 0.85, [245, 158, 11]); // Ámbar Replay
        }
    }
    (px, w, h)
}

fn run_tray_thread(
    tooltip: String,
    icon_rgba: Option<(Vec<u8>, u32, u32)>,
    labels: TrayLabels,
    tx: Sender<TrayAction>,
    pending_status: std::sync::Arc<std::sync::Mutex<Option<(TrayStatus, String)>>>,
    ready_tx: mpsc::SyncSender<Result<isize, String>>,
) {
    // SAFETY: `GetModuleHandleW(None)` devuelve el `HMODULE` del ejecutable actual.
    let hinstance = match unsafe { GetModuleHandleW(None) } {
        Ok(h) => h,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("GetModuleHandleW failed: {e}")));
            return;
        }
    };

    let class_name = w!("ValLiveTrayWindowClass");
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(tray_wnd_proc),
        hInstance: hinstance.into(),
        lpszClassName: class_name,
        ..Default::default()
    };
    // SAFETY: Registro estándar de clase Win32 (puede existir si ya se registró antes).
    unsafe {
        let _ = RegisterClassExW(&wc);
    }

    let custom_icon = icon_rgba
        .as_ref()
        .and_then(|(px, w, h)| create_hicon_from_rgba(px, *w, *h));
    let hicon = match custom_icon {
        Some(ic) => ic,
        None => {
            // SAFETY: Carga del ícono de aplicación por defecto como fallback.
            unsafe { LoadIconW(None, IDI_APPLICATION).unwrap_or_default() }
        }
    };

    let state = Box::new(TrayWindowState {
        tx,
        labels,
        base_icon_rgba: icon_rgba,
        current_custom_icon: custom_icon,
        pending_status,
    });
    let state_ptr = Box::into_raw(state);

    // SAFETY: Creamos una ventana oculta (no `WS_VISIBLE`, `WS_EX_TOOLWINDOW`) para recibir
    // mensajes de `Shell_NotifyIconW` y anclar `TrackPopupMenu`.
    let hwnd = match unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class_name,
            w!("Val-Live Tray"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance.into()),
            Some(state_ptr.cast::<c_void>()),
        )
    } {
        Ok(h) => h,
        Err(e) => {
            // SAFETY: `CreateWindowExW` falló, recuperamos el `Box` y liberamos `HICON` si aplica.
            unsafe {
                let boxed = Box::from_raw(state_ptr);
                if let Some(ic) = boxed.current_custom_icon {
                    let _ = DestroyIcon(ic);
                }
            }
            let _ = ready_tx.send(Err(format!("CreateWindowExW(tray) failed: {e}")));
            return;
        }
    };

    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAY_ICON,
        hIcon: hicon,
        ..Default::default()
    };
    let tip_wide: Vec<u16> = tooltip.encode_utf16().take(nid.szTip.len() - 1).collect();
    nid.szTip[..tip_wide.len()].copy_from_slice(&tip_wide);

    // SAFETY: `nid` apunta a `hwnd` y `hicon` válidos creados en este hilo.
    let added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) }.as_bool();
    if !added {
        // SAFETY: Limpieza si el Shell rechazó añadir el icono (`WM_NCDESTROY` liberará el `Box`).
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        let _ = ready_tx.send(Err("Shell_NotifyIconW(NIM_ADD) failed".to_string()));
        return;
    }

    // Aplica el ícono inicial de Val-Live también a la barra de tareas de la ventana principal.
    apply_taskbar_icon(hwnd.0 as isize, hicon);

    let _ = ready_tx.send(Ok(hwnd.0 as isize));

    let mut msg = MSG::default();
    // SAFETY: Bucle estándar de mensajes Win32 para este hilo dedicado.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            let cs = lparam.0 as *const windows::Win32::UI::WindowsAndMessaging::CREATESTRUCTW;
            // SAFETY: `lparam` es un `*const CREATESTRUCTW` válido durante `WM_NCCREATE`.
            let cs_ref = unsafe { cs.as_ref() };
            if let Some(cs_ref) = cs_ref {
                // SAFETY: Guardamos el puntero a `TrayWindowState` en `GWLP_USERDATA`.
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs_ref.lpCreateParams as isize);
                }
            }
            // SAFETY: Llamada estándar a `DefWindowProcW`.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_TRAY_ICON => {
            let ev = (lparam.0 as u32) & 0xFFFF;
            // SAFETY: Leemos el puntero a `TrayWindowState` almacenado en `GWLP_USERDATA`.
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const TrayWindowState;
            // SAFETY: `ptr` es nulo o apunta a un `TrayWindowState` vivo hasta `WM_NCDESTROY`.
            let state = unsafe { ptr.as_ref() };
            if let Some(state) = state {
                if ev == WM_LBUTTONDBLCLK || ev == WM_LBUTTONUP {
                    let _ = state.tx.send(TrayAction::ToggleVisible);
                } else if ev == WM_RBUTTONUP {
                    show_tray_context_menu(hwnd, state);
                }
            }
            LRESULT(0)
        }
        WM_TRAY_UPDATE_STATUS => {
            // SAFETY: Leemos el puntero mutable a `TrayWindowState` almacenado en `GWLP_USERDATA`.
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut TrayWindowState;
            // SAFETY: `ptr` es nulo o apunta a un `TrayWindowState` vivo hasta `WM_NCDESTROY`.
            if let Some(state) = unsafe { ptr.as_mut() }
                && let Ok(mut guard) = state.pending_status.lock()
                && let Some((status, tooltip)) = guard.take()
            {
                drop(guard);
                let new_icon = state.base_icon_rgba.as_ref().and_then(|base| {
                    let (px, w, h) = build_status_icon_rgba(base, status);
                    create_hicon_from_rgba(&px, w, h)
                });
                let mut nid = NOTIFYICONDATAW {
                    cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                    hWnd: hwnd,
                    uID: TRAY_ICON_ID,
                    uFlags: NIF_TIP,
                    ..Default::default()
                };
                if let Some(ic) = new_icon {
                    nid.uFlags |= NIF_ICON;
                    nid.hIcon = ic;
                }
                let tip_wide: Vec<u16> =
                    tooltip.encode_utf16().take(nid.szTip.len() - 1).collect();
                nid.szTip[..tip_wide.len()].copy_from_slice(&tip_wide);
                // SAFETY: `Shell_NotifyIconW(NIM_MODIFY)` actualiza icono y tooltip en la bandeja.
                unsafe {
                    let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
                }
                if let Some(ic) = new_icon {
                    // Actualiza también el ícono de la barra de tareas de Windows (`WM_SETICON`)
                    // ANTES de liberar el `HICON` anterior para que el shell nunca vea un handle liberado.
                    apply_taskbar_icon(hwnd.0 as isize, ic);
                    if let Some(old) = state.current_custom_icon.replace(ic) {
                        // SAFETY: Liberamos el `HICON` anterior ya reemplazado en bandeja y barra de tareas.
                        unsafe {
                            let _ = DestroyIcon(old);
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // SAFETY: Destruye la ventana del hilo de bandeja.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: Finaliza el bucle `GetMessageW` del hilo de bandeja.
            unsafe {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        WM_NCDESTROY => {
            // SAFETY: Recupera y limpia el puntero `TrayWindowState` almacenado en `GWLP_USERDATA`.
            let ptr = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) } as *mut TrayWindowState;
            if !ptr.is_null() {
                // SAFETY: `ptr` fue creado con `Box::into_raw` en `run_tray_thread` y se libera una sola vez.
                unsafe {
                    let boxed = Box::from_raw(ptr);
                    if let Some(ic) = boxed.current_custom_icon {
                        let _ = DestroyIcon(ic);
                    }
                }
            }
            // SAFETY: Llamada estándar a `DefWindowProcW`.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        _ => {
            // SAFETY: Mensajes no manejados delegados a `DefWindowProcW`.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

fn show_tray_context_menu(hwnd: HWND, state: &TrayWindowState) {
    // SAFETY: Crea menú contextual Win32 temporal y consulta posición del cursor.
    let Ok(menu) = (unsafe { CreatePopupMenu() }) else {
        return;
    };
    let lbl_vis = to_wide_null(&state.labels.toggle_visible);
    let lbl_rec = to_wide_null(&state.labels.toggle_recording);
    let lbl_rep = to_wide_null(&state.labels.save_replay);
    let lbl_quit = to_wide_null(&state.labels.quit);

    // SAFETY: `menu` es válido y todos los buffers UTF-16 terminan en NUL.
    unsafe {
        let _ = AppendMenuW(menu, MF_STRING, CMD_TOGGLE_VISIBLE, PCWSTR(lbl_vis.as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, CMD_TOGGLE_RECORD, PCWSTR(lbl_rec.as_ptr()));
        let _ = AppendMenuW(menu, MF_STRING, CMD_SAVE_REPLAY, PCWSTR(lbl_rep.as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, CMD_QUIT, PCWSTR(lbl_quit.as_ptr()));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD,
            pt.x,
            pt.y,
            Some(0),
            hwnd,
            None,
        )
        .0 as usize;
        let _ = DestroyMenu(menu);

        let action = match cmd {
            CMD_TOGGLE_VISIBLE => Some(TrayAction::ToggleVisible),
            CMD_TOGGLE_RECORD => Some(TrayAction::ToggleRecording),
            CMD_SAVE_REPLAY => Some(TrayAction::SaveReplay),
            CMD_QUIT => Some(TrayAction::Quit),
            _ => None,
        };
        if let Some(act) = action {
            let _ = state.tx.send(act);
        }
    }
}

struct MainWindowFindCtx {
    pid: u32,
    exclude_hwnd: isize,
    found: Option<HWND>,
}

unsafe extern "system" fn find_main_window_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` es un puntero válido a `MainWindowFindCtx` en el stack de `find_process_main_window`.
    let ctx = unsafe { &mut *(lparam.0 as *mut MainWindowFindCtx) };
    if hwnd.0 as isize == ctx.exclude_hwnd {
        return BOOL(1);
    }
    let mut win_pid = 0u32;
    // SAFETY: `GetWindowThreadProcessId` escribe el PID en `win_pid`.
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut win_pid));
    }
    if win_pid != ctx.pid {
        return BOOL(1);
    }
    // SAFETY: Solo consideramos ventanas de nivel superior sin propietario (`GW_OWNER == null`).
    let owner = unsafe { GetWindow(hwnd, GW_OWNER) };
    if owner.is_ok_and(|o| !o.0.is_null()) {
        return BOOL(1);
    }
    // Excluir tool windows ocultas (como WebView2 offscreen).
    let mut title_buf = [0u16; 64];
    // SAFETY: Lectura de longitud acotada del título.
    let len = unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetWindowTextW(hwnd, &mut title_buf)
    };
    if len <= 0 {
        return BOOL(1);
    }
    let title = String::from_utf16_lossy(&title_buf[..len as usize]);
    if title.contains("Val-Live") || title.contains("Midulive") {
        ctx.found = Some(hwnd);
        return BOOL(0);
    }
    BOOL(1)
}

fn apply_taskbar_icon(exclude_hwnd: isize, hicon: HICON) {
    let Some(main_hwnd) = find_process_main_window(exclude_hwnd) else {
        return;
    };
    let icon_lparam = LPARAM(hicon.0 as isize);
    // SAFETY: Usamos `PostMessageW` (no bloqueante) en lugar de `SendMessageW` para evitar
    // deadlock cruzado entre el hilo del tray y el hilo principal de GPUI; `hicon` permanece
    // vivo hasta el siguiente cambio de estado o el cierre de la aplicación.
    unsafe {
        let _ = PostMessageW(Some(main_hwnd), WM_SETICON, WPARAM(ICON_BIG as usize), icon_lparam);
        let _ = PostMessageW(Some(main_hwnd), WM_SETICON, WPARAM(ICON_SMALL as usize), icon_lparam);
    }
}

fn find_process_main_window(exclude_hwnd: isize) -> Option<HWND> {
    // SAFETY: `GetCurrentProcessId` devuelve el PID actual.
    let pid = unsafe { GetCurrentProcessId() };
    let mut ctx = MainWindowFindCtx {
        pid,
        exclude_hwnd,
        found: None,
    };
    // SAFETY: `EnumWindows` invoca `find_main_window_cb` síncronamente mientras `ctx` vive.
    unsafe {
        let _ = EnumWindows(Some(find_main_window_cb), LPARAM((&mut ctx as *mut MainWindowFindCtx) as isize));
    }
    ctx.found
}

fn set_process_main_window_visible(exclude_hwnd: isize, visible: bool) {
    let Some(hwnd) = find_process_main_window(exclude_hwnd) else {
        return;
    };
    // SAFETY: `hwnd` pertenece al proceso actual; mostramos/restauramos u ocultamos en bandeja.
    unsafe {
        if visible {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            } else {
                let _ = ShowWindow(hwnd, SW_SHOW);
            }
            let _ = SetForegroundWindow(hwnd);
        } else {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

fn toggle_process_main_window(exclude_hwnd: isize) -> bool {
    let Some(hwnd) = find_process_main_window(exclude_hwnd) else {
        return false;
    };
    // SAFETY: Consulta visibilidad/minimizado del HWND del propio proceso.
    let currently_visible =
        unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() };
    set_process_main_window_visible(exclude_hwnd, !currently_visible);
    !currently_visible
}

/// Guardia RAII de instancia única en Windows (`Local\ValLiveSingleInstanceMutex`).
///
/// Si ya existe otra instancia de Val-Live en ejecución, restaura y enfoca su ventana
/// (incluso si estaba oculta en la bandeja del sistema) y devuelve `None`.
pub struct SingleInstanceGuard {
    mutex: HANDLE,
}

impl SingleInstanceGuard {
    /// Intenta adquirir el mutex de instancia única. Devuelve `None` si ya hay otro Val-Live abierto.
    pub fn acquire_or_focus_existing() -> Option<Self> {
        // SAFETY: `CreateMutexW` crea o abre un mutex con nombre en la sesión local del usuario.
        let Ok(handle) = (unsafe { CreateMutexW(None, false, w!("Local\\ValLiveSingleInstanceMutex")) }) else {
            return None;
        };
        // SAFETY: `GetLastError` consulta inmediatamente si el mutex ya existía.
        let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        if already_exists {
            focus_existing_val_live_window();
            // SAFETY: Cerramos nuestra referencia duplicada al mutex antes de salir.
            unsafe {
                let _ = CloseHandle(handle);
            }
            return None;
        }
        Some(Self { mutex: handle })
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.mutex.is_invalid() {
            // SAFETY: Liberamos el handle de mutex propiedad de esta guardia.
            unsafe {
                let _ = CloseHandle(self.mutex);
            }
        }
    }
}

struct ExistingWindowFindCtx {
    own_pid: u32,
    found: Option<HWND>,
}

unsafe extern "system" fn find_existing_val_live_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` apunta a `ExistingWindowFindCtx` en el stack de `focus_existing_val_live_window`.
    let ctx = unsafe { &mut *(lparam.0 as *mut ExistingWindowFindCtx) };
    let mut win_pid = 0u32;
    // SAFETY: `GetWindowThreadProcessId` escribe el PID de `hwnd` en `win_pid`.
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut win_pid));
    }
    if win_pid == ctx.own_pid {
        return BOOL(1);
    }
    // SAFETY: Solo consideramos ventanas de nivel superior sin propietario.
    let owner = unsafe { GetWindow(hwnd, GW_OWNER) };
    if owner.is_ok_and(|o| !o.0.is_null()) {
        return BOOL(1);
    }
    let mut title_buf = [0u16; 64];
    // SAFETY: Lectura acotada del título de la ventana.
    let len = unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetWindowTextW(hwnd, &mut title_buf)
    };
    if len <= 0 {
        return BOOL(1);
    }
    let title = String::from_utf16_lossy(&title_buf[..len as usize]);
    if title.starts_with("Val-Live") {
        ctx.found = Some(hwnd);
        return BOOL(0);
    }
    BOOL(1)
}

fn focus_existing_val_live_window() {
    // SAFETY: Consulta el PID propio para ignorar ventanas del proceso actual.
    let own_pid = unsafe { GetCurrentProcessId() };
    let mut ctx = ExistingWindowFindCtx {
        own_pid,
        found: None,
    };
    // SAFETY: `EnumWindows` ejecuta el callback síncronamente mientras `ctx` vive.
    unsafe {
        let _ = EnumWindows(
            Some(find_existing_val_live_cb),
            LPARAM((&mut ctx as *mut ExistingWindowFindCtx) as isize),
        );
    }
    if let Some(hwnd) = ctx.found {
        // SAFETY: Restauramos y enfocamos la ventana existente de Val-Live (incluso desde bandeja).
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            } else {
                let _ = ShowWindow(hwnd, SW_SHOW);
            }
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_hicon_from_rgba_builds_valid_icon_and_rejects_empty() {
        assert!(create_hicon_from_rgba(&[], 0, 0).is_none());
        let rgba = [124u8, 108, 245, 255].repeat(16 * 16);
        let icon = create_hicon_from_rgba(&rgba, 16, 16).expect("valid 16x16 HICON");
        // SAFETY: Liberamos el HICON de prueba.
        unsafe {
            let _ = DestroyIcon(icon);
        }
    }
}
