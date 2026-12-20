//! Low-level mouse hook that swallows all mouse input during a break.
//!
//! Ported from `platform/windows.py`. The hook thread must pump messages
//! (GetMessageW) for a low-level hook to stay responsive; dropping the
//! guard unhooks and posts WM_QUIT to that thread.

#![cfg(windows)]

use std::thread;
use std::time::Duration;

use parking_lot::Mutex;

use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, GetKeyState};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, PeekMessageW, PostThreadMessageW, SetWindowsHookExW,
    UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT, MSG, PM_NOREMOVE, WH_KEYBOARD_LL, WH_MOUSE_LL,
    WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

/// RAII holder for the blocking mouse hook. `start_mouse_block` installs
/// the hook on a dedicated thread; dropping the guard unhooks it and stops
/// the message pump.
pub struct HookGuard {
    hook: HHOOK,
    pump_thread_id: u32,
}

// HHOOK is an opaque handle; moving it across threads is safe and
// UnhookWindowsHookEx is not thread-affine.
unsafe impl Send for HookGuard {}

unsafe extern "system" fn mouse_hook_proc(n_code: i32, w_param: WPARAM, l_param: LPARAM) -> LRESULT {
    if n_code < 0 {
        // Must forward messages the system does not want us to handle.
        CallNextHookEx(None, n_code, w_param, l_param)
    } else {
        // Swallow every mouse event while the break is active.
        LRESULT(1)
    }
}

/// Start blocking mouse input. Returns `None` (with a logged warning) when
/// the hook cannot be installed; the overlay alone then handles blocking,
/// mirroring the Python adapter's behaviour.
pub fn start_mouse_block() -> Option<HookGuard> {
    // `windows::core::Error` is not Send, so report the raw handle plus an
    // optional formatted error string across the channel instead.
    let (sender, receiver) = std::sync::mpsc::channel::<(isize, u32, Option<String>)>();
    let spawned = thread::Builder::new()
        .name("stretchlock-mouse-hook".into())
        .spawn(move || {
            let thread_id = unsafe { GetCurrentThreadId() };
            let mut msg = MSG::default();
            // Force message queue creation before reporting readiness so
            // PostThreadMessageW(WM_QUIT) cannot race with thread startup.
            unsafe {
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
            }
            let hook = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), None, 0) };
            let report = match &hook {
                Ok(handle) => (handle.0 as isize, thread_id, None),
                Err(err) => (0, thread_id, Some(err.to_string())),
            };
            let _ = sender.send(report);
            if hook.is_err() {
                return;
            }
            unsafe {
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {}
            }
        });
    match spawned {
        Ok(_) => {}
        Err(err) => {
            log::warn!("Failed to spawn mouse hook thread: {}", err);
            return None;
        }
    }
    let (hook_value, pump_thread_id, failure) = match receiver.recv_timeout(Duration::from_secs(2))
    {
        Ok(report) => report,
        Err(err) => {
            log::warn!("Mouse hook thread did not report installation: {}", err);
            return None;
        }
    };
    if let Some(err) = failure {
        log::warn!(
            "SetWindowsHookExW returned NULL -- mouse hook installation failed: {}",
            err
        );
        return None;
    }
    log::info!("Mouse input blocked via low-level hook");
    Some(HookGuard {
        hook: HHOOK(hook_value as _),
        pump_thread_id,
    })
}

