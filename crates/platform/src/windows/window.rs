// SPDX-License-Identifier: GPL-3.0-only
//! Ventana nativa Win32 para Windows v1 con host de preview D3D11 zero-copy,
//! controles nativos con tema oscuro, DPI per-monitor v2, exclusión de captura
//! (`WDA_EXCLUDEFROMCAPTURE`) y diffing a 30 Hz sin interrumpir interacciones.

use super::devices::{AudioDeviceInfo, DisplayInfo};
use super::mixer::MixerPeaks;
use super::preview::{PreviewFrameSlot, PreviewRenderer};
use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};
use windows::Win32::Foundation::{
    COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, RPC_E_CHANGED_MODE, WPARAM,
};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BACKGROUND_MODE, BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
    CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePen, CreateSolidBrush,
    DEFAULT_CHARSET, DEFAULT_PITCH, DT_CENTER, DT_END_ELLIPSIS, DT_SINGLELINE, DT_VCENTER,
    DeleteDC, DeleteObject, DrawTextW, EndPaint, FF_DONTCARE, FW_BOLD, FW_NORMAL, FW_SEMIBOLD,
    FillRect, FrameRect, HBRUSH, HDC, HFONT, HGDIOBJ, HPEN, InvalidateRect, OUT_DEFAULT_PRECIS,
    PAINTSTRUCT, PS_SOLID, RoundRect, SRCCOPY, SelectObject, SetBkColor, SetBkMode, SetTextColor,
    TRANSPARENT,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, ICC_BAR_CLASSES, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX,
    InitCommonControlsEx, ODS_DISABLED, ODS_SELECTED, TBM_SETPOS, TBM_SETRANGE, TBM_SETTICFREQ,
    TRACKBAR_CLASSW,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::Shell::{
    FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, IShellItem,
    SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BS_OWNERDRAW, CB_ADDSTRING, CB_GETCURSEL, CB_RESETCONTENT, CB_SETCURSEL, CBN_SELCHANGE,
    CBS_DROPDOWNLIST, CBS_HASSTRINGS, CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT,
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EnumWindows, GW_OWNER,
    GWLP_USERDATA, GetClientRect, GetMessageW, GetWindow, GetWindowLongPtrW,
    GetWindowThreadProcessId, HMENU, IDC_ARROW, IDI_APPLICATION, IsIconic, IsWindowVisible,
    KillTimer,
    LoadCursorW, LoadIconW, MINMAXINFO, MSG, PostMessageW, PostQuitMessage, RegisterClassExW,
    SW_SHOW, SWP_NOACTIVATE, SWP_NOZORDER, SendMessageW, SetTimer, SetWindowDisplayAffinity,
    SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow, TranslateMessage,
    WDA_EXCLUDEFROMCAPTURE, WM_APP, WM_CLOSE, WM_CREATE, WM_CTLCOLORBTN, WM_CTLCOLORLISTBOX,
    WM_CTLCOLORSTATIC, WM_DESTROY, WM_DPICHANGED, WM_DRAWITEM, WM_ERASEBKGND, WM_GETMINMAXINFO,
    WM_HSCROLL, WM_NCCREATE, WM_NCDESTROY, WM_PAINT, WM_SIZE, WM_TIMER, WNDCLASSEXW, WS_CHILD,
    WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_OVERLAPPEDWINDOW, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
    WM_COMMAND,
};
use windows::core::{PCWSTR, w};

const WM_APP_SNAPSHOT: u32 = WM_APP + 1;
const TIMER_PREVIEW_ID: usize = 1;
const PREVIEW_TIMER_MS: u32 = 16;
const TBM_GETPOS: u32 = 1024; // WM_USER

// Control IDs
const ID_DISPLAY_COMBO: usize = 101;
const ID_SYS_COMBO: usize = 102;
const ID_SYS_MUTE_BTN: usize = 103;
const ID_SYS_GAIN_TRACK: usize = 104;
const ID_MIC_COMBO: usize = 105;
const ID_MIC_MUTE_BTN: usize = 106;
const ID_MIC_GAIN_TRACK: usize = 107;
const ID_BROWSE_BTN: usize = 108;
const ID_RECORD_BTN: usize = 109;

// Trackbar scroll notification codes (WinUser.h)
const TB_THUMBTRACK_CODE: u16 = 5;
const TB_ENDTRACK_CODE: u16 = 8;

// Dark theme palette (COLORREF = 0x00BBGGRR)
const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(((b as u32) << 16) | ((g as u32) << 8) | (r as u32))
}

const COLOR_BG: COLORREF = rgb(0x14, 0x16, 0x1B); // #14161B
const COLOR_PANEL: COLORREF = rgb(0x1C, 0x1F, 0x26); // #1C1F26
const COLOR_CTRL_BG: COLORREF = rgb(0x25, 0x2A, 0x34);
const COLOR_CTRL_BORDER: COLORREF = rgb(0x33, 0x39, 0x47);
const COLOR_TEXT: COLORREF = rgb(0xEA, 0xED, 0xF3); // #EAEDF3
const COLOR_MUTED_TEXT: COLORREF = rgb(0x9A, 0xA3, 0xB2);
const COLOR_ACCENT_RED: COLORREF = rgb(0xE5, 0x39, 0x35);
const COLOR_ACCENT_RED_DARK: COLORREF = rgb(0xB7, 0x1C, 0x1C);
const COLOR_STOP_BG: COLORREF = rgb(0x2F, 0x35, 0x42);
const COLOR_WARN: COLORREF = rgb(0xF5, 0x9E, 0x0B);
const COLOR_ERROR: COLORREF = rgb(0xF8, 0x71, 0x71);
const COLOR_METER_BG: COLORREF = rgb(0x10, 0x12, 0x17);
const COLOR_METER_GREEN: COLORREF = rgb(0x22, 0xC5, 0x5E);
const COLOR_METER_YELLOW: COLORREF = rgb(0xF5, 0x9E, 0x0B);
const COLOR_METER_RED: COLORREF = rgb(0xEF, 0x44, 0x44);

// Layout DIPs
const OUTER_PAD_DIP: i32 = 12;
const PANEL_GAP_DIP: i32 = 12;
const PANEL_WIDTH_DIP: i32 = 320;
const PANEL_PAD_DIP: i32 = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordingUiState {
    Idle,
    Recording,
    Stopping,
}

#[derive(Clone, Debug)]
pub struct UiSnapshot {
    pub state: RecordingUiState,
    pub gpu_name: String,
    pub displays: Vec<DisplayInfo>,
    pub selected_display_index: u32,
    pub system_devices: Vec<AudioDeviceInfo>,
    pub selected_system_id: Option<String>,
    pub system_muted: bool,
    pub system_gain: f32,
    pub mic_devices: Vec<AudioDeviceInfo>,
    pub selected_mic_id: Option<String>,
    pub mic_muted: bool,
    pub mic_gain: f32,
    pub output_dir: String,
    pub free_space_bytes: Option<u64>,
    pub peaks: MixerPeaks,
    pub elapsed_secs: u64,
    pub bytes_written: u64,
    pub fps: f32,
    pub capture_excluded: bool,
    pub status_message: Option<String>,
    pub error_message: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum UiCommand {
    SelectDisplay(u32),
    SelectSystemAudio(Option<String>),
    SetSystemMuted(bool),
    SetSystemGain(f32),
    SelectMic(Option<String>),
    SetMicMuted(bool),
    SetMicGain(f32),
    SetOutputDir(String),
    RefreshDevices,
    StartRecording,
    StopRecording,
    CloseRequested,
}

#[derive(Clone, Debug)]
pub struct WindowLabels {
    pub title: String,
    pub monitor: String,
    pub system_audio: String,
    pub microphone: String,
    pub mic_none: String,
    pub default_device: String,
    pub mute: String,
    pub muted: String,
    pub gain: String,
    pub output_folder: String,
    pub browse: String,
    pub free_space: String,
    pub meter_system: String,
    pub meter_mic: String,
    pub meter_master: String,
    pub record: String,
    pub stop: String,
    pub stopping: String,
    pub status_ready: String,
    pub status_recording: String,
    pub status_capture_affinity_warn: String,
}

#[derive(Clone, Debug)]
pub struct WindowConfig {
    pub initial_width: u32,
    pub initial_height: u32,
    pub min_width: u32,
    pub min_height: u32,
    pub labels: WindowLabels,
}

struct SharedWindowState {
    snapshot: Mutex<UiSnapshot>,
    hwnd: AtomicIsize,
    wake_pending: AtomicBool,
    capture_excluded: AtomicBool,
    hwnd_owns_state: AtomicBool,
}

#[derive(Clone)]
pub struct WindowHandle {
    inner: Arc<SharedWindowState>,
}

impl WindowHandle {
    /// Updates the latest snapshot and coalesces `PostMessageW(hwnd, WM_APP_SNAPSHOT, ...)`
    /// via `wake_pending: AtomicBool`. No-op if `hwnd == 0`.
    pub fn update_snapshot(&self, snapshot: UiSnapshot) {
        {
            let mut guard = self.inner.snapshot.lock().unwrap_or_else(|e| e.into_inner());
            *guard = snapshot;
        }
        let raw_hwnd = self.inner.hwnd.load(Ordering::Acquire);
        if raw_hwnd == 0 {
            return;
        }
        if !self.inner.wake_pending.swap(true, Ordering::AcqRel) {
            let hwnd = HWND(raw_hwnd as *mut c_void);
            // SAFETY: `raw_hwnd` was stored from a live main `HWND` and has not yet been
            // cleared by `WM_DESTROY`. `PostMessageW` is thread-safe; if posting fails
            // concurrently during teardown, we clear `wake_pending`.
            let res = unsafe { PostMessageW(Some(hwnd), WM_APP_SNAPSHOT, WPARAM(0), LPARAM(0)) };
            if res.is_err() {
                self.inner.wake_pending.store(false, Ordering::Release);
            }
        }
    }

    /// Requests clean window closure via `PostMessageW(hwnd, WM_CLOSE, 0, 0)`. No-op if `hwnd == 0`.
    pub fn request_close(&self) {
        let raw_hwnd = self.inner.hwnd.load(Ordering::Acquire);
        if raw_hwnd == 0 {
            return;
        }
        let hwnd = HWND(raw_hwnd as *mut c_void);
        // SAFETY: `raw_hwnd` is a non-zero main `HWND`; `PostMessageW` is thread-safe.
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }

