//! Input focus stack and Win32 `WndProc` capture gate for interactive plugin UIs.
//!
//! When a plugin calls `ui.setFocus(keyboard, cursor)`:
//! - `keyboard`: keyboard messages (`WM_KEYDOWN/UP`, `WM_CHAR`, `WM_SYSKEY*`) are swallowed before
//!   `larp` processes them, and `has_keyboard_focus()` tells the game-thread keybind poller to stand down.
//! - `cursor`: mouse messages are swallowed, cursor clipping is cleared, and the Windows cursor is shown.
//! - Emergency escape: pressing `Shift+Esc` always releases focus back to the game so a broken plugin UI
//!   can never softlock the player.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Mutex;

/// Snapshot of who currently owns input focus.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FocusState {
    pub owner: Option<String>,
    pub keyboard: bool,
    pub cursor: bool,
}

const BIT_KEYBOARD: u8 = 1;
const BIT_CURSOR: u8 = 2;

static FOCUS_BITS: AtomicU8 = AtomicU8::new(0);
static EMERGENCY_RELEASED: AtomicBool = AtomicBool::new(false);
static FOCUS_OWNER: Mutex<Option<String>> = Mutex::new(None);

/// Updates global UI focus state (safe to call from any thread).
pub fn set_focus(plugin: Option<&str>, keyboard: bool, cursor: bool) {
    let bits = (if keyboard { BIT_KEYBOARD } else { 0 }) | (if cursor { BIT_CURSOR } else { 0 });
    FOCUS_BITS.store(bits, Ordering::Release);
    if let Ok(mut owner) = FOCUS_OWNER.lock() {
        *owner = if bits == 0 { None } else { plugin.map(str::to_string) };
    }
    #[cfg(windows)]
    if cursor {
        // SAFETY: passing NULL releases any cursor confinement set by the game.
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::ClipCursor(std::ptr::null());
        }
    }
}

/// Immediately releases all UI focus back to the game.
pub fn release_all() {
    set_focus(None, false, false);
}

pub fn has_keyboard_focus() -> bool {
    FOCUS_BITS.load(Ordering::Acquire) & BIT_KEYBOARD != 0
}

pub fn has_cursor_focus() -> bool {
    FOCUS_BITS.load(Ordering::Acquire) & BIT_CURSOR != 0
}

pub fn current_focus() -> FocusState {
    let bits = FOCUS_BITS.load(Ordering::Acquire);
    let owner = FOCUS_OWNER.lock().ok().and_then(|g| g.clone());
    FocusState {
        owner,
        keyboard: bits & BIT_KEYBOARD != 0,
        cursor: bits & BIT_CURSOR != 0,
    }
}

/// Returns `true` once if the user triggered the `Shift+Esc` emergency focus release.
pub fn take_emergency_release() -> bool {
    EMERGENCY_RELEASED.swap(false, Ordering::AcqRel)
}

/// Triggers an immediate focus release (called by WebView2's `Shift+Esc` handler).
pub fn trigger_emergency_release() {
    release_all();
    EMERGENCY_RELEASED.store(true, Ordering::Release);
}

/// Pure decision helper used by the Win32 `WndProc` hook (unit-testable on any OS).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MsgAction {
    PassThrough,
    Swallow,
    EmergencyRelease,
}

pub fn classify_win32_msg(msg: u32, wparam: usize, shift_down: bool, keyboard: bool, cursor: bool) -> MsgAction {
    const WM_KEYDOWN: u32 = 0x0100;
    const WM_KEYUP: u32 = 0x0101;
    const WM_CHAR: u32 = 0x0102;
    const WM_SYSKEYDOWN: u32 = 0x0104;
    const WM_SYSKEYUP: u32 = 0x0105;
    const WM_INPUT: u32 = 0x00FF;
    const WM_MOUSEMOVE: u32 = 0x0200;
    const WM_LBUTTONDOWN: u32 = 0x0201;
    const WM_LBUTTONUP: u32 = 0x0202;
    const WM_RBUTTONDOWN: u32 = 0x0204;
    const WM_RBUTTONUP: u32 = 0x0205;
    const WM_MBUTTONDOWN: u32 = 0x0207;
    const WM_MBUTTONUP: u32 = 0x0208;
    const WM_MOUSEWHEEL: u32 = 0x020A;
    const VK_ESCAPE: usize = 0x1B;

    if (keyboard || cursor) && msg == WM_KEYDOWN && wparam == VK_ESCAPE && shift_down {
        return MsgAction::EmergencyRelease;
    }
    if keyboard && matches!(msg, WM_KEYDOWN | WM_KEYUP | WM_CHAR | WM_SYSKEYDOWN | WM_SYSKEYUP) {
        return MsgAction::Swallow;
    }
    if cursor
        && matches!(
            msg,
            WM_MOUSEMOVE
                | WM_LBUTTONDOWN
                | WM_LBUTTONUP
                | WM_RBUTTONDOWN
                | WM_RBUTTONUP
                | WM_MBUTTONDOWN
                | WM_MBUTTONUP
                | WM_MOUSEWHEEL
                | WM_INPUT
        )
    {
        return MsgAction::Swallow;
    }
    MsgAction::PassThrough
}