impl Drop for HookGuard {
    fn drop(&mut self) {
        unsafe {
            if UnhookWindowsHookEx(self.hook).is_ok() {
                log::info!("Mouse input unblocked");
            } else {
                log::warn!("Failed to remove mouse hook");
            }
            let _ = PostThreadMessageW(self.pump_thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

// ---------------------------------------------------------------------------
// Keyboard hook: during a break, swallow all keys except those building the
// passphrase buffer. Enter submits it for verification; the app polls the
// shared state every second.
// ---------------------------------------------------------------------------

static PASSPHRASE_BUFFER: Mutex<PassphraseState> = Mutex::new(PassphraseState::new());

/// Wakes the daemon loop immediately after Enter submits a passphrase, so
/// verification never waits for the next one-second tick.
static WAKE_TX: Mutex<Option<std::sync::mpsc::Sender<()>>> = Mutex::new(None);

pub fn set_wake_sender(tx: std::sync::mpsc::Sender<()>) {
    *WAKE_TX.lock() = Some(tx);
}

fn notify_passphrase_submitted() {
    if let Some(tx) = WAKE_TX.lock().as_ref() {
        let _ = tx.send(());
    }
}

struct PassphraseState {
    chars: Vec<u8>,
    submitted: bool,
    lshift_down: bool,
    rshift_down: bool,
    shift_down: bool,
    /// Tracks physical CapsLock hold solely to distinguish the initial keydown
    /// from auto-repeat when predicting the overlay indicator before
    /// `CallNextHookEx` returns to Windows. Actual letter case always reads the
    /// live OS `VK_CAPITAL` toggle bit via `GetKeyState`.
    caps_key_down: bool,
    lctrl_down: bool,
    rctrl_down: bool,
    lalt_down: bool,
    ralt_down: bool,
    lwin_down: bool,
    rwin_down: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum KeyHookAction {
    /// Forward the key event to Windows via `CallNextHookEx`.
    PassThrough { caps_indicator: Option<bool> },
    /// Swallow the key event (`LRESULT(1)`).
    Swallow {
        passphrase_len: Option<usize>,
        caps_indicator: Option<bool>,
        submitted: bool,
    },
}

impl PassphraseState {
    const MAX_LEN: usize = 128;
    const fn new() -> Self {
        PassphraseState {
            chars: Vec::new(),
            submitted: false,
            lshift_down: false,
            rshift_down: false,
            shift_down: false,
            caps_key_down: false,
            lctrl_down: false,
            rctrl_down: false,
            lalt_down: false,
            ralt_down: false,
            lwin_down: false,
            rwin_down: false,
        }
    }

    fn shift_active(&self) -> bool {
        self.lshift_down || self.rshift_down || self.shift_down
    }

    fn blocking_modifier_active(&self) -> bool {
        self.lctrl_down
            || self.rctrl_down
            || self.lalt_down
            || self.ralt_down
            || self.lwin_down
            || self.rwin_down
    }

    fn sync_from_os(&mut self) {
        let down = |vk: i32| unsafe { GetAsyncKeyState(vk) as u16 & 0x8000 != 0 };
        self.lshift_down = down(0xA0);
        self.rshift_down = down(0xA1);
        self.shift_down = false;
        self.caps_key_down = down(0x14);
        self.lctrl_down = down(0xA2);
        self.rctrl_down = down(0xA3);
        self.lalt_down = down(0xA4);
        self.ralt_down = down(0xA5);
        self.lwin_down = down(0x5B);
        self.rwin_down = down(0x5C);
    }

    fn update_modifier(&mut self, vk: u32, is_down: bool) -> bool {
        match vk {
            0xA0 /* VK_LSHIFT */ => {
                self.lshift_down = is_down;
                true
            }
            0xA1 /* VK_RSHIFT */ => {
                self.rshift_down = is_down;
                true
            }
            0x10 /* VK_SHIFT */ => {
                self.shift_down = is_down;
                if !is_down {
                    self.lshift_down = false;
                    self.rshift_down = false;
                }
                true
            }
            0xA2 /* VK_LCONTROL */ => {
                self.lctrl_down = is_down;
                true
            }
            0xA3 /* VK_RCONTROL */ => {
                self.rctrl_down = is_down;
                true
            }
            0x11 /* VK_CONTROL */ => {
                if !is_down {
                    self.lctrl_down = false;
                    self.rctrl_down = false;
                }
                true
            }
            0xA4 /* VK_LMENU */ => {
                self.lalt_down = is_down;
                true
            }
            0xA5 /* VK_RMENU */ => {
                self.ralt_down = is_down;
                true
            }
            0x12 /* VK_MENU */ => {
                if !is_down {
                    self.lalt_down = false;
                    self.ralt_down = false;
                }
                true
            }
            0x5B /* VK_LWIN */ => {
                self.lwin_down = is_down;
                true
            }
            0x5C /* VK_RWIN */ => {
                self.rwin_down = is_down;
                true
            }
            _ => false,
        }
    }

    fn handle_key_event(
        &mut self,
        vk: u32,
        is_down: bool,
        is_up: bool,
        os_caps_on: bool,
    ) -> KeyHookAction {
        if !is_down && !is_up {
            return KeyHookAction::Swallow {
                passphrase_len: None,
                caps_indicator: None,
                submitted: false,
            };
        }

        // Let VK_CAPITAL pass through to Windows so the OS toggles CapsLock
        // state and keyboard LED natively. On keydown, GetKeyState still holds
        // the pre-toggle value until CallNextHookEx returns to the kernel, so
        // predict the flipped indicator on the initial (non-repeat) keydown
        // and reconcile with the authoritative OS state on keyup and subsequent
        // keystrokes. Swallow Ctrl/Alt/Win+CapsLock keydowns so modifier combos
        // cannot leak, while always forwarding keyup so CapsLock never sticks.
        if vk == 0x14 /* VK_CAPITAL */ {
            if is_up {
                self.caps_key_down = false;
                return KeyHookAction::PassThrough {
                    caps_indicator: Some(os_caps_on),
                };
            }
            if self.blocking_modifier_active() {
                return KeyHookAction::Swallow {
                    passphrase_len: None,
                    caps_indicator: None,
                    submitted: false,
                };
            }
            let indicator = if !self.caps_key_down {
                self.caps_key_down = true;
                !os_caps_on
            } else {
                os_caps_on
            };
            return KeyHookAction::PassThrough {
                caps_indicator: Some(indicator),
            };
        }

        if is_up {
            self.update_modifier(vk, false);
            return KeyHookAction::Swallow {
                passphrase_len: None,
                caps_indicator: None,
                submitted: false,
            };
        }

        if self.update_modifier(vk, true) || self.blocking_modifier_active() {
            return KeyHookAction::Swallow {
                passphrase_len: None,
                caps_indicator: None,
                submitted: false,
            };
        }

        match vk {
            // Enter (main or numpad) submits what has been typed so far.
            0x0D /* VK_RETURN */ => {
                self.submitted = !self.chars.is_empty();
                if !self.submitted {
                    self.chars.clear();
                }
                KeyHookAction::Swallow {
                    passphrase_len: Some(0),
                    caps_indicator: None,
                    submitted: true,
                }
            }
            0x08 /* VK_BACK */ => {
                self.chars.pop();
                KeyHookAction::Swallow {
                    passphrase_len: Some(self.chars.len()),
                    caps_indicator: None,
                    submitted: false,
                }
            }
            0x1B /* VK_ESCAPE */ | 0x09 /* VK_TAB */ => KeyHookAction::Swallow {
                passphrase_len: None,
                caps_indicator: None,
                submitted: false,
            },
            _ => {
                let passphrase_len = if self.chars.len() < Self::MAX_LEN && !self.submitted {
                    let shift = self.shift_active();
                    if let Some(ch) = vk_to_ascii(vk, shift, os_caps_on) {
                        self.chars.push(ch);
                        Some(self.chars.len())
                    } else {
                        None
                    }
                } else {
                    None
                };
                KeyHookAction::Swallow {
                    passphrase_len,
                    caps_indicator: Some(os_caps_on),
                    submitted: false,
                }
            }
        }
    }
}

/// Take the passphrase typed since the last call, if Enter was pressed.
pub fn take_submitted_passphrase() -> Option<String> {
    let mut state = PASSPHRASE_BUFFER.lock();
    if state.submitted {
        state.submitted = false;
        let typed = String::from_utf8_lossy(&state.chars).into_owned();
        state.chars.clear();
        Some(typed)
    } else {
        None
    }
}

/// Number of characters typed so far, for the overlay's masked field.
pub fn passphrase_len() -> usize {
    PASSPHRASE_BUFFER.lock().chars.len()
}

/// Clear the buffer when a break ends so the next one starts fresh.
pub fn reset_passphrase_buffer() {
    let mut state = PASSPHRASE_BUFFER.lock();
    state.chars.clear();
    state.submitted = false;
    state.sync_from_os();
}

/// Map a virtual-key code + Shift/CapsLock state into a printable ASCII byte.
fn vk_to_ascii(vk: u32, shift: bool, caps: bool) -> Option<u8> {
    let ch = match vk {
        0x20 /* VK_SPACE */ => b' ',
        // Top-row digits (US ANSI shifted symbols).
        0x30 => if shift { b')' } else { b'0' },
        0x31 => if shift { b'!' } else { b'1' },
        0x32 => if shift { b'@' } else { b'2' },
        0x33 => if shift { b'#' } else { b'3' },
        0x34 => if shift { b'$' } else { b'4' },
        0x35 => if shift { b'%' } else { b'5' },
        0x36 => if shift { b'^' } else { b'6' },
        0x37 => if shift { b'&' } else { b'7' },
        0x38 => if shift { b'*' } else { b'8' },
        0x39 => if shift { b'(' } else { b'9' },
        // Letters: uppercase when shift XOR caps.
        0x41..=0x5A => {
            if shift ^ caps {
                vk as u8
            } else {
                vk as u8 + 32
            }
        }
        // Numpad digits and operators.
        0x60..=0x69 => b'0' + (vk - 0x60) as u8,
        0x6A => b'*',
        0x6B => b'+',
        0x6C => b',',
        0x6D => b'-',
        0x6E => b'.',
        0x6F => b'/',
        // OEM punctuation keys (US ANSI layout).
        0xBA => if shift { b':' } else { b';' },
        0xBB => if shift { b'+' } else { b'=' },
        0xBC => if shift { b'<' } else { b',' },
        0xBD => if shift { b'_' } else { b'-' },
        0xBE => if shift { b'>' } else { b'.' },
        0xBF => if shift { b'?' } else { b'/' },
        0xC0 => if shift { b'~' } else { b'`' },
        0xDB => if shift { b'{' } else { b'[' },
        0xDC => if shift { b'|' } else { b'\\' },
        0xDD => if shift { b'}' } else { b']' },
        0xDE => if shift { b'"' } else { b'\'' },
        _ => return None,
    };
    Some(ch)
}

/// Live OS CapsLock toggle state (`VK_CAPITAL` low-order toggle bit).
/// Called only on the dedicated message-pumping hook thread (which never owns
/// the foreground window), where Windows keeps `GetKeyState` synced with the
/// global toggle bit.
fn os_caps_lock_on() -> bool {
    unsafe { GetKeyState(0x14) as u16 & 1 != 0 }
}

unsafe extern "system" fn keyboard_hook_proc(
    n_code: i32,
    w_param: WPARAM,
    l_param: LPARAM,
) -> LRESULT {
    if n_code < 0 {
        return CallNextHookEx(None, n_code, w_param, l_param);
    }
    let msg_code = w_param.0 as u32;
    let is_down = msg_code == WM_KEYDOWN || msg_code == WM_SYSKEYDOWN;
    let is_up = msg_code == WM_KEYUP || msg_code == WM_SYSKEYUP;
    if !is_down && !is_up {
        return LRESULT(1);
    }
    let info = &*(l_param.0 as *const KBDLLHOOKSTRUCT);
    let vk = info.vkCode;
    let os_caps_on = os_caps_lock_on();

    let action = PASSPHRASE_BUFFER
        .lock()
        .handle_key_event(vk, is_down, is_up, os_caps_on);

    match action {
        KeyHookAction::PassThrough { caps_indicator } => {
            if let Some(on) = caps_indicator {
                crate::overlay::set_caps_lock(on);
            }
            CallNextHookEx(None, n_code, w_param, l_param)
        }
        KeyHookAction::Swallow {
            passphrase_len,
            caps_indicator,
            submitted,
        } => {
            if let Some(on) = caps_indicator {
                crate::overlay::set_caps_lock(on);
            }
            if let Some(len) = passphrase_len {
                // Instant feedback: the overlay repaints the masked field now
                // instead of waiting for the next one-second tick.
                crate::overlay::set_passphrase_len(len);
            }
            if submitted {
                notify_passphrase_submitted();
            }
            LRESULT(1)
        }
    }
}

/// RAII holder for the keyboard hook, mirroring `HookGuard`.
pub struct KeyboardGuard {
    hook: HHOOK,
    pump_thread_id: u32,
}

unsafe impl Send for KeyboardGuard {}

/// Start capturing the passphrase buffer and swallowing all other keys.
pub fn start_keyboard_capture() -> Option<KeyboardGuard> {
    let (sender, receiver) = std::sync::mpsc::channel::<(isize, u32, Option<String>)>();
    let spawned = thread::Builder::new()
        .name("stretchlock-keyboard-hook".into())
        .spawn(move || {
            let thread_id = unsafe { GetCurrentThreadId() };
            let mut msg = MSG::default();
            // Create the message queue before reporting readiness to avoid a
            // PostThreadMessageW(WM_QUIT) race on quick teardown.
            unsafe {
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
            }
            reset_passphrase_buffer();
            crate::overlay::set_caps_lock(os_caps_lock_on());
            let hook =
                unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook_proc), None, 0) };
            let report = match &hook {
                Ok(handle) => (handle.0 as isize, thread_id, None),
                Err(err) => (0, thread_id, Some(err.to_string())),
            };
            let _ = sender.send(report);
            if hook.is_err() {
                return;
            }
            unsafe {
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {}
            }
        });
    match spawned {
        Ok(_) => {}
        Err(err) => {
            log::warn!("Failed to spawn keyboard hook thread: {}", err);
            return None;
        }
    }
    let (hook_value, pump_thread_id, failure) = match receiver.recv_timeout(Duration::from_secs(2)) {
        Ok(report) => report,
        Err(err) => {
            log::warn!("Keyboard hook thread did not report installation: {}", err);
            return None;
        }
    };
    if let Some(err) = failure {
        log::warn!("SetWindowsHookExW keyboard failed: {}", err);
        return None;
    }
    log::info!("Keyboard capture active (passphrase buffer armed)");
    Some(KeyboardGuard {
        hook: HHOOK(hook_value as _),
        pump_thread_id,
    })
}

impl Drop for KeyboardGuard {
    fn drop(&mut self) {
        unsafe {
            if UnhookWindowsHookEx(self.hook).is_ok() {
                log::info!("Keyboard capture removed");
            } else {
                log::warn!("Failed to remove keyboard hook");
            }
            let _ = PostThreadMessageW(self.pump_thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        reset_passphrase_buffer();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vk_maps_letters_with_shift_and_caps() {
        assert_eq!(vk_to_ascii(0x41, false, false), Some(b'a'));
        assert_eq!(vk_to_ascii(0x41, true, false), Some(b'A'));
        assert_eq!(vk_to_ascii(0x41, false, true), Some(b'A'));
        assert_eq!(vk_to_ascii(0x41, true, true), Some(b'a'));
    }

    #[test]
    fn vk_maps_digits_numpad_space_and_oem() {
        assert_eq!(vk_to_ascii(0x31, false, false), Some(b'1'));
        assert_eq!(vk_to_ascii(0x31, true, false), Some(b'!'));
        assert_eq!(vk_to_ascii(0x60, false, false), Some(b'0'));
        assert_eq!(vk_to_ascii(0x69, true, false), Some(b'9'));
        assert_eq!(vk_to_ascii(0x20, false, false), Some(b' '));
        assert_eq!(vk_to_ascii(0xBD, false, false), Some(b'-'));
        assert_eq!(vk_to_ascii(0xBD, true, false), Some(b'_'));
        assert_eq!(vk_to_ascii(0xBE, false, false), Some(b'.'));
        assert_eq!(vk_to_ascii(0xBA, true, false), Some(b':'));
        assert_eq!(vk_to_ascii(0x3B, false, false), None);
    }

    /// Simulate Windows OS handling of a key event: when the hook returns
    /// `PassThrough` for a non-repeat `VK_CAPITAL` keydown, Windows flips the
    /// OS CapsLock toggle bit after the hook returns.
    fn send_key(
        state: &mut PassphraseState,
        os_caps: &mut bool,
        os_caps_down: &mut bool,
        vk: u32,
        is_down: bool,
    ) -> KeyHookAction {
        let action = state.handle_key_event(vk, is_down, !is_down, *os_caps);
        if matches!(action, KeyHookAction::PassThrough { .. }) && vk == 0x14 {
            if is_down {
                if !*os_caps_down {
                    *os_caps = !*os_caps;
                    *os_caps_down = true;
                }
            } else {
                *os_caps_down = false;
            }
        }
        action
    }

    fn typed_string(state: &PassphraseState) -> String {
        String::from_utf8(state.chars.clone()).expect("ascii passphrase")
    }

    #[test]
    fn capslock_off_before_lock_then_toggled_on_produces_uppercase() {
        let mut s = PassphraseState::new();
        let mut os_caps = false;
        let mut os_caps_down = false;

        // Press CapsLock during lock -> passed through to Windows, indicator flips on.
        assert_eq!(
            send_key(&mut s, &mut os_caps, &mut os_caps_down, 0x14, true),
            KeyHookAction::PassThrough {
                caps_indicator: Some(true),
            }
        );
        assert!(os_caps);
        assert_eq!(
            send_key(&mut s, &mut os_caps, &mut os_caps_down, 0x14, false),
            KeyHookAction::PassThrough {
                caps_indicator: Some(true),
            }
        );

        // Letters typed now must be uppercase and swallowed.
        for vk in [0x41, 0x42, 0x43] {
            assert!(matches!(
                send_key(&mut s, &mut os_caps, &mut os_caps_down, vk, true),
                KeyHookAction::Swallow {
                    passphrase_len: Some(_),
                    caps_indicator: Some(true),
                    submitted: false,
                }
            ));
            send_key(&mut s, &mut os_caps, &mut os_caps_down, vk, false);
        }
        assert_eq!(typed_string(&s), "ABC");
    }

    #[test]
    fn capslock_already_on_before_lock_produces_uppercase_immediately() {
        let mut s = PassphraseState::new();
        let mut os_caps = true;
        let mut os_caps_down = false;

        for vk in [0x55, 0x4E, 0x4C] {
            send_key(&mut s, &mut os_caps, &mut os_caps_down, vk, true);
            send_key(&mut s, &mut os_caps, &mut os_caps_down, vk, false);
        }
        assert_eq!(typed_string(&s), "UNL");
    }

    #[test]
    fn capslock_repeated_toggles_and_key_repeat_stay_in_sync() {
        let mut s = PassphraseState::new();
        let mut os_caps = false;
        let mut os_caps_down = false;

        // Off -> 'a'
        send_key(&mut s, &mut os_caps, &mut os_caps_down, 0x41, true);
        send_key(&mut s, &mut os_caps, &mut os_caps_down, 0x41, false);

        // Toggle ON (including key-repeat while held) -> 'A'
        assert_eq!(
            send_key(&mut s, &mut os_caps, &mut os_caps_down, 0x14, true),
            KeyHookAction::PassThrough {
                caps_indicator: Some(true),
            }
        );
        assert_eq!(
            send_key(&mut s, &mut os_caps, &mut os_caps_down, 0x14, true),
            KeyHookAction::PassThrough {
                caps_indicator: Some(true),
            }
        );
        assert_eq!(
            send_key(&mut s, &mut os_caps, &mut os_caps_down, 0x14, false),
            KeyHookAction::PassThrough {
                caps_indicator: Some(true),
            }
        );
        assert!(os_caps);
        send_key(&mut s, &mut os_caps, &mut os_caps_down, 0x41, true);
        send_key(&mut s, &mut os_caps, &mut os_caps_down, 0x41, false);

        // Toggle OFF -> 'a'
        assert_eq!(
            send_key(&mut s, &mut os_caps, &mut os_caps_down, 0x14, true),
            KeyHookAction::PassThrough {
                caps_indicator: Some(false),
            }
        );
        assert_eq!(
            send_key(&mut s, &mut os_caps, &mut os_caps_down, 0x14, false),
            KeyHookAction::PassThrough {
                caps_indicator: Some(false),
            }
        );
        assert!(!os_caps);
        send_key(&mut s, &mut os_caps, &mut os_caps_down, 0x41, true);
        send_key(&mut s, &mut os_caps, &mut os_caps_down, 0x41, false);

        // Toggle ON again -> 'A'
        send_key(&mut s, &mut os_caps, &mut os_caps_down, 0x14, true);
        send_key(&mut s, &mut os_caps, &mut os_caps_down, 0x14, false);
        assert!(os_caps);
        send_key(&mut s, &mut os_caps, &mut os_caps_down, 0x41, true);
        send_key(&mut s, &mut os_caps, &mut os_caps_down, 0x41, false);

        assert_eq!(typed_string(&s), "aAaA");
    }

    #[test]
    fn capslock_on_plus_shift_produces_lowercase_letters_and_shifted_symbols() {
        let mut s = PassphraseState::new();
        let mut os_caps = true;
        let mut os_caps_down = false;

        // Hold Left Shift while CapsLock is ON -> letters become lowercase, '1' becomes '!'.
        send_key(&mut s, &mut os_caps, &mut os_caps_down, 0xA0, true);
        assert!(s.shift_active());
        for vk in [0x41, 0x42, 0x31] {
            send_key(&mut s, &mut os_caps, &mut os_caps_down, vk, true);
            send_key(&mut s, &mut os_caps, &mut os_caps_down, vk, false);
        }
        send_key(&mut s, &mut os_caps, &mut os_caps_down, 0xA0, false);
        assert!(!s.shift_active());

        // Hold Right Shift while CapsLock is ON -> 'c' lowercase.
        send_key(&mut s, &mut os_caps, &mut os_caps_down, 0xA1, true);
        send_key(&mut s, &mut os_caps, &mut os_caps_down, 0x43, true);
        send_key(&mut s, &mut os_caps, &mut os_caps_down, 0x43, false);
        send_key(&mut s, &mut os_caps, &mut os_caps_down, 0xA1, false);

        // Release Shift with CapsLock still ON -> 'D' uppercase, '1' unshifted.
        for vk in [0x44, 0x31] {
            send_key(&mut s, &mut os_caps, &mut os_caps_down, vk, true);
            send_key(&mut s, &mut os_caps, &mut os_caps_down, vk, false);
        }

        assert_eq!(typed_string(&s), "ab!cD1");
    }

    #[test]
    fn blocking_modifiers_swallow_capslock_keydown_and_letters_but_forward_capslock_keyup() {
        let mut s = PassphraseState::new();
        let mut os_caps = false;
        let mut os_caps_down = false;

        // Hold Ctrl: Ctrl+CapsLock keydown and Ctrl+A are swallowed.
        send_key(&mut s, &mut os_caps, &mut os_caps_down, 0xA2, true);
        assert_eq!(
            send_key(&mut s, &mut os_caps, &mut os_caps_down, 0x14, true),
            KeyHookAction::Swallow {
                passphrase_len: None,
                caps_indicator: None,
                submitted: false,
            }
        );
        assert!(!os_caps);
        // Keyup of VK_CAPITAL still passes through so OS never sees it stuck down.
        assert_eq!(
            send_key(&mut s, &mut os_caps, &mut os_caps_down, 0x14, false),
            KeyHookAction::PassThrough {
                caps_indicator: Some(false),
            }
        );
        send_key(&mut s, &mut os_caps, &mut os_caps_down, 0x41, true);
        send_key(&mut s, &mut os_caps, &mut os_caps_down, 0x41, false);
        send_key(&mut s, &mut os_caps, &mut os_caps_down, 0xA2, false);
        assert_eq!(typed_string(&s), "");
    }

    #[test]
    fn backspace_and_enter_submit_passphrase() {
        let mut s = PassphraseState::new();
        let mut os_caps = true;
        let mut os_caps_down = false;

        send_key(&mut s, &mut os_caps, &mut os_caps_down, 0x41, true);
        send_key(&mut s, &mut os_caps, &mut os_caps_down, 0x42, true);
        send_key(&mut s, &mut os_caps, &mut os_caps_down, 0x08, true); // backspace removes 'B'
        assert_eq!(typed_string(&s), "A");

        assert_eq!(
            send_key(&mut s, &mut os_caps, &mut os_caps_down, 0x0D, true),
            KeyHookAction::Swallow {
                passphrase_len: Some(0),
                caps_indicator: None,
                submitted: true,
            }
        );
        assert!(s.submitted);
        assert_eq!(typed_string(&s), "A");
    }
}