    /// Returns whether `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` succeeded.
    pub fn is_capture_excluded(&self) -> bool {
        self.inner.capture_excluded.load(Ordering::Acquire)
    }
}

pub struct WindowsAppWindow;

impl WindowsAppWindow {
    /// Creates and runs the Win32 message loop on the calling thread until closed.
    /// `on_ready` is invoked immediately after window + `PreviewRenderer` creation
    /// (before entering the `GetMessageW` loop) with a `WindowHandle`.
    pub fn run(
        config: WindowConfig,
        initial_snapshot: UiSnapshot,
        preview: PreviewFrameSlot,
        cmd_tx: Sender<UiCommand>,
        on_ready: impl FnOnce(WindowHandle),
    ) -> Result<(), String> {
        enable_per_monitor_dpi_v2();
        init_common_controls();

        let hinstance = current_hinstance()?;
        register_window_classes(hinstance)?;

        let shared = Arc::new(SharedWindowState {
            snapshot: Mutex::new(initial_snapshot.clone()),
            hwnd: AtomicIsize::new(0),
            wake_pending: AtomicBool::new(false),
            capture_excluded: AtomicBool::new(false),
            hwnd_owns_state: AtomicBool::new(false),
        });
        let handle = WindowHandle {
            inner: Arc::clone(&shared),
        };

        let state_raw: *mut RefCell<WindowAppState> =
            Box::into_raw(Box::new(RefCell::new(WindowAppState::new(
                config.clone(),
                initial_snapshot,
                preview,
                cmd_tx,
                Arc::clone(&shared),
            ))));

        let init_w = config.initial_width.max(config.min_width).max(320) as i32;
        let init_h = config.initial_height.max(config.min_height).max(240) as i32;
        let title_wide = to_wide(&config.labels.title);

        // SAFETY: `CLASS_MAIN` was registered above with `hinstance`, `title_wide` is
        // NUL-terminated, and `state_raw` is owned by `WM_NCDESTROY` once `WM_NCCREATE`
        // stores it in `GWLP_USERDATA` (or reclaimed below if `WM_NCCREATE` never ran).
        let hwnd_main = unsafe {
            CreateWindowExW(
                Default::default(),
                CLASS_MAIN,
                PCWSTR(title_wide.as_ptr()),
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                init_w,
                init_h,
                None,
                None,
                Some(hinstance),
                Some(state_raw.cast::<c_void>()),
            )
        };
        let hwnd_main = match hwnd_main {
            Ok(h) => h,
            Err(e) => {
                if !shared.hwnd_owns_state.load(Ordering::Acquire) {
                    // SAFETY: `WM_NCCREATE` never transferred ownership of `state_raw` to the HWND.
                    unsafe {
                        drop(Box::from_raw(state_raw));
                    }
                }
                return Err(format!("CreateWindowExW(main) failed: {e}"));
            }
        };

        // SAFETY: `hwnd_main` succeeded, so `state_raw` is live in `GWLP_USERDATA` until
        // `WM_NCDESTROY` runs; we never hold a borrow across any re-entrant Win32 call.
        let state_cell: &RefCell<WindowAppState> = unsafe { &*state_raw };

        apply_dark_titlebar(hwnd_main);

        // Apply capture exclusion immediately after CreateWindowExW; non-fatal if unsupported.
        // SAFETY: `hwnd_main` is a valid top-level window created by this thread.
        let excluded = unsafe { SetWindowDisplayAffinity(hwnd_main, WDA_EXCLUDEFROMCAPTURE) }.is_ok();
        if !excluded {
            log::warn!(
                "SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) failed; continuing without capture exclusion"
            );
        }
        shared.capture_excluded.store(excluded, Ordering::Release);

        let dpi = window_dpi(hwnd_main);
        {
            let mut st = state_cell.borrow_mut();
            st.set_capture_excluded(excluded);
            st.dpi = dpi;
        }

        if dpi != 96 {
            let scaled_w = scale_dip(init_w, dpi);
            let scaled_h = scale_dip(init_h, dpi);
            // SAFETY: `hwnd_main` is valid and NO `RefCell` borrow is held across `SetWindowPos`.
            unsafe {
                let _ = SetWindowPos(
                    hwnd_main,
                    None,
                    0,
                    0,
                    scaled_w,
                    scaled_h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }

        // Initialize GDI resources, child controls, preview host & PreviewRenderer.
        if let Err(err) = init_ui(state_cell, hwnd_main, hinstance) {
            {
                state_cell.borrow_mut().suppress_post_quit = true;
            }
            // SAFETY: `hwnd_main` is valid and NO `RefCell` borrow is held; `DestroyWindow`
            // runs `WM_DESTROY` (skipping `PostQuitMessage`) and `WM_NCDESTROY` (dropping `state_raw`).
            unsafe {
                let _ = DestroyWindow(hwnd_main);
            }
            return Err(err);
        }

        shared
            .hwnd
            .store(hwnd_main.0 as isize, Ordering::Release);

        // SAFETY: `hwnd_main` is fully initialized with `PreviewRenderer` attached and NO borrow held.
        unsafe {
            let _ = ShowWindow(hwnd_main, SW_SHOW);
            let _ = SetTimer(Some(hwnd_main), TIMER_PREVIEW_ID, PREVIEW_TIMER_MS, None);
        }

        on_ready(handle);

        // Standard Win32 message loop.
        let mut msg = MSG::default();
        loop {
            // SAFETY: `msg` is valid writable stack storage and `GetMessageW` blocks until
            // a message arrives or `WM_QUIT` (`0`) / error (`-1`).
            let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
            if ret.0 <= 0 {
                break;
            }
            // SAFETY: `msg` is a valid message retrieved by `GetMessageW`.
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        // Ensure shared hwnd is 0 even if loop exited early.
        shared.hwnd.store(0, Ordering::Release);
        Ok(())
    }
}

const CLASS_MAIN: PCWSTR = w!("MiduliveMainWindowClass");
const CLASS_PREVIEW: PCWSTR = w!("MidulivePreviewHostClass");
const CLASS_VU_METER: PCWSTR = w!("MiduliveVuMeterClass");

fn register_window_classes(hinstance: HINSTANCE) -> Result<(), String> {
    static REGISTERED: OnceLock<Result<(), String>> = OnceLock::new();
    REGISTERED
        .get_or_init(|| {
            // SAFETY: Loads standard system cursor and icon handles; valid for process lifetime.
            let cursor = unsafe { LoadCursorW(None, IDC_ARROW) }.ok();
            // SAFETY: Loads standard application icon handle.
            let icon = unsafe { LoadIconW(None, IDI_APPLICATION) }.ok();

            let main_wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(main_wnd_proc),
                hInstance: hinstance,
                hIcon: icon.unwrap_or_default(),
                hCursor: cursor.unwrap_or_default(),
                lpszClassName: CLASS_MAIN,
                ..Default::default()
            };
            // SAFETY: `main_wc` has valid `cbSize`, static `wndproc`, and NUL-terminated class name.
            let atom = unsafe { RegisterClassExW(&main_wc) };
            if atom == 0 {
                return Err("RegisterClassExW(MiduliveMainWindowClass) failed".to_string());
            }

            let preview_wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(preview_wnd_proc),
                hInstance: hinstance,
                hCursor: cursor.unwrap_or_default(),
                lpszClassName: CLASS_PREVIEW,
                ..Default::default()
            };
            // SAFETY: `preview_wc` has valid `cbSize`, static `wndproc`, and NUL-terminated class name.
            let atom = unsafe { RegisterClassExW(&preview_wc) };
            if atom == 0 {
                return Err("RegisterClassExW(MidulivePreviewHostClass) failed".to_string());
            }

            let vu_wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(vu_meter_wnd_proc),
                hInstance: hinstance,
                hCursor: cursor.unwrap_or_default(),
                lpszClassName: CLASS_VU_METER,
                ..Default::default()
            };
            // SAFETY: `vu_wc` has valid `cbSize`, static `wndproc`, and NUL-terminated class name.
            let atom = unsafe { RegisterClassExW(&vu_wc) };
            if atom == 0 {
                return Err("RegisterClassExW(MiduliveVuMeterClass) failed".to_string());
            }

            Ok(())
        })
        .clone()
}

fn enable_per_monitor_dpi_v2() {
    // SAFETY: Setting process DPI awareness context; benignly fails if already configured.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

fn init_common_controls() {
    let icc = INITCOMMONCONTROLSEX {
        dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
        dwICC: ICC_BAR_CLASSES | ICC_STANDARD_CLASSES,
    };
    // SAFETY: `icc` has valid `dwSize` and flags.
    unsafe {
        let _ = InitCommonControlsEx(&icc);
    }
}

fn current_hinstance() -> Result<HINSTANCE, String> {
    // SAFETY: `GetModuleHandleW(None)` returns the current executable module handle.
    let hmod = unsafe { GetModuleHandleW(None) }
        .map_err(|e| format!("GetModuleHandleW failed: {e}"))?;
    Ok(HINSTANCE(hmod.0))
}

fn apply_dark_titlebar(hwnd: HWND) {
    let dark: i32 = 1;
    // SAFETY: `hwnd` is valid and `dark` is a 4-byte `BOOL` value for `DWMWA_USE_IMMERSIVE_DARK_MODE`.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&dark as *const i32).cast::<c_void>(),
            std::mem::size_of::<i32>() as u32,
        );
    }
}

fn window_dpi(hwnd: HWND) -> u32 {
    // SAFETY: `hwnd` is a valid window handle; `GetDpiForWindow` returns 96 if invalid.
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi == 0 { 96 } else { dpi }
}

#[derive(Clone, Copy)]
struct ThemeFonts {
    regular: HFONT,
    bold: HFONT,
    small: HFONT,
    mono: HFONT,
}

#[derive(Clone, Copy)]
struct ThemeBrushes {
    bg: HBRUSH,
    panel: HBRUSH,
    ctrl: HBRUSH,
}

struct ThemeResources {
    brushes: ThemeBrushes,
    fonts: ThemeFonts,
}

impl ThemeResources {
    fn new(dpi: u32) -> Result<Self, String> {
        // SAFETY: `CreateSolidBrush` creates GDI solid brushes owned by this struct and freed in `Drop`.
        let (bg, panel, ctrl) = unsafe {
            (
                CreateSolidBrush(COLOR_BG),
                CreateSolidBrush(COLOR_PANEL),
                CreateSolidBrush(COLOR_CTRL_BG),
            )
        };
        let mut res = Self {
            brushes: ThemeBrushes { bg, panel, ctrl },
            fonts: ThemeFonts {
                regular: HFONT::default(),
                bold: HFONT::default(),
                small: HFONT::default(),
                mono: HFONT::default(),
            },
        };
        res.rebuild_fonts(dpi)?;
        Ok(res)
    }

    fn rebuild_fonts(&mut self, dpi: u32) -> Result<(), String> {
        self.delete_fonts();
        self.fonts.regular = create_ui_font("Segoe UI", 14, dpi, FW_NORMAL.0 as i32)?;
        self.fonts.bold = create_ui_font("Segoe UI", 14, dpi, FW_SEMIBOLD.0 as i32)?;
        self.fonts.small = create_ui_font("Segoe UI", 12, dpi, FW_NORMAL.0 as i32)?;
        self.fonts.mono = create_ui_font("Consolas", 13, dpi, FW_BOLD.0 as i32)?;
        Ok(())
    }

    fn delete_fonts(&mut self) {
        for f in [
            &mut self.fonts.regular,
            &mut self.fonts.bold,
            &mut self.fonts.small,
            &mut self.fonts.mono,
        ] {
            if !f.0.is_null() {
                // SAFETY: `f` is a valid owned `HFONT` not currently selected into a persistent DC.
                unsafe {
                    let _ = DeleteObject(HGDIOBJ(f.0));
                }
                *f = HFONT::default();
            }
        }
    }
}

impl Drop for ThemeResources {
    fn drop(&mut self) {
        self.delete_fonts();
        for b in [
            &mut self.brushes.bg,
            &mut self.brushes.panel,
            &mut self.brushes.ctrl,
        ] {
            if !b.0.is_null() {
                // SAFETY: `b` is an owned `HBRUSH` created by `CreateSolidBrush`.
                unsafe {
                    let _ = DeleteObject(HGDIOBJ(b.0));
                }
                *b = HBRUSH::default();
            }
        }
    }
}

fn create_ui_font(face: &str, px_at_96: i32, dpi: u32, weight: i32) -> Result<HFONT, String> {
    let height = -scale_dip(px_at_96, dpi);
    let face_wide = to_wide(face);
    // SAFETY: `face_wide` is NUL-terminated; `CreateFontW` returns an owned `HFONT`.
    let font = unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            PCWSTR(face_wide.as_ptr()),
        )
    };
    if font.0.is_null() {
        return Err(format!("CreateFontW({face}) failed"));
    }
    Ok(font)
}