#[cfg(windows)]
pub mod hook {
    use std::sync::atomic::{AtomicIsize, Ordering};

    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_SHIFT};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, SetWindowLongPtrW, GWLP_WNDPROC, WNDPROC,
    };

    use super::{classify_win32_msg, has_cursor_focus, has_keyboard_focus, release_all, MsgAction, EMERGENCY_RELEASED};

    static HOOKED_HWND: AtomicIsize = AtomicIsize::new(0);
    static ORIG_WNDPROC: AtomicIsize = AtomicIsize::new(0);

    unsafe extern "system" fn game_wndproc_hook(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        let shift_down = unsafe { GetKeyState(i32::from(VK_SHIFT)) } < 0;
        match classify_win32_msg(msg, wparam, shift_down, has_keyboard_focus(), has_cursor_focus()) {
            MsgAction::EmergencyRelease => {
                release_all();
                EMERGENCY_RELEASED.store(true, Ordering::Release);
                return 0;
            }
            MsgAction::Swallow => return 0,
            MsgAction::PassThrough => {}
        }
        let orig = ORIG_WNDPROC.load(Ordering::Acquire);
        if orig != 0 {
            // SAFETY: `orig` is the original WNDPROC returned by `SetWindowLongPtrW`.
            let proc: WNDPROC = unsafe { std::mem::transmute(orig) };
            return unsafe { CallWindowProcW(proc, hwnd, msg, wparam, lparam) };
        }
        0
    }

    /// Subclasses `game_hwnd` once so UI focus can intercept input before `larp` reads it.
    pub fn install(game_hwnd: HWND) -> bool {
        if game_hwnd.is_null() {
            return false;
        }
        let h_val = game_hwnd as isize;
        if HOOKED_HWND
            .compare_exchange(0, h_val, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return HOOKED_HWND.load(Ordering::Acquire) == h_val;
        }
        let prev = unsafe { SetWindowLongPtrW(game_hwnd, GWLP_WNDPROC, game_wndproc_hook as *const () as isize) };
        if prev == 0 {
            HOOKED_HWND.store(0, Ordering::Release);
            return false;
        }
        ORIG_WNDPROC.store(prev, Ordering::Release);
        true
    }

    /// Restores the original `WndProc` if installed.
    pub fn uninstall() {
        let h = HOOKED_HWND.swap(0, Ordering::AcqRel);
        let orig = ORIG_WNDPROC.swap(0, Ordering::AcqRel);
        if h != 0 && orig != 0 {
            unsafe {
                SetWindowLongPtrW(h as HWND, GWLP_WNDPROC, orig);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_state_and_message_classification() {
        release_all();
        assert!(!has_keyboard_focus());
        assert!(!has_cursor_focus());

        set_focus(Some("shop"), true, false);
        assert!(has_keyboard_focus());
        assert!(!has_cursor_focus());
        assert_eq!(current_focus().owner.as_deref(), Some("shop"));

        // Keyboard swallowed, mouse passes through
        assert_eq!(classify_win32_msg(0x0100, 0x45, false, true, false), MsgAction::Swallow);
        assert_eq!(classify_win32_msg(0x0201, 0, false, true, false), MsgAction::PassThrough);

        // Shift+Esc triggers emergency release
        assert_eq!(classify_win32_msg(0x0100, 0x1B, true, true, true), MsgAction::EmergencyRelease);

        // Cursor focus swallows mouse & raw input
        assert_eq!(classify_win32_msg(0x0201, 0, false, false, true), MsgAction::Swallow);
        assert_eq!(classify_win32_msg(0x00FF, 0, false, false, true), MsgAction::Swallow);

        release_all();
        assert_eq!(current_focus(), FocusState::default());
    }
}
