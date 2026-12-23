// SPDX-License-Identifier: GPL-3.0-only
//! Global Win32 hotkeys (`RegisterHotKey` / `UnregisterHotKey`) on a dedicated
//! message-loop thread, plus non-blocking confirmation feedback tones.
//!
//! Works even while fullscreen games (e.g. Valorant) have input focus, without
//! requiring Alt+Tab.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Diagnostics::Debug::Beep;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
    UnregisterHotKey, VK_ADD, VK_BACK, VK_DELETE, VK_DOWN, VK_END, VK_F1, VK_F2, VK_F3, VK_F4,
    VK_F5, VK_F6, VK_F7, VK_F8, VK_F9, VK_F10, VK_F11, VK_F12, VK_HOME, VK_INSERT, VK_LEFT,
    VK_NEXT, VK_NUMPAD0, VK_NUMPAD1, VK_NUMPAD2, VK_NUMPAD3, VK_NUMPAD4, VK_NUMPAD5, VK_NUMPAD6,
    VK_NUMPAD7, VK_NUMPAD8, VK_NUMPAD9, VK_OEM_1, VK_OEM_2, VK_OEM_3, VK_OEM_4, VK_OEM_6,
    VK_OEM_COMMA, VK_OEM_MINUS, VK_OEM_PERIOD, VK_OEM_PLUS, VK_PAUSE, VK_PRIOR, VK_RETURN,
    VK_RIGHT, VK_SPACE, VK_SUBTRACT, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, WM_APP, WM_HOTKEY, WM_QUIT,
};

const WM_UPDATE_HOTKEYS: u32 = WM_APP + 1;

/// Actions that can be bound to global Win32 hotkeys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HotkeyAction {
    SaveReplay = 1,
    ToggleRecording = 2,
    ToggleMicMute = 3,
    ToggleStreaming = 4,
}

impl HotkeyAction {
    pub const ALL: [Self; 4] = [
        Self::SaveReplay,
        Self::ToggleRecording,
        Self::ToggleMicMute,
        Self::ToggleStreaming,
    ];

    pub const fn id(self) -> i32 {
        self as i32
    }

    pub const fn from_id(id: i32) -> Option<Self> {
        match id {
            1 => Some(Self::SaveReplay),
            2 => Some(Self::ToggleRecording),
            3 => Some(Self::ToggleMicMute),
            4 => Some(Self::ToggleStreaming),
            _ => None,
        }
    }
}

/// Modifier flags for a global hotkey.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct HotkeyModifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
}

impl HotkeyModifiers {
    pub const fn any(self) -> bool {
        self.ctrl || self.alt || self.shift || self.win
    }

    fn to_win32(self) -> HOT_KEY_MODIFIERS {
        let mut flags = MOD_NOREPEAT;
        if self.ctrl {
            flags |= MOD_CONTROL;
        }
        if self.alt {
            flags |= MOD_ALT;
        }
        if self.shift {
            flags |= MOD_SHIFT;
        }
        if self.win {
            flags |= MOD_WIN;
        }
        flags
    }
}

/// Parsed Win32 hotkey combination.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HotkeyCombo {
    pub modifiers: HotkeyModifiers,
    pub vk: u32,
}