#[derive(Clone, Copy)]
struct Controls {
    hwnd_preview: HWND,
    lbl_monitor: HWND,
    combo_display: HWND,
    lbl_system: HWND,
    combo_system: HWND,
    btn_sys_mute: HWND,
    lbl_sys_gain: HWND,
    track_sys_gain: HWND,
    vu_system: HWND,
    lbl_mic: HWND,
    combo_mic: HWND,
    btn_mic_mute: HWND,
    lbl_mic_gain: HWND,
    track_mic_gain: HWND,
    vu_mic: HWND,
    lbl_master: HWND,
    vu_master: HWND,
    lbl_output: HWND,
    txt_output_dir: HWND,
    btn_browse: HWND,
    lbl_free_space: HWND,
    lbl_telemetry: HWND,
    lbl_gpu: HWND,
    lbl_status: HWND,
    btn_record: HWND,
}

struct WindowAppState {
    config: WindowConfig,
    shared: Arc<SharedWindowState>,
    preview: PreviewFrameSlot,
    cmd_tx: Sender<UiCommand>,
    dpi: u32,
    theme: Option<ThemeResources>,
    controls: Option<Controls>,
    renderer: Option<PreviewRenderer>,
    applied: UiSnapshot,
    panel_rect: RECT,
    last_frame_seq: u64,
    preview_dirty: bool,
    sys_slider_dragging: bool,
    mic_slider_dragging: bool,
    logged_preview_err: bool,
    cached_vu_sys: isize,
    cached_vu_mic: isize,
    cached_vu_master: isize,
    suppress_post_quit: bool,
    destroying: bool,
}

impl WindowAppState {
    fn new(
        config: WindowConfig,
        initial_snapshot: UiSnapshot,
        preview: PreviewFrameSlot,
        cmd_tx: Sender<UiCommand>,
        shared: Arc<SharedWindowState>,
    ) -> Self {
        Self {
            config,
            shared,
            preview,
            cmd_tx,
            dpi: 96,
            theme: None,
            controls: None,
            renderer: None,
            applied: initial_snapshot,
            panel_rect: RECT::default(),
            last_frame_seq: 0,
            preview_dirty: true,
            sys_slider_dragging: false,
            mic_slider_dragging: false,
            logged_preview_err: false,
            cached_vu_sys: 0,
            cached_vu_mic: 0,
            cached_vu_master: 0,
            suppress_post_quit: false,
            destroying: false,
        }
    }

    fn set_capture_excluded(&mut self, excluded: bool) {
        self.applied.capture_excluded = excluded;
        let mut guard = self
            .shared
            .snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.capture_excluded = excluded;
    }

    fn handle_get_minmax_info(&self, lparam: LPARAM) {
        if lparam.0 == 0 {
            return;
        }
        let min_w = scale_dip(self.config.min_width as i32, self.dpi);
        let min_h = scale_dip(self.config.min_height as i32, self.dpi);
        // SAFETY: Win32 guarantees `lparam` points to a writable `MINMAXINFO` during `WM_GETMINMAXINFO`.
        let mmi = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
        mmi.ptMinTrackSize = POINT { x: min_w, y: min_h };
    }
}

fn init_ui(
    state_cell: &RefCell<WindowAppState>,
    hwnd_main: HWND,
    hinstance: HINSTANCE,
) -> Result<(), String> {
    let (dpi, labels, output_dir, preview, initial) = {
        let st = state_cell.borrow();
        (
            st.dpi,
            st.config.labels.clone(),
            st.applied.output_dir.clone(),
            st.preview.clone(),
            st.applied.clone(),
        )
    };

    let theme = ThemeResources::new(dpi)?;
    let fonts = theme.fonts;

    let hwnd_preview = create_child(
        CLASS_PREVIEW,
        "",
        WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS,
        0,
        hwnd_main,
        hinstance,
    )?;

    let lbl_monitor = create_static(&labels.monitor, hwnd_main, hinstance)?;
    let combo_display = create_combo(ID_DISPLAY_COMBO, hwnd_main, hinstance)?;

    let lbl_system = create_static(&labels.system_audio, hwnd_main, hinstance)?;
    let combo_system = create_combo(ID_SYS_COMBO, hwnd_main, hinstance)?;
    let btn_sys_mute = create_owner_button(ID_SYS_MUTE_BTN, &labels.mute, hwnd_main, hinstance)?;
    let lbl_sys_gain = create_static("100%", hwnd_main, hinstance)?;
    let track_sys_gain = create_trackbar(ID_SYS_GAIN_TRACK, hwnd_main, hinstance)?;
    let vu_system = create_child(
        CLASS_VU_METER,
        "",
        WS_CHILD | WS_VISIBLE,
        0,
        hwnd_main,
        hinstance,
    )?;

    let lbl_mic = create_static(&labels.microphone, hwnd_main, hinstance)?;
    let combo_mic = create_combo(ID_MIC_COMBO, hwnd_main, hinstance)?;
    let btn_mic_mute = create_owner_button(ID_MIC_MUTE_BTN, &labels.mute, hwnd_main, hinstance)?;
    let lbl_mic_gain = create_static("100%", hwnd_main, hinstance)?;
    let track_mic_gain = create_trackbar(ID_MIC_GAIN_TRACK, hwnd_main, hinstance)?;
    let vu_mic = create_child(
        CLASS_VU_METER,
        "",
        WS_CHILD | WS_VISIBLE,
        0,
        hwnd_main,
        hinstance,
    )?;

    let lbl_master = create_static(&labels.meter_master, hwnd_main, hinstance)?;
    let vu_master = create_child(
        CLASS_VU_METER,
        "",
        WS_CHILD | WS_VISIBLE,
        0,
        hwnd_main,
        hinstance,
    )?;

    let lbl_output = create_static(&labels.output_folder, hwnd_main, hinstance)?;
    let txt_output_dir = create_path_static(&output_dir, hwnd_main, hinstance)?;
    let btn_browse = create_owner_button(ID_BROWSE_BTN, &labels.browse, hwnd_main, hinstance)?;
    let lbl_free_space = create_static("", hwnd_main, hinstance)?;

    let lbl_telemetry = create_static("", hwnd_main, hinstance)?;
    let lbl_gpu = create_ellipsis_static("", hwnd_main, hinstance)?;
    let lbl_status = create_static("", hwnd_main, hinstance)?;
    let btn_record = create_owner_button(ID_RECORD_BTN, &labels.record, hwnd_main, hinstance)?;

    let controls = Controls {
        hwnd_preview,
        lbl_monitor,
        combo_display,
        lbl_system,
        combo_system,
        btn_sys_mute,
        lbl_sys_gain,
        track_sys_gain,
        vu_system,
        lbl_mic,
        combo_mic,
        btn_mic_mute,
        lbl_mic_gain,
        track_mic_gain,
        vu_mic,
        lbl_master,
        vu_master,
        lbl_output,
        txt_output_dir,
        btn_browse,
        lbl_free_space,
        lbl_telemetry,
        lbl_gpu,
        lbl_status,
        btn_record,
    };

    {
        let mut st = state_cell.borrow_mut();
        st.theme = Some(theme);
        st.controls = Some(controls);
    }

    apply_fonts_with(controls, fonts);
    layout_window(state_cell, hwnd_main);

    let (pw, ph) = client_size(hwnd_preview);
    let renderer = preview.create_preview_renderer(hwnd_preview, pw.max(1) as u32, ph.max(1) as u32)?;
    {
        state_cell.borrow_mut().renderer = Some(renderer);
    }

    populate_all_controls(state_cell, controls, &labels, &initial);
    Ok(())
}

fn apply_fonts_with(c: Controls, fonts: ThemeFonts) {
    for hwnd in [
        c.combo_display,
        c.combo_system,
        c.btn_sys_mute,
        c.combo_mic,
        c.btn_mic_mute,
        c.txt_output_dir,
        c.btn_browse,
        c.lbl_status,
    ] {
        set_font(hwnd, fonts.regular);
    }
    for hwnd in [
        c.lbl_monitor,
        c.lbl_system,
        c.lbl_mic,
        c.lbl_master,
        c.lbl_output,
        c.btn_record,
    ] {
        set_font(hwnd, fonts.bold);
    }
    for hwnd in [c.lbl_sys_gain, c.lbl_mic_gain, c.lbl_free_space, c.lbl_gpu] {
        set_font(hwnd, fonts.small);
    }
    set_font(c.lbl_telemetry, fonts.mono);
}

fn layout_window(state_cell: &RefCell<WindowAppState>, hwnd_main: HWND) {
    let (c, dpi) = {
        let st = state_cell.borrow();
        let Some(c) = st.controls else {
            return;
        };
        (c, st.dpi)
    };

    let (cw, ch) = client_size(hwnd_main);
    let outer = scale_dip(OUTER_PAD_DIP, dpi);
    let gap = scale_dip(PANEL_GAP_DIP, dpi);
    let panel_w = scale_dip(PANEL_WIDTH_DIP, dpi).min((cw - outer * 2).max(180));
    let pad = scale_dip(PANEL_PAD_DIP, dpi);

    let preview_w = (cw - outer * 2 - gap - panel_w).max(1);
    let preview_h = (ch - outer * 2).max(1);
    move_window(c.hwnd_preview, outer, outer, preview_w, preview_h);

    let px = outer + preview_w + gap;
    let py = outer;
    let ph = preview_h;
    let new_panel_rect = RECT {
        left: px,
        top: py,
        right: px + panel_w,
        bottom: py + ph,
    };

    let x = px + pad;
    let iw = (panel_w - pad * 2).max(40);
    let mut y = py + pad;

    let h_lbl = scale_dip(18, dpi);
    let h_lbl_sm = scale_dip(16, dpi);
    let h_combo = scale_dip(26, dpi);
    let h_combo_drop = scale_dip(220, dpi);
    let h_row = scale_dip(26, dpi);
    let h_vu = scale_dip(12, dpi);
    let h_vu_master = scale_dip(14, dpi);
    let h_btn_rec = scale_dip(44, dpi);
    let sec_gap = scale_dip(8, dpi);
    let row_gap = scale_dip(4, dpi);

    // 1. Monitor
    move_window(c.lbl_monitor, x, y, iw, h_lbl);
    y += h_lbl + scale_dip(2, dpi);
    move_window(c.combo_display, x, y, iw, h_combo_drop);
    y += h_combo + sec_gap;

    // 2. System Audio
    move_window(c.lbl_system, x, y, iw, h_lbl);
    y += h_lbl + scale_dip(2, dpi);
    move_window(c.combo_system, x, y, iw, h_combo_drop);
    y += h_combo + row_gap;

    let w_mute = scale_dip(72, dpi);
    let w_gain_lbl = scale_dip(42, dpi);
    let w_track = (iw - w_mute - w_gain_lbl - scale_dip(8, dpi)).max(40);
    move_window(c.btn_sys_mute, x, y, w_mute, h_row);
    move_window(
        c.lbl_sys_gain,
        x + w_mute + scale_dip(4, dpi),
        y + scale_dip(4, dpi),
        w_gain_lbl,
        h_lbl,
    );
    move_window(
        c.track_sys_gain,
        x + w_mute + w_gain_lbl + scale_dip(8, dpi),
        y,
        w_track,
        h_row,
    );
    y += h_row + row_gap;
    move_window(c.vu_system, x, y, iw, h_vu);
    y += h_vu + sec_gap;

    // 3. Microphone
    move_window(c.lbl_mic, x, y, iw, h_lbl);
    y += h_lbl + scale_dip(2, dpi);
    move_window(c.combo_mic, x, y, iw, h_combo_drop);
    y += h_combo + row_gap;
    move_window(c.btn_mic_mute, x, y, w_mute, h_row);
    move_window(
        c.lbl_mic_gain,
        x + w_mute + scale_dip(4, dpi),
        y + scale_dip(4, dpi),
        w_gain_lbl,
        h_lbl,
    );
    move_window(
        c.track_mic_gain,
        x + w_mute + w_gain_lbl + scale_dip(8, dpi),
        y,
        w_track,
        h_row,
    );
    y += h_row + row_gap;
    move_window(c.vu_mic, x, y, iw, h_vu);
    y += h_vu + sec_gap;

    // 4. Master meter
    move_window(c.lbl_master, x, y, iw, h_lbl_sm);
    y += h_lbl_sm + scale_dip(2, dpi);
    move_window(c.vu_master, x, y, iw, h_vu_master);
    y += h_vu_master + sec_gap;

    // 5. Output folder
    move_window(c.lbl_output, x, y, iw, h_lbl);
    y += h_lbl + scale_dip(2, dpi);
    let w_browse = scale_dip(82, dpi);
    let w_path = (iw - w_browse - scale_dip(6, dpi)).max(40);
    let h_path = scale_dip(24, dpi);
    move_window(c.txt_output_dir, x, y + scale_dip(2, dpi), w_path, h_path);
    move_window(
        c.btn_browse,
        x + w_path + scale_dip(6, dpi),
        y,
        w_browse,
        h_path,
    );
    y += h_path + scale_dip(3, dpi);
    move_window(c.lbl_free_space, x, y, iw, h_lbl_sm);
    y += h_lbl_sm + sec_gap;

    // 6. Status & telemetry
    let h_tele = scale_dip(20, dpi);
    move_window(c.lbl_telemetry, x, y, iw, h_tele);
    y += h_tele + scale_dip(2, dpi);
    move_window(c.lbl_gpu, x, y, iw, h_lbl_sm);
    y += h_lbl_sm + scale_dip(3, dpi);

    let rec_y = (py + ph - pad - h_btn_rec).max(y + scale_dip(24, dpi));
    let h_status = (rec_y - y - scale_dip(6, dpi)).max(scale_dip(18, dpi));
    move_window(c.lbl_status, x, y, iw, h_status);

    // 7. Record / Stop button anchored at panel bottom
    move_window(c.btn_record, x, rec_y, iw, h_btn_rec);

    let mut st = state_cell.borrow_mut();
    st.panel_rect = new_panel_rect;
    if let Some(renderer) = st.renderer.as_mut() {
        let _ = renderer.resize(preview_w as u32, preview_h as u32);
        st.preview_dirty = true;
    }
}

fn populate_all_controls(
    state_cell: &RefCell<WindowAppState>,
    c: Controls,
    labels: &WindowLabels,
    snap: &UiSnapshot,
) {
    rebuild_display_combo(c.combo_display, &snap.displays, snap.selected_display_index);
    rebuild_audio_combo(
        c.combo_system,
        &labels.default_device,
        &snap.system_devices,
        snap.selected_system_id.as_deref(),
    );
    rebuild_audio_combo(
        c.combo_mic,
        &labels.mic_none,
        &snap.mic_devices,
        snap.selected_mic_id.as_deref(),
    );

    let sys_tick = gain_to_slider(snap.system_gain);
    set_trackbar_range_and_pos(c.track_sys_gain, sys_tick);
    set_window_text(c.lbl_sys_gain, &format_gain_pct(snap.system_gain));

    let mic_tick = gain_to_slider(snap.mic_gain);
    set_trackbar_range_and_pos(c.track_mic_gain, mic_tick);
    set_window_text(c.lbl_mic_gain, &format_gain_pct(snap.mic_gain));

    update_mute_button_text(c.btn_sys_mute, labels, snap.system_muted);
    update_mute_button_text(c.btn_mic_mute, labels, snap.mic_muted);
    set_window_text(c.txt_output_dir, &snap.output_dir);
    set_window_text(
        c.lbl_free_space,
        &format_free_space(&labels.free_space, snap.free_space_bytes),
    );
    set_window_text(c.lbl_telemetry, &format_telemetry(snap));
    set_window_text(c.lbl_gpu, &format!("GPU: {}", snap.gpu_name));
    set_window_text(c.lbl_status, &format_status_line_with(labels, snap));

    let sys_packed = pack_vu_peaks(snap.peaks.system);
    let mic_packed = pack_vu_peaks(snap.peaks.mic);
    let master_packed = pack_vu_peaks(snap.peaks.master);
    set_vu_packed(c.vu_system, sys_packed);
    set_vu_packed(c.vu_mic, mic_packed);
    set_vu_packed(c.vu_master, master_packed);

    apply_enable_state(c, snap.state);
    update_record_button_text(c.btn_record, labels, snap.state);

    let mut st = state_cell.borrow_mut();
    st.cached_vu_sys = sys_packed;
    st.cached_vu_mic = mic_packed;
    st.cached_vu_master = master_packed;
    st.applied = snap.clone();
}

fn handle_app_snapshot(state_cell: &RefCell<WindowAppState>) {
    let (shared, labels, c, prev, sys_dragging, mic_dragging, old_vu) = {
        let st = state_cell.borrow();
        st.shared.wake_pending.store(false, Ordering::Release);
        let Some(c) = st.controls else {
            return;
        };
        (
            Arc::clone(&st.shared),
            st.config.labels.clone(),
            c,
            st.applied.clone(),
            st.sys_slider_dragging,
            st.mic_slider_dragging,
            (st.cached_vu_sys, st.cached_vu_mic, st.cached_vu_master),
        )
    };

    let snap = shared
        .snapshot
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();

    // 1. Displays combo
    if snap.displays != prev.displays {
        rebuild_display_combo(c.combo_display, &snap.displays, snap.selected_display_index);
    } else if snap.selected_display_index != prev.selected_display_index {
        let idx = find_display_combo_index(&snap.displays, snap.selected_display_index);
        combo_set_cursel(c.combo_display, idx);
    }

    // 2. System Audio combo
    if snap.system_devices != prev.system_devices {
        rebuild_audio_combo(
            c.combo_system,
            &labels.default_device,
            &snap.system_devices,
            snap.selected_system_id.as_deref(),
        );
    } else if snap.selected_system_id != prev.selected_system_id {
        let idx = find_audio_combo_index(&snap.system_devices, snap.selected_system_id.as_deref());
        combo_set_cursel(c.combo_system, idx);
    }

    // 3. Mic combo
    if snap.mic_devices != prev.mic_devices {
        rebuild_audio_combo(
            c.combo_mic,
            &labels.mic_none,
            &snap.mic_devices,
            snap.selected_mic_id.as_deref(),
        );
    } else if snap.selected_mic_id != prev.selected_mic_id {
        let idx = find_audio_combo_index(&snap.mic_devices, snap.selected_mic_id.as_deref());
        combo_set_cursel(c.combo_mic, idx);
    }

    // 4. Mute buttons
    if snap.system_muted != prev.system_muted {
        update_mute_button_text(c.btn_sys_mute, &labels, snap.system_muted);
    }
    if snap.mic_muted != prev.mic_muted {
        update_mute_button_text(c.btn_mic_mute, &labels, snap.mic_muted);
    }

    // 5. Gain trackbars (skip if dragging or quantized tick unchanged)
    let new_sys_tick = gain_to_slider(snap.system_gain);
    let old_sys_tick = gain_to_slider(prev.system_gain);
    if !sys_dragging && new_sys_tick != old_sys_tick {
        set_trackbar_pos(c.track_sys_gain, new_sys_tick);
        set_window_text(c.lbl_sys_gain, &format_gain_pct(snap.system_gain));
    }
    let new_mic_tick = gain_to_slider(snap.mic_gain);
    let old_mic_tick = gain_to_slider(prev.mic_gain);
    if !mic_dragging && new_mic_tick != old_mic_tick {
        set_trackbar_pos(c.track_mic_gain, new_mic_tick);
        set_window_text(c.lbl_mic_gain, &format_gain_pct(snap.mic_gain));
    }

    // 6. Output folder & free space
    if snap.output_dir != prev.output_dir {
        set_window_text(c.txt_output_dir, &snap.output_dir);
    }
    if snap.free_space_bytes != prev.free_space_bytes {
        set_window_text(
            c.lbl_free_space,
            &format_free_space(&labels.free_space, snap.free_space_bytes),
        );
    }

    // 7. Telemetry & GPU & status
    if snap.elapsed_secs != prev.elapsed_secs
        || snap.bytes_written != prev.bytes_written
        || (snap.fps - prev.fps).abs() >= 0.05
    {
        set_window_text(c.lbl_telemetry, &format_telemetry(&snap));
    }
    if snap.gpu_name != prev.gpu_name {
        set_window_text(c.lbl_gpu, &format!("GPU: {}", snap.gpu_name));
    }
    if snap.state != prev.state
        || snap.capture_excluded != prev.capture_excluded
        || snap.status_message != prev.status_message
        || snap.error_message != prev.error_message
    {
        set_window_text(c.lbl_status, &format_status_line_with(&labels, &snap));
    }

    // 8. VU meters
    let sys_packed = pack_vu_peaks(snap.peaks.system);
    if sys_packed != old_vu.0 {
        set_vu_packed(c.vu_system, sys_packed);
    }
    let mic_packed = pack_vu_peaks(snap.peaks.mic);
    if mic_packed != old_vu.1 {
        set_vu_packed(c.vu_mic, mic_packed);
    }
    let master_packed = pack_vu_peaks(snap.peaks.master);
    if master_packed != old_vu.2 {
        set_vu_packed(c.vu_master, master_packed);
    }

    // 9. State & EnableWindow
    if snap.state != prev.state {
        apply_enable_state(c, snap.state);
        update_record_button_text(c.btn_record, &labels, snap.state);
    }

    let mut st = state_cell.borrow_mut();
    st.cached_vu_sys = sys_packed;
    st.cached_vu_mic = mic_packed;
    st.cached_vu_master = master_packed;
    st.applied = snap;
}

fn apply_enable_state(c: Controls, state: RecordingUiState) {
    let idle = state == RecordingUiState::Idle;
    enable_hwnd(c.combo_display, idle);
    enable_hwnd(c.combo_system, idle);
    enable_hwnd(c.combo_mic, idle);
    enable_hwnd(c.btn_browse, idle);
    enable_hwnd(c.btn_record, state != RecordingUiState::Stopping);
}

fn update_mute_button_text(hwnd: HWND, labels: &WindowLabels, muted: bool) {
    let text = if muted { &labels.muted } else { &labels.mute };
    set_window_text(hwnd, text);
    invalidate_hwnd(hwnd);
}

fn update_record_button_text(hwnd: HWND, labels: &WindowLabels, state: RecordingUiState) {
    let text = match state {
        RecordingUiState::Idle => &labels.record,
        RecordingUiState::Recording => &labels.stop,
        RecordingUiState::Stopping => &labels.stopping,
    };
    set_window_text(hwnd, text);
    invalidate_hwnd(hwnd);
}