impl HotkeyCombo {
    /// Parses a human-readable hotkey string such as `"Alt+F10"` or `"Ctrl+Shift+M"`.
    /// An empty or whitespace-only string returns `Ok(None)`.
    pub fn parse(raw: &str) -> Result<Option<Self>, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }

        let mut modifiers = HotkeyModifiers::default();
        let mut main_vk: Option<u32> = None;

        for part in trimmed.split('+').map(str::trim).filter(|s| !s.is_empty()) {
            let lower = part.to_ascii_lowercase();
            match lower.as_str() {
                "ctrl" | "control" => modifiers.ctrl = true,
                "alt" | "menu" => modifiers.alt = true,
                "shift" => modifiers.shift = true,
                "win" | "super" | "meta" | "cmd" => modifiers.win = true,
                _ => {
                    if main_vk.is_some() {
                        return Err(format!("Multiple main keys in hotkey '{trimmed}'"));
                    }
                    let vk = key_name_to_vk(&lower)
                        .ok_or_else(|| format!("Unsupported key '{part}' in hotkey '{trimmed}'"))?;
                    main_vk = Some(vk);
                }
            }
        }

        let vk = main_vk.ok_or_else(|| format!("Missing main key in hotkey '{trimmed}'"))?;
        if !modifiers.any() && !is_allowed_without_modifiers(vk) {
            return Err(format!(
                "Hotkey '{trimmed}' requires a modifier (Ctrl, Alt, Shift, or Win)"
            ));
        }

        Ok(Some(Self { modifiers, vk }))
    }

    /// Formats the hotkey in canonical human-readable form (e.g. `"Ctrl+Shift+M"`).
    pub fn format(self) -> String {
        let mut parts: Vec<&'static str> = Vec::with_capacity(5);
        if self.modifiers.ctrl {
            parts.push("Ctrl");
        }
        if self.modifiers.alt {
            parts.push("Alt");
        }
        if self.modifiers.shift {
            parts.push("Shift");
        }
        if self.modifiers.win {
            parts.push("Win");
        }
        let key_owned;
        let key_str: &str = match vk_to_key_name(self.vk) {
            Some(static_name) => static_name,
            None => {
                key_owned = format!("VK_{:02X}", self.vk);
                &key_owned
            }
        };
        if parts.is_empty() {
            key_str.to_string()
        } else {
            format!("{}+{}", parts.join("+"), key_str)
        }
    }
}

/// Converts a UI keystroke (modifiers + key name such as `"f10"`, `"m"`, `"pageup"`)
/// into a canonical hotkey string (e.g. `"Alt+F10"`).
pub fn format_keystroke_combo(
    ctrl: bool,
    alt: bool,
    shift: bool,
    win: bool,
    key: &str,
) -> Result<String, String> {
    let lower = key.trim().to_ascii_lowercase();
    let vk = key_name_to_vk(&lower).ok_or_else(|| format!("Unsupported key '{key}'"))?;
    let modifiers = HotkeyModifiers {
        ctrl,
        alt,
        shift,
        win,
    };
    if !modifiers.any() && !is_allowed_without_modifiers(vk) {
        return Err("Requires a modifier (Ctrl, Alt, Shift, or Win)".to_string());
    }
    Ok(HotkeyCombo { modifiers, vk }.format())
}

fn is_allowed_without_modifiers(vk: u32) -> bool {
    let f1 = u32::from(VK_F1.0);
    let f12 = u32::from(VK_F12.0);
    (f1..=f12).contains(&vk)
        || vk == u32::from(VK_PAUSE.0)
        || vk == u32::from(VK_INSERT.0)
        || vk == u32::from(VK_HOME.0)
        || vk == u32::from(VK_END.0)
        || vk == u32::from(VK_PRIOR.0)
        || vk == u32::from(VK_NEXT.0)
}