fn format_status_line_with(labels: &WindowLabels, snap: &UiSnapshot) -> String {
    if let Some(err) = snap.error_message.as_deref()
        && !err.is_empty()
    {
        return err.to_string();
    }
    if let Some(msg) = snap.status_message.as_deref()
        && !msg.is_empty()
    {
        return msg.to_string();
    }
    if !snap.capture_excluded {
        return labels.status_capture_affinity_warn.clone();
    }
    match snap.state {
        RecordingUiState::Idle => labels.status_ready.clone(),
        RecordingUiState::Recording => labels.status_recording.clone(),
        RecordingUiState::Stopping => labels.stopping.clone(),
    }
}

fn handle_command(state_cell: &RefCell<WindowAppState>, hwnd_main: HWND, wparam: WPARAM) {
    let id = wparam.0 & 0xFFFF;
    let code = ((wparam.0 >> 16) & 0xFFFF) as u16;
    let c = {
        let st = state_cell.borrow();
        let Some(c) = st.controls else {
            return;
        };
        c
    };

    if code == CBN_SELCHANGE as u16 {
        match id {
            ID_DISPLAY_COMBO => {
                if let Some(sel) = combo_get_cursel(c.combo_display) {
                    let cmd = {
                        let mut st = state_cell.borrow_mut();
                        if let Some(disp_idx) = st.applied.displays.get(sel).map(|d| d.index) {
                            st.applied.selected_display_index = disp_idx;
                            Some((st.cmd_tx.clone(), UiCommand::SelectDisplay(disp_idx)))
                        } else {
                            None
                        }
                    };
                    if let Some((tx, cmd)) = cmd {
                        let _ = tx.send(cmd);
                    }
                }
            }
            ID_SYS_COMBO => {
                if let Some(sel) = combo_get_cursel(c.combo_system) {
                    let (tx, next_id) = {
                        let mut st = state_cell.borrow_mut();
                        let next_id = if sel == 0 {
                            None
                        } else {
                            st.applied.system_devices.get(sel - 1).map(|d| d.id.clone())
                        };
                        st.applied.selected_system_id = next_id.clone();
                        (st.cmd_tx.clone(), next_id)
                    };
                    let _ = tx.send(UiCommand::SelectSystemAudio(next_id));
                }
            }
            ID_MIC_COMBO => {
                if let Some(sel) = combo_get_cursel(c.combo_mic) {
                    let (tx, next_id) = {
                        let mut st = state_cell.borrow_mut();
                        let next_id = if sel == 0 {
                            None
                        } else {
                            st.applied.mic_devices.get(sel - 1).map(|d| d.id.clone())
                        };
                        st.applied.selected_mic_id = next_id.clone();
                        (st.cmd_tx.clone(), next_id)
                    };
                    let _ = tx.send(UiCommand::SelectMic(next_id));
                }
            }
            _ => {}
        }
        return;
    }

    // BN_CLICKED == 0
    if code == 0 {
        match id {
            ID_SYS_MUTE_BTN => {
                let (next, labels, tx) = {
                    let mut st = state_cell.borrow_mut();
                    let next = !st.applied.system_muted;
                    st.applied.system_muted = next;
                    (next, st.config.labels.clone(), st.cmd_tx.clone())
                };
                update_mute_button_text(c.btn_sys_mute, &labels, next);
                let _ = tx.send(UiCommand::SetSystemMuted(next));
            }
            ID_MIC_MUTE_BTN => {
                let (next, labels, tx) = {
                    let mut st = state_cell.borrow_mut();
                    let next = !st.applied.mic_muted;
                    st.applied.mic_muted = next;
                    (next, st.config.labels.clone(), st.cmd_tx.clone())
                };
                update_mute_button_text(c.btn_mic_mute, &labels, next);
                let _ = tx.send(UiCommand::SetMicMuted(next));
            }
            ID_BROWSE_BTN => {
                let is_idle = state_cell.borrow().applied.state == RecordingUiState::Idle;
                if is_idle && let Some(dir) = pick_folder_dialog(hwnd_main) {
                    let tx = {
                        let mut st = state_cell.borrow_mut();
                        if st.applied.state == RecordingUiState::Idle {
                            st.applied.output_dir = dir.clone();
                            Some(st.cmd_tx.clone())
                        } else {
                            None
                        }
                    };
                    if let Some(tx) = tx {
                        set_window_text(c.txt_output_dir, &dir);
                        let _ = tx.send(UiCommand::SetOutputDir(dir));
                    }
                }
            }
            ID_RECORD_BTN => {
                let (state, tx) = {
                    let st = state_cell.borrow();
                    (st.applied.state, st.cmd_tx.clone())
                };
                match state {
                    RecordingUiState::Idle => {
                        let _ = tx.send(UiCommand::StartRecording);
                    }
                    RecordingUiState::Recording => {
                        let _ = tx.send(UiCommand::StopRecording);
                    }
                    RecordingUiState::Stopping => {}
                }
            }
            _ => {}
        }
    }
}

fn handle_hscroll(state_cell: &RefCell<WindowAppState>, wparam: WPARAM, lparam: LPARAM) {
    let c = {
        let st = state_cell.borrow();
        let Some(c) = st.controls else {
            return;
        };
        c
    };
    let target = HWND(lparam.0 as *mut c_void);
    let code = (wparam.0 & 0xFFFF) as u16;
    let is_dragging = code == TB_THUMBTRACK_CODE;

    if target == c.track_sys_gain {
        let pos = get_trackbar_pos(c.track_sys_gain);
        let gain = slider_to_gain(pos);
        let tx = {
            let mut st = state_cell.borrow_mut();
            st.sys_slider_dragging = is_dragging && code != TB_ENDTRACK_CODE;
            st.applied.system_gain = gain;
            st.cmd_tx.clone()
        };
        set_window_text(c.lbl_sys_gain, &format_gain_pct(gain));
        let _ = tx.send(UiCommand::SetSystemGain(gain));
    } else if target == c.track_mic_gain {
        let pos = get_trackbar_pos(c.track_mic_gain);
        let gain = slider_to_gain(pos);
        let tx = {
            let mut st = state_cell.borrow_mut();
            st.mic_slider_dragging = is_dragging && code != TB_ENDTRACK_CODE;
            st.applied.mic_gain = gain;
            st.cmd_tx.clone()
        };
        set_window_text(c.lbl_mic_gain, &format_gain_pct(gain));
        let _ = tx.send(UiCommand::SetMicGain(gain));
    }
}

fn handle_timer(state_cell: &RefCell<WindowAppState>) {
    let (mut renderer, preview, seq, was_first_frame, hwnd_preview) = {
        let mut st = state_cell.borrow_mut();
        let seq = st.preview.frame_seq();
        if seq == st.last_frame_seq && !st.preview_dirty {
            return;
        }
        let Some(renderer) = st.renderer.take() else {
            return;
        };
        let hwnd_preview = st.controls.map(|c| c.hwnd_preview);
        (
            renderer,
            st.preview.clone(),
            seq,
            st.last_frame_seq == 0,
            hwnd_preview,
        )
    };

    let res = preview.render_into(&mut renderer);

    let mark_preview_hwnd = {
        let mut st = state_cell.borrow_mut();
        if !st.destroying && st.renderer.is_none() {
            st.renderer = Some(renderer);
        }
        match &res {
            Ok(true) => {
                st.last_frame_seq = seq;
                st.preview_dirty = false;
                st.logged_preview_err = false;
                if was_first_frame { hwnd_preview } else { None }
            }
            Ok(false) => {
                st.preview_dirty = false;
                None
            }
            Err(err) => {
                if !st.logged_preview_err {
                    log::warn!("PreviewRenderer::render_into failed: {err}");
                    st.logged_preview_err = true;
                }
                None
            }
        }
    };

    if let Some(hp) = mark_preview_hwnd {
        // SAFETY: Marks `hwnd_preview` as having an active DXGI presented surface.
        unsafe {
            SetWindowLongPtrW(hp, GWLP_USERDATA, 1);
        }
    }
}

fn handle_draw_item(state_cell: &RefCell<WindowAppState>, dis: &DRAWITEMSTRUCT) {
    let Ok(st) = state_cell.try_borrow() else {
        return;
    };
    let Some(theme) = st.theme.as_ref() else {
        return;
    };
    let id = dis.CtlID as usize;
    let pressed = (dis.itemState.0 & ODS_SELECTED.0) != 0;
    let disabled = (dis.itemState.0 & ODS_DISABLED.0) != 0;

    let (bg, border, text_color) = match id {
        ID_RECORD_BTN => match st.applied.state {
            RecordingUiState::Idle => (
                if pressed { COLOR_ACCENT_RED_DARK } else { COLOR_ACCENT_RED },
                COLOR_ACCENT_RED,
                rgb(0xFF, 0xFF, 0xFF),
            ),
            RecordingUiState::Recording => (
                if pressed { COLOR_CTRL_BG } else { COLOR_STOP_BG },
                COLOR_ACCENT_RED,
                COLOR_TEXT,
            ),
            RecordingUiState::Stopping => (COLOR_CTRL_BG, COLOR_CTRL_BORDER, COLOR_MUTED_TEXT),
        },
        ID_SYS_MUTE_BTN => {
            let muted = st.applied.system_muted;
            (
                if muted {
                    COLOR_ACCENT_RED_DARK
                } else if pressed {
                    COLOR_STOP_BG
                } else {
                    COLOR_CTRL_BG
                },
                if muted { COLOR_ACCENT_RED } else { COLOR_CTRL_BORDER },
                if muted { rgb(0xFF, 0xFF, 0xFF) } else { COLOR_TEXT },
            )
        }
        ID_MIC_MUTE_BTN => {
            let muted = st.applied.mic_muted;
            (
                if muted {
                    COLOR_ACCENT_RED_DARK
                } else if pressed {
                    COLOR_STOP_BG
                } else {
                    COLOR_CTRL_BG
                },
                if muted { COLOR_ACCENT_RED } else { COLOR_CTRL_BORDER },
                if muted { rgb(0xFF, 0xFF, 0xFF) } else { COLOR_TEXT },
            )
        }
        _ => (
            if disabled {
                COLOR_PANEL
            } else if pressed {
                COLOR_STOP_BG
            } else {
                COLOR_CTRL_BG
            },
            COLOR_CTRL_BORDER,
            if disabled { COLOR_MUTED_TEXT } else { COLOR_TEXT },
        ),
    };

    let text: String = match id {
        ID_RECORD_BTN => match st.applied.state {
            RecordingUiState::Idle => st.config.labels.record.clone(),
            RecordingUiState::Recording => st.config.labels.stop.clone(),
            RecordingUiState::Stopping => st.config.labels.stopping.clone(),
        },
        ID_SYS_MUTE_BTN => {
            if st.applied.system_muted {
                st.config.labels.muted.clone()
            } else {
                st.config.labels.mute.clone()
            }
        }
        ID_MIC_MUTE_BTN => {
            if st.applied.mic_muted {
                st.config.labels.muted.clone()
            } else {
                st.config.labels.mute.clone()
            }
        }
        ID_BROWSE_BTN => st.config.labels.browse.clone(),
        _ => String::new(),
    };

    let font = if id == ID_RECORD_BTN {
        theme.fonts.bold
    } else {
        theme.fonts.regular
    };
    drop(st);

    draw_rounded_button(dis.hDC, &dis.rcItem, bg, border, text_color, font, &text);
}

fn handle_ctl_color(
    state_cell: &RefCell<WindowAppState>,
    hwnd_ctrl: HWND,
    hdc: HDC,
    msg: u32,
) -> Option<LRESULT> {
    let Ok(st) = state_cell.try_borrow() else {
        return None;
    };
    let theme = st.theme.as_ref()?;
    let is_listbox = msg == WM_CTLCOLORLISTBOX;
    let bg_color = if is_listbox { COLOR_CTRL_BG } else { COLOR_PANEL };
    let brush = if is_listbox {
        theme.brushes.ctrl
    } else {
        theme.brushes.panel
    };

    let text_color = if let Some(c) = st.controls {
        if hwnd_ctrl == c.lbl_status {
            if st
                .applied
                .error_message
                .as_deref()
                .is_some_and(|s| !s.is_empty())
            {
                COLOR_ERROR
            } else if !st.applied.capture_excluded {
                COLOR_WARN
            } else {
                COLOR_MUTED_TEXT
            }
        } else if hwnd_ctrl == c.lbl_free_space
            || hwnd_ctrl == c.lbl_gpu
            || hwnd_ctrl == c.lbl_sys_gain
            || hwnd_ctrl == c.lbl_mic_gain
        {
            COLOR_MUTED_TEXT
        } else {
            COLOR_TEXT
        }
    } else {
        COLOR_TEXT
    };
    drop(st);

    // SAFETY: `hdc` is a valid device context supplied by Win32 `WM_CTLCOLOR*`.
    unsafe {
        SetBkColor(hdc, bg_color);
        SetTextColor(hdc, text_color);
    }
    Some(LRESULT(brush.0 as isize))
}