fn key_name_to_vk(lower: &str) -> Option<u32> {
    // Single ASCII letter or digit
    if lower.len() == 1 {
        let b = lower.as_bytes()[0];
        if b.is_ascii_lowercase() {
            return Some(u32::from(b.to_ascii_uppercase()));
        }
        if b.is_ascii_digit() {
            return Some(u32::from(b));
        }
        return match b {
            b'-' => Some(u32::from(VK_OEM_MINUS.0)),
            b'=' => Some(u32::from(VK_OEM_PLUS.0)),
            b'[' => Some(u32::from(VK_OEM_4.0)),
            b']' => Some(u32::from(VK_OEM_6.0)),
            b';' => Some(u32::from(VK_OEM_1.0)),
            b',' => Some(u32::from(VK_OEM_COMMA.0)),
            b'.' => Some(u32::from(VK_OEM_PERIOD.0)),
            b'/' => Some(u32::from(VK_OEM_2.0)),
            b'`' => Some(u32::from(VK_OEM_3.0)),
            _ => None,
        };
    }

    let vk = match lower {
        "f1" => VK_F1,
        "f2" => VK_F2,
        "f3" => VK_F3,
        "f4" => VK_F4,
        "f5" => VK_F5,
        "f6" => VK_F6,
        "f7" => VK_F7,
        "f8" => VK_F8,
        "f9" => VK_F9,
        "f10" => VK_F10,
        "f11" => VK_F11,
        "f12" => VK_F12,
        "insert" | "ins" => VK_INSERT,
        "delete" | "del" => VK_DELETE,
        "home" => VK_HOME,
        "end" => VK_END,
        "pageup" | "pgup" | "page_up" => VK_PRIOR,
        "pagedown" | "pgdn" | "page_down" => VK_NEXT,
        "pause" | "break" => VK_PAUSE,
        "space" => VK_SPACE,
        "tab" => VK_TAB,
        "enter" | "return" => VK_RETURN,
        "backspace" => VK_BACK,
        "up" => VK_UP,
        "down" => VK_DOWN,
        "left" => VK_LEFT,
        "right" => VK_RIGHT,
        "num0" | "numpad0" => VK_NUMPAD0,
        "num1" | "numpad1" => VK_NUMPAD1,
        "num2" | "numpad2" => VK_NUMPAD2,
        "num3" | "numpad3" => VK_NUMPAD3,
        "num4" | "numpad4" => VK_NUMPAD4,
        "num5" | "numpad5" => VK_NUMPAD5,
        "num6" | "numpad6" => VK_NUMPAD6,
        "num7" | "numpad7" => VK_NUMPAD7,
        "num8" | "numpad8" => VK_NUMPAD8,
        "num9" | "numpad9" => VK_NUMPAD9,
        "numadd" | "numplus" => VK_ADD,
        "numsub" | "numminus" => VK_SUBTRACT,
        "minus" => VK_OEM_MINUS,
        "equal" | "plus" => VK_OEM_PLUS,
        "bracketleft" => VK_OEM_4,
        "bracketright" => VK_OEM_6,
        "semicolon" => VK_OEM_1,
        "comma" => VK_OEM_COMMA,
        "period" => VK_OEM_PERIOD,
        "slash" => VK_OEM_2,
        "backquote" => VK_OEM_3,
        _ => return None,
    };
    Some(u32::from(vk.0))
}

fn vk_to_key_name(vk: u32) -> Option<&'static str> {
    if (b'A' as u32..=b'Z' as u32).contains(&vk) {
        const LETTERS: [&str; 26] = [
            "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P", "Q",
            "R", "S", "T", "U", "V", "W", "X", "Y", "Z",
        ];
        return Some(LETTERS[(vk - b'A' as u32) as usize]);
    }
    if (b'0' as u32..=b'9' as u32).contains(&vk) {
        const DIGITS: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
        return Some(DIGITS[(vk - b'0' as u32) as usize]);
    }
    let name = match vk as u16 {
        x if x == VK_F1.0 => "F1",
        x if x == VK_F2.0 => "F2",
        x if x == VK_F3.0 => "F3",
        x if x == VK_F4.0 => "F4",
        x if x == VK_F5.0 => "F5",
        x if x == VK_F6.0 => "F6",
        x if x == VK_F7.0 => "F7",
        x if x == VK_F8.0 => "F8",
        x if x == VK_F9.0 => "F9",
        x if x == VK_F10.0 => "F10",
        x if x == VK_F11.0 => "F11",
        x if x == VK_F12.0 => "F12",
        x if x == VK_INSERT.0 => "Insert",
        x if x == VK_DELETE.0 => "Delete",
        x if x == VK_HOME.0 => "Home",
        x if x == VK_END.0 => "End",
        x if x == VK_PRIOR.0 => "PageUp",
        x if x == VK_NEXT.0 => "PageDown",
        x if x == VK_PAUSE.0 => "Pause",
        x if x == VK_SPACE.0 => "Space",
        x if x == VK_TAB.0 => "Tab",
        x if x == VK_RETURN.0 => "Enter",
        x if x == VK_BACK.0 => "Backspace",
        x if x == VK_UP.0 => "Up",
        x if x == VK_DOWN.0 => "Down",
        x if x == VK_LEFT.0 => "Left",
        x if x == VK_RIGHT.0 => "Right",
        x if x == VK_NUMPAD0.0 => "Num0",
        x if x == VK_NUMPAD1.0 => "Num1",
        x if x == VK_NUMPAD2.0 => "Num2",
        x if x == VK_NUMPAD3.0 => "Num3",
        x if x == VK_NUMPAD4.0 => "Num4",
        x if x == VK_NUMPAD5.0 => "Num5",
        x if x == VK_NUMPAD6.0 => "Num6",
        x if x == VK_NUMPAD7.0 => "Num7",
        x if x == VK_NUMPAD8.0 => "Num8",
        x if x == VK_NUMPAD9.0 => "Num9",
        x if x == VK_ADD.0 => "NumPlus",
        x if x == VK_SUBTRACT.0 => "NumMinus",
        x if x == VK_OEM_MINUS.0 => "-",
        x if x == VK_OEM_PLUS.0 => "=",
        x if x == VK_OEM_4.0 => "[",
        x if x == VK_OEM_6.0 => "]",
        x if x == VK_OEM_1.0 => ";",
        x if x == VK_OEM_COMMA.0 => ",",
        x if x == VK_OEM_PERIOD.0 => ".",
        x if x == VK_OEM_2.0 => "/",
        x if x == VK_OEM_3.0 => "`",
        _ => return None,
    };
    Some(name)
}