fn handle_dpi_changed(
    state_cell: &RefCell<WindowAppState>,
    hwnd_main: HWND,
    wparam: WPARAM,
    lparam: LPARAM,
) {
    let new_dpi = (wparam.0 & 0xFFFF) as u32;
    let font_update = if new_dpi > 0 {
        let mut st = state_cell.borrow_mut();
        st.dpi = new_dpi;
        if let Some(theme) = st.theme.as_mut() {
            let _ = theme.rebuild_fonts(new_dpi);
        }
        match (st.controls, st.theme.as_ref()) {
            (Some(c), Some(theme)) => Some((c, theme.fonts)),
            _ => None,
        }
    } else {
        None
    };

    if let Some((c, fonts)) = font_update {
        apply_fonts_with(c, fonts);
    }

    if lparam.0 != 0 {
        // SAFETY: Win32 guarantees `lparam` points to a valid `RECT` during `WM_DPICHANGED`.
        let suggested = unsafe { &*(lparam.0 as *const RECT) };
        // SAFETY: `hwnd_main` is valid and NO `RefCell` borrow is held across `SetWindowPos`.
        unsafe {
            let _ = SetWindowPos(
                hwnd_main,
                None,
                suggested.left,
                suggested.top,
                suggested.right - suggested.left,
                suggested.bottom - suggested.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
    layout_window(state_cell, hwnd_main);
    invalidate_hwnd(hwnd_main);
}

unsafe extern "system" fn main_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        if lparam.0 != 0 {
            // SAFETY: During `WM_NCCREATE`, `lparam` points to a valid `CREATESTRUCTW` whose
            // `lpCreateParams` holds our `Box<RefCell<WindowAppState>>` pointer.
            let cs = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
            let ptr = cs.lpCreateParams as *const RefCell<WindowAppState>;
            if !ptr.is_null() {
                // SAFETY: `ptr` is freshly allocated and exclusively passed to `CreateWindowExW`.
                unsafe {
                    (*ptr).borrow().shared.hwnd_owns_state.store(true, Ordering::Release);
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
                }
            }
        }
        // SAFETY: Delegates standard non-client creation to `DefWindowProcW`.
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }

    // SAFETY: Reads the `RefCell<WindowAppState>` pointer stored in `GWLP_USERDATA`.
    let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut RefCell<WindowAppState>;
    if state_ptr.is_null() {
        // SAFETY: No `WindowAppState` attached yet (or already freed in `WM_NCDESTROY`).
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }

    if msg == WM_NCDESTROY {
        // SAFETY: Clears `GWLP_USERDATA` and reclaims/drops the `Box<RefCell<WindowAppState>>`
        // once all child controls and messages are torn down.
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Box::from_raw(state_ptr));
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
    }

    // SAFETY: `state_ptr` points to the live `Box<RefCell<WindowAppState>>` owned by this HWND
    // until `WM_NCDESTROY` above. We only take short shared/mutable borrows via `RefCell`.
    let state_cell: &RefCell<WindowAppState> = unsafe { &*state_ptr };

    match msg {
        WM_CREATE => LRESULT(0),
        WM_SIZE => {
            layout_window(state_cell, hwnd);
            invalidate_hwnd(hwnd);
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            if let Ok(st) = state_cell.try_borrow() {
                st.handle_get_minmax_info(lparam);
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            handle_dpi_changed(state_cell, hwnd, wparam, lparam);
            LRESULT(0)
        }
        WM_ERASEBKGND => {
            let hdc = HDC(wparam.0 as *mut c_void);
            let paint_info = state_cell.try_borrow().ok().and_then(|st| {
                st.theme
                    .as_ref()
                    .map(|t| (t.brushes, st.panel_rect))
            });
            if let Some((brushes, panel_rect)) = paint_info {
                let mut rc = RECT::default();
                // SAFETY: `hwnd` and `hdc` are valid during `WM_ERASEBKGND`, and NO `RefCell` borrow is held.
                unsafe {
                    let _ = GetClientRect(hwnd, &mut rc);
                    FillRect(hdc, &rc, brushes.bg);
                    if panel_rect.right > panel_rect.left {
                        FillRect(hdc, &panel_rect, brushes.panel);
                        let border_brush = CreateSolidBrush(COLOR_CTRL_BORDER);
                        FrameRect(hdc, &panel_rect, border_brush);
                        let _ = DeleteObject(HGDIOBJ(border_brush.0));
                    }
                }
                return LRESULT(1);
            }
            // SAFETY: Fallback erase to `DefWindowProcW` before theme initialization.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN | WM_CTLCOLORLISTBOX => {
            let hdc = HDC(wparam.0 as *mut c_void);
            let ctrl = HWND(lparam.0 as *mut c_void);
            if let Some(res) = handle_ctl_color(state_cell, ctrl, hdc, msg) {
                res
            } else {
                // SAFETY: Fallback to `DefWindowProcW` if theme is uninitialized or busy.
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
        WM_DRAWITEM => {
            if lparam.0 != 0 {
                // SAFETY: Win32 guarantees `lparam` points to `DRAWITEMSTRUCT` during `WM_DRAWITEM`.
                let dis = unsafe { &*(lparam.0 as *const DRAWITEMSTRUCT) };
                handle_draw_item(state_cell, dis);
                return LRESULT(1);
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            handle_command(state_cell, hwnd, wparam);
            LRESULT(0)
        }
        WM_HSCROLL => {
            handle_hscroll(state_cell, wparam, lparam);
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_PREVIEW_ID {
                handle_timer(state_cell);
            }
            LRESULT(0)
        }
        WM_APP_SNAPSHOT => {
            handle_app_snapshot(state_cell);
            LRESULT(0)
        }
        WM_CLOSE => {
            let tx = state_cell.borrow().cmd_tx.clone();
            let _ = tx.send(UiCommand::CloseRequested);
            // SAFETY: `hwnd` is valid and NO `RefCell` borrow is held across `DestroyWindow`.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            let (suppress_quit, renderer, _controls, theme) = {
                let mut st = state_cell.borrow_mut();
                st.destroying = true;
                // Atomically store 0 BEFORE PostQuitMessage so background callers become safe no-ops.
                st.shared.hwnd.store(0, Ordering::Release);
                (
                    st.suppress_post_quit,
                    st.renderer.take(),
                    st.controls.take(),
                    st.theme.take(),
                )
            };
            drop(renderer);
            drop(theme);
            // SAFETY: Stops the preview timer; NO `RefCell` borrow is held.
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_PREVIEW_ID);
            }
            if !suppress_quit {
                // SAFETY: Posts quit message to terminate the UI `GetMessageW` loop.
                unsafe {
                    PostQuitMessage(0);
                }
            }
            LRESULT(0)
        }
        _ => {
            // SAFETY: Delegates unhandled messages to `DefWindowProcW`.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

unsafe extern "system" fn preview_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            // SAFETY: `hwnd` is a valid child window receiving `WM_PAINT`.
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            // SAFETY: `GWLP_USERDATA` is `1` once DXGI has presented at least one frame.
            let has_dxgi_surface = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } != 0;
            if !has_dxgi_surface {
                let mut rc = RECT::default();
                // SAFETY: `hwnd` is valid; fills dark background before the first DXGI frame.
                unsafe {
                    let _ = GetClientRect(hwnd, &mut rc);
                    let brush = CreateSolidBrush(COLOR_BG);
                    FillRect(hdc, &rc, brush);
                    let _ = DeleteObject(HGDIOBJ(brush.0));
                }
            }
            // SAFETY: Balances `BeginPaint` above.
            unsafe {
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        _ => {
            // SAFETY: Delegates all other child window messages to `DefWindowProcW`.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

unsafe extern "system" fn vu_meter_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            // SAFETY: `hwnd` is a valid VU meter child window receiving `WM_PAINT`.
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            // SAFETY: `GWLP_USERDATA` holds two packed `u16` peak values.
            let packed = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
            let (left, right) = unpack_vu_peaks(packed);

            let mut rc = RECT::default();
            // SAFETY: `hwnd` is valid; retrieves client rectangle.
            unsafe {
                let _ = GetClientRect(hwnd, &mut rc);
            }
            let w = (rc.right - rc.left).max(1);
            let h = (rc.bottom - rc.top).max(1);

            // Double-buffered GDI paint.
            // SAFETY: `hdc`, `mem_dc`, and `bmp` are valid GDI handles paired with `DeleteObject`/`DeleteDC`/`EndPaint`.
            unsafe {
                let mem_dc = CreateCompatibleDC(Some(hdc));
                let bmp = CreateCompatibleBitmap(hdc, w, h);
                let old_bmp = SelectObject(mem_dc, HGDIOBJ(bmp.0));

                let full = RECT {
                    left: 0,
                    top: 0,
                    right: w,
                    bottom: h,
                };
                let bg = CreateSolidBrush(COLOR_METER_BG);
                FillRect(mem_dc, &full, bg);
                let _ = DeleteObject(HGDIOBJ(bg.0));

                let border = CreateSolidBrush(COLOR_CTRL_BORDER);
                FrameRect(mem_dc, &full, border);
                let _ = DeleteObject(HGDIOBJ(border.0));

                let inner_w = (w - 4).max(1);
                let half_h = ((h - 5) / 2).max(2);
                draw_vu_bar(mem_dc, 2, 2, inner_w, half_h, left);
                draw_vu_bar(mem_dc, 2, 3 + half_h, inner_w, half_h, right);

                let _ = BitBlt(hdc, 0, 0, w, h, Some(mem_dc), 0, 0, SRCCOPY);
                SelectObject(mem_dc, old_bmp);
                let _ = DeleteObject(HGDIOBJ(bmp.0));
                let _ = DeleteDC(mem_dc);
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        _ => {
            // SAFETY: Delegates unhandled VU meter messages to `DefWindowProcW`.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

/// SAFETY helper called inside `vu_meter_wnd_proc`'s `WM_PAINT` with a valid `HDC`.
unsafe fn draw_vu_bar(hdc: HDC, x: i32, y: i32, max_w: i32, h: i32, level: f32) {
    let norm = amplitude_to_meter_norm(level);
    let fill_w = ((max_w as f32) * norm).round() as i32;
    if fill_w <= 0 {
        return;
    }
    let green_end = ((max_w as f32) * 0.70).round() as i32;
    let yellow_end = ((max_w as f32) * 0.90).round() as i32;

    let g_w = fill_w.min(green_end);
    if g_w > 0 {
        let rc = RECT {
            left: x,
            top: y,
            right: x + g_w,
            bottom: y + h,
        };
        // SAFETY: `hdc` is valid and `brush` is deleted immediately after `FillRect`.
        unsafe {
            let brush = CreateSolidBrush(COLOR_METER_GREEN);
            FillRect(hdc, &rc, brush);
            let _ = DeleteObject(HGDIOBJ(brush.0));
        }
    }
    if fill_w > green_end {
        let y_w = fill_w.min(yellow_end) - green_end;
        if y_w > 0 {
            let rc = RECT {
                left: x + green_end,
                top: y,
                right: x + green_end + y_w,
                bottom: y + h,
            };
            // SAFETY: `hdc` is valid and `brush` is deleted immediately after `FillRect`.
            unsafe {
                let brush = CreateSolidBrush(COLOR_METER_YELLOW);
                FillRect(hdc, &rc, brush);
                let _ = DeleteObject(HGDIOBJ(brush.0));
            }
        }
    }
    if fill_w > yellow_end {
        let r_w = fill_w - yellow_end;
        if r_w > 0 {
            let rc = RECT {
                left: x + yellow_end,
                top: y,
                right: x + yellow_end + r_w,
                bottom: y + h,
            };
            // SAFETY: `hdc` is valid and `brush` is deleted immediately after `FillRect`.
            unsafe {
                let brush = CreateSolidBrush(COLOR_METER_RED);
                FillRect(hdc, &rc, brush);
                let _ = DeleteObject(HGDIOBJ(brush.0));
            }
        }
    }
}

fn draw_rounded_button(
    hdc: HDC,
    rc: &RECT,
    bg: COLORREF,
    border: COLORREF,
    text_color: COLORREF,
    font: HFONT,
    text: &str,
) {
    let mut text_wide = to_wide(text);
    let text_len = text_wide.len().saturating_sub(1);
    // SAFETY: `hdc` is a valid DC from `DRAWITEMSTRUCT`; all created GDI objects are
    // restored and deleted before returning.
    unsafe {
        let parent_brush = CreateSolidBrush(COLOR_PANEL);
        FillRect(hdc, rc, parent_brush);
        let _ = DeleteObject(HGDIOBJ(parent_brush.0));

        let fill_brush = CreateSolidBrush(bg);
        let pen: HPEN = CreatePen(PS_SOLID, 1, border);
        let old_brush = SelectObject(hdc, HGDIOBJ(fill_brush.0));
        let old_pen = SelectObject(hdc, HGDIOBJ(pen.0));
        let _ = RoundRect(hdc, rc.left, rc.top, rc.right, rc.bottom, 8, 8);
        SelectObject(hdc, old_brush);
        SelectObject(hdc, old_pen);
        let _ = DeleteObject(HGDIOBJ(fill_brush.0));
        let _ = DeleteObject(HGDIOBJ(pen.0));

        let old_font = SelectObject(hdc, HGDIOBJ(font.0));
        let old_bk = SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, text_color);
        let mut draw_rc = *rc;
        let _ = DrawTextW(
            hdc,
            &mut text_wide[..text_len],
            &mut draw_rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        if old_bk > 0 {
            SetBkMode(hdc, BACKGROUND_MODE(old_bk as u32));
        }
        SelectObject(hdc, old_font);
    }
}

fn create_child(
    class: PCWSTR,
    text: &str,
    style: windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE,
    id: usize,
    parent: HWND,
    hinstance: HINSTANCE,
) -> Result<HWND, String> {
    let text_wide = to_wide(text);
    // SAFETY: `class` and `text_wide` are NUL-terminated; `parent` is a valid owner window.
    unsafe {
        CreateWindowExW(
            Default::default(),
            class,
            PCWSTR(text_wide.as_ptr()),
            style,
            0,
            0,
            10,
            10,
            Some(parent),
            Some(HMENU(id as *mut c_void)),
            Some(hinstance),
            None,
        )
    }
    .map_err(|e| format!("CreateWindowExW(child id={id}) failed: {e}"))
}

fn create_static(text: &str, parent: HWND, hinstance: HINSTANCE) -> Result<HWND, String> {
    create_child(w!("STATIC"), text, WS_CHILD | WS_VISIBLE, 0, parent, hinstance)
}

fn create_ellipsis_static(text: &str, parent: HWND, hinstance: HINSTANCE) -> Result<HWND, String> {
    // SS_ENDELLIPSIS = 0x4000
    let style = WS_CHILD
        | WS_VISIBLE
        | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(0x4000);
    create_child(w!("STATIC"), text, style, 0, parent, hinstance)
}

fn create_path_static(text: &str, parent: HWND, hinstance: HINSTANCE) -> Result<HWND, String> {
    // SS_PATHELLIPSIS = 0x8000, SS_CENTERIMAGE = 0x0200
    let style = WS_CHILD
        | WS_VISIBLE
        | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(0x8000 | 0x0200);
    create_child(w!("STATIC"), text, style, 0, parent, hinstance)
}

fn create_combo(id: usize, parent: HWND, hinstance: HINSTANCE) -> Result<HWND, String> {
    let style = WS_CHILD
        | WS_VISIBLE
        | WS_TABSTOP
        | WS_VSCROLL
        | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(
            (CBS_DROPDOWNLIST | CBS_HASSTRINGS) as u32,
        );
    create_child(w!("COMBOBOX"), "", style, id, parent, hinstance)
}

fn create_owner_button(
    id: usize,
    text: &str,
    parent: HWND,
    hinstance: HINSTANCE,
) -> Result<HWND, String> {
    let style = WS_CHILD
        | WS_VISIBLE
        | WS_TABSTOP
        | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(BS_OWNERDRAW as u32);
    create_child(w!("BUTTON"), text, style, id, parent, hinstance)
}

fn create_trackbar(id: usize, parent: HWND, hinstance: HINSTANCE) -> Result<HWND, String> {
    // TBS_HORZ = 0x0, TBS_NOTICKS = 0x0010
    let style = WS_CHILD
        | WS_VISIBLE
        | WS_TABSTOP
        | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(0x0010);
    create_child(TRACKBAR_CLASSW, "", style, id, parent, hinstance)
}

fn set_font(hwnd: HWND, font: HFONT) {
    const WM_SETFONT: u32 = 0x0030;
    // SAFETY: `hwnd` is a valid control and `font` remains valid until window teardown.
    unsafe {
        let _ = SendMessageW(hwnd, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
    }
}

fn move_window(hwnd: HWND, x: i32, y: i32, w: i32, h: i32) {
    // SAFETY: `hwnd` is a valid child window; clamps sizes to >= 1.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            x,
            y,
            w.max(1),
            h.max(1),
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

fn client_size(hwnd: HWND) -> (i32, i32) {
    let mut rc = RECT::default();
    // SAFETY: `hwnd` is valid and `rc` is stack-allocated output.
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    ((rc.right - rc.left).max(1), (rc.bottom - rc.top).max(1))
}

fn enable_hwnd(hwnd: HWND, enabled: bool) {
    // SAFETY: `hwnd` is a valid child control window.
    unsafe {
        let _ = EnableWindow(hwnd, enabled);
    }
}

fn invalidate_hwnd(hwnd: HWND) {
    // SAFETY: `hwnd` is a valid window handle.
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

fn set_window_text(hwnd: HWND, text: &str) {
    let wide = to_wide(text);
    // SAFETY: `hwnd` is valid and `wide` is NUL-terminated.
    unsafe {
        let _ = SetWindowTextW(hwnd, PCWSTR(wide.as_ptr()));
    }
}

fn rebuild_display_combo(hwnd: HWND, displays: &[DisplayInfo], selected_index: u32) {
    // SAFETY: `hwnd` is a valid `COMBOBOX` control.
    unsafe {
        let _ = SendMessageW(hwnd, CB_RESETCONTENT, None, None);
    }
    for d in displays {
        let short_name = d.name.trim_start_matches("\\\\.\\");
        let label = format!("{short_name} ({}x{})", d.width, d.height);
        combo_add_string(hwnd, &label);
    }
    if !displays.is_empty() {
        let idx = find_display_combo_index(displays, selected_index);
        combo_set_cursel(hwnd, idx);
    }
}

fn rebuild_audio_combo(
    hwnd: HWND,
    first_label: &str,
    devices: &[AudioDeviceInfo],
    selected_id: Option<&str>,
) {
    // SAFETY: `hwnd` is a valid `COMBOBOX` control.
    unsafe {
        let _ = SendMessageW(hwnd, CB_RESETCONTENT, None, None);
    }
    combo_add_string(hwnd, first_label);
    for dev in devices {
        combo_add_string(hwnd, &dev.name);
    }
    let idx = find_audio_combo_index(devices, selected_id);
    combo_set_cursel(hwnd, idx);
}

fn combo_add_string(hwnd: HWND, text: &str) {
    let wide = to_wide(text);
    // SAFETY: `hwnd` is a `COMBOBOX` and `wide` is a NUL-terminated UTF-16 string valid for the synchronous `SendMessageW`.
    unsafe {
        let _ = SendMessageW(
            hwnd,
            CB_ADDSTRING,
            None,
            Some(LPARAM(wide.as_ptr() as isize)),
        );
    }
}

fn combo_set_cursel(hwnd: HWND, idx: usize) {
    // SAFETY: `hwnd` is a `COMBOBOX`.
    unsafe {
        let _ = SendMessageW(hwnd, CB_SETCURSEL, Some(WPARAM(idx)), None);
    }
}

fn combo_get_cursel(hwnd: HWND) -> Option<usize> {
    // SAFETY: `hwnd` is a `COMBOBOX`; returns `-1` (`CB_ERR`) when no selection.
    let res = unsafe { SendMessageW(hwnd, CB_GETCURSEL, None, None) };
    if res.0 < 0 { None } else { Some(res.0 as usize) }
}

fn set_trackbar_range_and_pos(hwnd: HWND, pos: i32) {
    // MAKELONG(0, 200) = (200 << 16) | 0
    let range = 200isize << 16;
    // SAFETY: `hwnd` is a `TRACKBAR_CLASSW` control.
    unsafe {
        let _ = SendMessageW(hwnd, TBM_SETRANGE, Some(WPARAM(1)), Some(LPARAM(range)));
        let _ = SendMessageW(hwnd, TBM_SETTICFREQ, Some(WPARAM(50)), None);
        let _ = SendMessageW(
            hwnd,
            TBM_SETPOS,
            Some(WPARAM(1)),
            Some(LPARAM(pos.clamp(0, 200) as isize)),
        );
    }
}

fn set_trackbar_pos(hwnd: HWND, pos: i32) {
    // SAFETY: `hwnd` is a `TRACKBAR_CLASSW` control.
    unsafe {
        let _ = SendMessageW(
            hwnd,
            TBM_SETPOS,
            Some(WPARAM(1)),
            Some(LPARAM(pos.clamp(0, 200) as isize)),
        );
    }
}

fn get_trackbar_pos(hwnd: HWND) -> i32 {
    // SAFETY: `hwnd` is a `TRACKBAR_CLASSW` control.
    let res = unsafe { SendMessageW(hwnd, TBM_GETPOS, None, None) };
    res.0 as i32
}

fn set_vu_packed(hwnd: HWND, packed: isize) {
    // SAFETY: Stores packed quantized peak levels into `GWLP_USERDATA` of the VU meter HWND.
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, packed);
    }
    invalidate_hwnd(hwnd);
}

struct StaComGuard(bool);

impl StaComGuard {
    fn enter() -> Result<Self, String> {
        // SAFETY: Initializes COM in apartment-threaded mode on the UI thread for `IFileOpenDialog`.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_ok() {
            Ok(Self(true))
        } else if hr == RPC_E_CHANGED_MODE {
            // Already initialized on this thread in a different concurrency model; do not call CoUninitialize.
            Ok(Self(false))
        } else {
            Err(format!("CoInitializeEx(APARTMENTTHREADED) failed: {hr:?}"))
        }
    }
}

impl Drop for StaComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: Balances `CoInitializeEx` when this guard initialized COM.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

fn pick_folder_dialog(owner: HWND) -> Option<String> {
    let _com = StaComGuard::enter().ok()?;
    // SAFETY: COM is initialized; instantiates standard Windows `FileOpenDialog`.
    let dialog: IFileOpenDialog =
        unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) }.ok()?;

    // SAFETY: `dialog` is a valid `IFileOpenDialog` interface.
    let opts = unsafe { dialog.GetOptions() }.ok()?;
    // SAFETY: Sets folder picker + filesystem-only flags.
    unsafe { dialog.SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM) }.ok()?;

    // SAFETY: `owner` is a valid top-level window; blocks modally on UI thread only.
    if unsafe { dialog.Show(Some(owner)) }.is_err() {
        return None;
    }

    // SAFETY: `dialog.Show` succeeded; retrieves selected `IShellItem`.
    let item: IShellItem = unsafe { dialog.GetResult() }.ok()?;
    // SAFETY: `item` is valid; returns CoTaskMem-allocated UTF-16 path.
    let pwstr = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }.ok()?;
    // SAFETY: `pwstr` is a NUL-terminated UTF-16 path returned by `GetDisplayName`.
    let parsed = unsafe { pwstr.to_string() }.ok();
    // SAFETY: Frees CoTaskMem buffer allocated by `GetDisplayName`.
    unsafe {
        CoTaskMemFree(Some(pwstr.0 as *const c_void));
    }
    parsed.filter(|s| !s.is_empty())
}

// Pure helper functions (tested below)

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn scale_dip(dip: i32, dpi: u32) -> i32 {
    ((dip as i64 * dpi.max(96) as i64 + 48) / 96) as i32
}

fn gain_to_slider(gain: f32) -> i32 {
    if !gain.is_finite() {
        return 100;
    }
    (gain.clamp(0.0, 2.0) * 100.0).round() as i32
}

fn slider_to_gain(pos: i32) -> f32 {
    (pos.clamp(0, 200) as f32) / 100.0
}

fn format_gain_pct(gain: f32) -> String {
    format!("{}%", gain_to_slider(gain))
}

fn find_display_combo_index(displays: &[DisplayInfo], selected_index: u32) -> usize {
    displays
        .iter()
        .position(|d| d.index == selected_index)
        .unwrap_or(0)
}

fn find_audio_combo_index(devices: &[AudioDeviceInfo], selected_id: Option<&str>) -> usize {
    let Some(id) = selected_id else {
        return 0;
    };
    devices
        .iter()
        .position(|d| d.id == id)
        .map_or(0, |i| i + 1)
}

fn format_elapsed(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

fn format_telemetry(snap: &UiSnapshot) -> String {
    let mb = (snap.bytes_written as f64) / (1024.0 * 1024.0);
    let fps = if snap.fps.is_finite() {
        snap.fps.max(0.0)
    } else {
        0.0
    };
    format!("{}  |  {mb:.1} MB  |  {fps:.1} fps", format_elapsed(snap.elapsed_secs))
}

fn format_free_space(label: &str, bytes: Option<u64>) -> String {
    match bytes {
        Some(b) => {
            let gb = (b as f64) / (1024.0 * 1024.0 * 1024.0);
            format!("{label}: {gb:.1} GB")
        }
        None => format!("{label}: --"),
    }
}

fn amplitude_to_meter_norm(amp: f32) -> f32 {
    if !amp.is_finite() || amp <= 1e-4 {
        return 0.0;
    }
    let db = 20.0 * amp.abs().log10();
    ((db + 60.0) / 60.0).clamp(0.0, 1.0)
}

fn pack_vu_peaks(peaks: [f32; 2]) -> isize {
    let l = (peaks[0].clamp(0.0, 1.0) * 65535.0).round() as u16;
    let r = (peaks[1].clamp(0.0, 1.0) * 65535.0).round() as u16;
    ((r as usize) << 16 | (l as usize)) as isize
}

fn unpack_vu_peaks(packed: isize) -> (f32, f32) {
    let raw = packed as usize;
    let l = (raw & 0xFFFF) as f32 / 65535.0;
    let r = ((raw >> 16) & 0xFFFF) as f32 / 65535.0;
    (l, r)
}

/// Devuelve `true` si la(s) ventana(s) principal(es) del proceso actual están
/// minimizadas o sin área visible (usado para suspender el readback del preview
/// en GPUI y mantener 100 % del pipeline de grabación en VRAM).
pub fn is_process_window_minimized_or_hidden() -> bool {
    struct EnumState {
        pid: u32,
        any_visible_normal: bool,
        any_iconic: bool,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        // SAFETY: `lparam` apunta a `EnumState` vivo en el stack del hilo que invocó `EnumWindows`.
        let state = unsafe { &mut *(lparam.0 as *mut EnumState) };
        let mut win_pid = 0u32;
        // SAFETY: `hwnd` es un handle válido entregado por `EnumWindows` y `win_pid` es memoria escribible.
        unsafe {
            let _ = GetWindowThreadProcessId(hwnd, Some(&mut win_pid));
        }
        if win_pid != state.pid {
            return true.into();
        }
        // Ignoramos ventanas secundarias (popups/tooltips con owner).
        // SAFETY: `hwnd` es un handle válido de ventana top-level del proceso actual.
        let owner = unsafe { GetWindow(hwnd, GW_OWNER) };
        if owner.is_ok_and(|o| !o.0.is_null()) {
            return true.into();
        }
        // SAFETY: `IsIconic` consulta el estado minimizado del `hwnd` válido.
        if unsafe { IsIconic(hwnd) }.as_bool() {
            state.any_iconic = true;
            return true.into();
        }
        // SAFETY: `IsWindowVisible` opera sobre el `hwnd` válido.
        if unsafe { IsWindowVisible(hwnd) }.as_bool() {
            let mut rect = RECT::default();
            // SAFETY: `hwnd` es un handle válido y `rect` es memoria escribible de salida.
            if unsafe { GetClientRect(hwnd, &mut rect) }.is_ok()
                && (rect.right - rect.left) > 1
                && (rect.bottom - rect.top) > 1
            {
                state.any_visible_normal = true;
            }
        }
        true.into()
    }

    // SAFETY: `GetCurrentProcessId` no tiene precondiciones.
    let pid = unsafe { GetCurrentProcessId() };
    let mut state = EnumState {
        pid,
        any_visible_normal: false,
        any_iconic: false,
    };
    let lparam = LPARAM((&mut state as *mut EnumState) as isize);
    // SAFETY: `enum_proc` es un callback `extern "system"` válido y `state` permanece vivo hasta que `EnumWindows` retorna.
    let _ = unsafe { EnumWindows(Some(enum_proc), lparam) };
    !state.any_visible_normal && state.any_iconic
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::devices::AudioFlow;

    fn sample_snapshot() -> UiSnapshot {
        UiSnapshot {
            state: RecordingUiState::Idle,
            gpu_name: "Test GPU".to_string(),
            displays: vec![DisplayInfo {
                index: 0,
                name: "\\\\.\\DISPLAY1".to_string(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                attached_to_desktop: true,
                primary: true,
            }],
            selected_display_index: 0,
            system_devices: vec![AudioDeviceInfo {
                id: "sys-1".to_string(),
                name: "Speakers".to_string(),
                flow: AudioFlow::Output,
                is_default: true,
            }],
            selected_system_id: None,
            system_muted: false,
            system_gain: 1.0,
            mic_devices: vec![AudioDeviceInfo {
                id: "mic-1".to_string(),
                name: "USB Mic".to_string(),
                flow: AudioFlow::Input,
                is_default: true,
            }],
            selected_mic_id: None,
            mic_muted: false,
            mic_gain: 1.0,
            output_dir: "C:\\Videos".to_string(),
            free_space_bytes: Some(10 * 1024 * 1024 * 1024),
            peaks: MixerPeaks::default(),
            elapsed_secs: 0,
            bytes_written: 0,
            fps: 0.0,
            capture_excluded: true,
            status_message: None,
            error_message: None,
        }
    }

    #[test]
    fn window_handle_zero_hwnd_is_safe_noop() {
        let shared = Arc::new(SharedWindowState {
            snapshot: Mutex::new(sample_snapshot()),
            hwnd: AtomicIsize::new(0),
            wake_pending: AtomicBool::new(false),
            capture_excluded: AtomicBool::new(true),
            hwnd_owns_state: AtomicBool::new(false),
        });
        let handle = WindowHandle { inner: shared };

        assert!(handle.is_capture_excluded());
        let mut updated = sample_snapshot();
        updated.elapsed_secs = 42;
        handle.update_snapshot(updated);
        handle.request_close();

        assert!(!handle.inner.wake_pending.load(Ordering::Acquire));
        assert_eq!(
            handle
                .inner
                .snapshot
                .lock()
                .expect("snapshot lock")
                .elapsed_secs,
            42
        );
    }

    #[test]
    fn dpi_scaling_and_gain_conversions() {
        assert_eq!(scale_dip(960, 96), 960);
        assert_eq!(scale_dip(960, 144), 1440);
        assert_eq!(scale_dip(600, 192), 1200);

        assert_eq!(gain_to_slider(0.0), 0);
        assert_eq!(gain_to_slider(1.0), 100);
        assert_eq!(gain_to_slider(2.0), 200);
        assert_eq!(gain_to_slider(5.0), 200);
        assert_eq!(gain_to_slider(f32::NAN), 100);
        assert!((slider_to_gain(150) - 1.5).abs() < 1e-6);
    }

    #[test]
    fn formatting_and_combo_lookup_helpers() {
        assert_eq!(format_elapsed(0), "00:00:00");
        assert_eq!(format_elapsed(3661), "01:01:01");

        let mut snap = sample_snapshot();
        snap.elapsed_secs = 65;
        snap.bytes_written = 5 * 1024 * 1024;
        snap.fps = 29.97;
        assert_eq!(format_telemetry(&snap), "00:01:05  |  5.0 MB  |  30.0 fps");

        assert_eq!(
            format_free_space("Free", Some(5 * 1024 * 1024 * 1024)),
            "Free: 5.0 GB"
        );
        assert_eq!(format_free_space("Free", None), "Free: --");

        assert_eq!(find_audio_combo_index(&snap.mic_devices, None), 0);
        assert_eq!(find_audio_combo_index(&snap.mic_devices, Some("mic-1")), 1);
        assert_eq!(find_audio_combo_index(&snap.mic_devices, Some("missing")), 0);
    }

    #[test]
    fn vu_peak_packing_roundtrips_and_meter_scales() {
        let packed = pack_vu_peaks([0.25, 0.75]);
        let (l, r) = unpack_vu_peaks(packed);
        assert!((l - 0.25).abs() < 1e-4);
        assert!((r - 0.75).abs() < 1e-4);

        assert_eq!(amplitude_to_meter_norm(0.0), 0.0);
        assert_eq!(amplitude_to_meter_norm(f32::NAN), 0.0);
        assert!(amplitude_to_meter_norm(0.5) > 0.8);
        assert_eq!(amplitude_to_meter_norm(1.0), 1.0);
    }
}