/// Registration summary returned after applying a set of global hotkeys.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HotkeyRegistrationStatus {
    pub registered: Vec<HotkeyAction>,
    pub failed: Vec<(HotkeyAction, String)>,
}

struct PendingUpdate {
    bindings: Vec<(HotkeyAction, String)>,
    reply: Sender<HotkeyRegistrationStatus>,
}

/// Manages Win32 global hotkeys on a dedicated message-loop thread.
pub struct GlobalHotkeyManager {
    thread_id: u32,
    pending: Arc<Mutex<Option<PendingUpdate>>>,
    events: Receiver<HotkeyAction>,
    join: Option<JoinHandle<()>>,
}

impl GlobalHotkeyManager {
    /// Spawns the dedicated Win32 message-loop thread and registers `bindings`.
    pub fn start(bindings: &[(HotkeyAction, String)]) -> (Self, HotkeyRegistrationStatus) {
        let (event_tx, event_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel::<u32>();
        let pending: Arc<Mutex<Option<PendingUpdate>>> = Arc::new(Mutex::new(None));
        let pending_worker = Arc::clone(&pending);

        let join = std::thread::Builder::new()
            .name("vantalive-hotkeys".to_string())
            .spawn(move || hotkey_thread_loop(ready_tx, event_tx, pending_worker))
            .ok();

        let thread_id = ready_rx.recv().unwrap_or(0);
        let mgr = Self {
            thread_id,
            pending,
            events: event_rx,
            join,
        };
        let status = mgr.update_bindings(bindings);
        (mgr, status)
    }

    /// Replaces all active global hotkey bindings live and returns the OS registration status.
    pub fn update_bindings(
        &self,
        bindings: &[(HotkeyAction, String)],
    ) -> HotkeyRegistrationStatus {
        if self.thread_id == 0 {
            return HotkeyRegistrationStatus::default();
        }
        let (reply_tx, reply_rx) = mpsc::channel();
        {
            let mut slot = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            *slot = Some(PendingUpdate {
                bindings: bindings.to_vec(),
                reply: reply_tx,
            });
        }
        // SAFETY: `self.thread_id` is the valid Win32 thread ID of our live hotkey thread,
        // which created its message queue via `PeekMessageW` before signaling readiness.
        let posted = unsafe {
            PostThreadMessageW(self.thread_id, WM_UPDATE_HOTKEYS, WPARAM(0), LPARAM(0)).is_ok()
        };
        if !posted {
            return HotkeyRegistrationStatus::default();
        }
        reply_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap_or_default()
    }

    /// Non-blocking poll for triggered global hotkey actions.
    pub fn try_recv(&self) -> Option<HotkeyAction> {
        self.events.try_recv().ok()
    }
}

impl Drop for GlobalHotkeyManager {
    fn drop(&mut self) {
        if self.thread_id != 0 {
            // SAFETY: Posting `WM_QUIT` to our own hotkey thread cleanly exits `GetMessageW`
            // so it can unregister all active hotkeys and terminate.
            let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        }
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

fn hotkey_thread_loop(
    ready_tx: Sender<u32>,
    event_tx: Sender<HotkeyAction>,
    pending: Arc<Mutex<Option<PendingUpdate>>>,
) {
    let mut msg = MSG::default();
    // SAFETY: Calling `PeekMessageW` with `PM_NOREMOVE` forces Windows to allocate a message
    // queue for this thread before we expose our thread ID to `PostThreadMessageW`.
    unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
    }
    // SAFETY: `GetCurrentThreadId` has no preconditions and always returns the current thread ID.
    let tid = unsafe { GetCurrentThreadId() };
    let _ = ready_tx.send(tid);

    let mut active_ids: Vec<i32> = Vec::new();

    loop {
        // SAFETY: `GetMessageW` blocks until a thread message arrives; returns 0 on `WM_QUIT`
        // and -1 on error. Passing `None` receives thread-level messages (`WM_HOTKEY`, `WM_APP`).
        let res = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if res.0 <= 0 {
            break;
        }
        if msg.message == WM_HOTKEY {
            if let Some(action) = HotkeyAction::from_id(msg.wParam.0 as i32) {
                let _ = event_tx.send(action);
            }
        } else if msg.message == WM_UPDATE_HOTKEYS {
            let update = pending.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(update) = update {
                unregister_all(&mut active_ids);
                let status = register_bindings(&update.bindings, &mut active_ids);
                let _ = update.reply.send(status);
            }
        }
    }

    unregister_all(&mut active_ids);
}

fn unregister_all(active_ids: &mut Vec<i32>) {
    for id in active_ids.drain(..) {
        // SAFETY: Each `id` was registered on this exact thread with `HWND = None`.
        let _ = unsafe { UnregisterHotKey(None, id) };
    }
}

fn register_bindings(
    bindings: &[(HotkeyAction, String)],
    active_ids: &mut Vec<i32>,
) -> HotkeyRegistrationStatus {
    let mut status = HotkeyRegistrationStatus::default();
    let mut seen_combos: Vec<(HotkeyCombo, HotkeyAction)> = Vec::new();

    for (action, raw) in bindings {
        let parsed = match HotkeyCombo::parse(raw) {
            Ok(Some(combo)) => combo,
            Ok(None) => continue,
            Err(err) => {
                status.failed.push((*action, err));
                continue;
            }
        };

        if seen_combos.iter().any(|(c, _)| *c == parsed) {
            status.failed.push((
                *action,
                format!("Duplicate hotkey '{}'", parsed.format()),
            ));
            continue;
        }

        let id = action.id();
        // SAFETY: Registering a thread-scoped hotkey (`HWND = None`) with a unique action ID,
        // valid Win32 modifier bitmask, and virtual key code on the hotkey message-loop thread.
        let ok = unsafe { RegisterHotKey(None, id, parsed.modifiers.to_win32(), parsed.vk) };
        match ok {
            Ok(()) => {
                active_ids.push(id);
                seen_combos.push((parsed, *action));
                status.registered.push(*action);
            }
            Err(err) => {
                log::warn!(
                    "RegisterHotKey failed for {:?} ({}): {}",
                    action,
                    parsed.format(),
                    err
                );
                status.failed.push((
                    *action,
                    format!(
                        "'{}' is already in use by another application",
                        parsed.format()
                    ),
                ));
            }
        }
    }

    status
}

/// Distinct short audible feedback cues so the user knows an action fired without Alt+Tabbing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedbackTone {
    ClipSaved,
    RecordingStarted,
    RecordingStopped,
    MicMuted,
    MicUnmuted,
    StreamStarted,
    StreamStopped,
    Error,
}

/// Plays a subtle, non-blocking confirmation tone on a detached background thread.
pub fn play_feedback_tone(tone: FeedbackTone) {
    let notes: &'static [(u32, u32)] = match tone {
        // Ascending pleasant double-chime for clip saved
        FeedbackTone::ClipSaved => &[(880, 55), (1175, 85)],
        // Crisp rising pair for recording start
        FeedbackTone::RecordingStarted => &[(659, 60), (880, 75)],
        // Gentle descending pair for recording stop
        FeedbackTone::RecordingStopped => &[(659, 60), (440, 85)],
        // Low single tap for mic muted
        FeedbackTone::MicMuted => &[(392, 65)],
        // Brighter single tap for mic unmuted
        FeedbackTone::MicUnmuted => &[(587, 65)],
        // Rising triad-like pair for stream start
        FeedbackTone::StreamStarted => &[(523, 55), (784, 80)],
        // Falling pair for stream stop
        FeedbackTone::StreamStopped => &[(523, 55), (349, 80)],
        // Short low buzz for error
        FeedbackTone::Error => &[(240, 110)],
    };

    super::spawn_detached("vantalive-tone", move || {
        for &(freq, ms) in notes {
            // SAFETY: Win32 `Beep(dwFreq, dwDuration)` accepts frequency in 37..=32767 Hz
            // and duration in milliseconds; called on a detached thread so it never blocks UI.
            let _ = unsafe { Beep(freq, ms) };
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_format_roundtrip() {
        let cases = [
            ("Alt+F10", "Alt+F10"),
            ("alt + f10", "Alt+F10"),
            ("Ctrl+Shift+M", "Ctrl+Shift+M"),
            ("shift+ctrl+m", "Ctrl+Shift+M"),
            ("Win+Alt+PageUp", "Alt+Win+PageUp"),
            ("F9", "F9"),
            ("Pause", "Pause"),
            ("Ctrl+0", "Ctrl+0"),
            ("Ctrl+Shift+Insert", "Ctrl+Shift+Insert"),
        ];
        for (input, expected) in cases {
            let parsed = HotkeyCombo::parse(input)
                .expect("should parse valid hotkey")
                .expect("non-empty hotkey should yield Some");
            assert_eq!(parsed.format(), expected, "input={input}");
        }
    }

    #[test]
    fn parse_empty_returns_none() {
        assert_eq!(HotkeyCombo::parse("").unwrap(), None);
        assert_eq!(HotkeyCombo::parse("   ").unwrap(), None);
    }

    #[test]
    fn parse_rejects_bare_letter_or_unknown_key() {
        assert!(HotkeyCombo::parse("M").is_err());
        assert!(HotkeyCombo::parse("5").is_err());
        assert!(HotkeyCombo::parse("Ctrl+Alt").is_err());
        assert!(HotkeyCombo::parse("Ctrl+NotAKey").is_err());
    }

    #[test]
    fn format_keystroke_combo_works() {
        assert_eq!(
            format_keystroke_combo(false, true, false, false, "f10").unwrap(),
            "Alt+F10"
        );
        assert_eq!(
            format_keystroke_combo(true, false, true, false, "m").unwrap(),
            "Ctrl+Shift+M"
        );
        assert!(format_keystroke_combo(false, false, false, false, "m").is_err());
    }

    #[test]
    fn hotkey_manager_starts_updates_and_shuts_down_cleanly() {
        let (mgr, status) = GlobalHotkeyManager::start(&[]);
        assert!(status.registered.is_empty());
        assert!(status.failed.is_empty());
        // Duplicate detection check without relying on OS-busy keys:
        let dup_status = mgr.update_bindings(&[
            (HotkeyAction::SaveReplay, "Ctrl+Alt+Shift+F11".to_string()),
            (HotkeyAction::ToggleRecording, "Ctrl+Alt+Shift+F11".to_string()),
        ]);
        assert!(
            dup_status
                .failed
                .iter()
                .any(|(a, _)| *a == HotkeyAction::ToggleRecording),
            "duplicate combo should be reported as failed"
        );
        drop(mgr);
    }
}
