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
        hook::on_cursor_focus_acquired();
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
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicI32, AtomicIsize, AtomicUsize, Ordering};

    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, RECT, TRUE, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Memory::{VirtualProtect, PAGE_READWRITE};
    use windows_sys::Win32::System::ProcessStatus::{GetModuleInformation, MODULEINFO};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, ReleaseCapture, VK_SHIFT};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, ClipCursor, GetCursorPos, LoadCursorW, SetCursor, SetWindowLongPtrW,
        GWLP_WNDPROC, HCURSOR, IDC_ARROW, WNDPROC,
    };

    use super::{classify_win32_msg, has_cursor_focus, has_keyboard_focus, release_all, MsgAction, EMERGENCY_RELEASED};

    static HOOKED_HWND: AtomicIsize = AtomicIsize::new(0);
    static ORIG_WNDPROC: AtomicIsize = AtomicIsize::new(0);
    static FROZEN_X: AtomicI32 = AtomicI32::new(0);
    static FROZEN_Y: AtomicI32 = AtomicI32::new(0);

    static REAL_SET_CURSOR_POS: AtomicUsize = AtomicUsize::new(0);
    static REAL_CLIP_CURSOR: AtomicUsize = AtomicUsize::new(0);
    static REAL_GET_CURSOR_POS: AtomicUsize = AtomicUsize::new(0);
    static REAL_GET_RAW_INPUT_DATA: AtomicUsize = AtomicUsize::new(0);
    static REAL_GET_RAW_INPUT_BUFFER: AtomicUsize = AtomicUsize::new(0);
    static REAL_SET_CURSOR: AtomicUsize = AtomicUsize::new(0);
    static REAL_SET_CAPTURE: AtomicUsize = AtomicUsize::new(0);
    static REAL_GET_ASYNC_KEY_STATE: AtomicUsize = AtomicUsize::new(0);

    type FnSetCursorPos = unsafe extern "system" fn(i32, i32) -> BOOL;
    type FnClipCursor = unsafe extern "system" fn(*const RECT) -> BOOL;
    type FnGetCursorPos = unsafe extern "system" fn(*mut POINT) -> BOOL;
    type FnGetRawInputData = unsafe extern "system" fn(isize, u32, *mut c_void, *mut u32, u32) -> u32;
    type FnGetRawInputBuffer = unsafe extern "system" fn(*mut c_void, *mut u32, u32) -> u32;
    type FnSetCursor = unsafe extern "system" fn(HCURSOR) -> HCURSOR;
    type FnSetCapture = unsafe extern "system" fn(HWND) -> HWND;
    type FnGetAsyncKeyState = unsafe extern "system" fn(i32) -> i16;

    pub fn on_cursor_focus_acquired() {
        unsafe {
            let mut pt = POINT { x: 0, y: 0 };
            if GetCursorPos(&mut pt) != 0 {
                FROZEN_X.store(pt.x, Ordering::Relaxed);
                FROZEN_Y.store(pt.y, Ordering::Relaxed);
            }
            let _ = ReleaseCapture();
            ClipCursor(std::ptr::null());
            let arrow = LoadCursorW(std::ptr::null_mut(), IDC_ARROW);
            if !arrow.is_null() {
                SetCursor(arrow);
            }
        }
    }

    unsafe extern "system" fn hook_set_cursor_pos(x: i32, y: i32) -> BOOL {
        if has_cursor_focus() {
            return TRUE;
        }
        let f: FnSetCursorPos = unsafe { std::mem::transmute(REAL_SET_CURSOR_POS.load(Ordering::Acquire)) };
        unsafe { f(x, y) }
    }

    unsafe extern "system" fn hook_clip_cursor(rc: *const RECT) -> BOOL {
        if has_cursor_focus() && !rc.is_null() {
            return TRUE;
        }
        let f: FnClipCursor = unsafe { std::mem::transmute(REAL_CLIP_CURSOR.load(Ordering::Acquire)) };
        unsafe { f(rc) }
    }

    unsafe extern "system" fn hook_get_cursor_pos(pt: *mut POINT) -> BOOL {
        if has_cursor_focus() && !pt.is_null() {
            unsafe {
                (*pt).x = FROZEN_X.load(Ordering::Relaxed);
                (*pt).y = FROZEN_Y.load(Ordering::Relaxed);
            }
            return TRUE;
        }
        let f: FnGetCursorPos = unsafe { std::mem::transmute(REAL_GET_CURSOR_POS.load(Ordering::Acquire)) };
        unsafe { f(pt) }
    }

    unsafe extern "system" fn hook_get_raw_input_data(
        hraw: isize,
        cmd: u32,
        data: *mut c_void,
        size: *mut u32,
        hdr_size: u32,
    ) -> u32 {
        let f: FnGetRawInputData = unsafe { std::mem::transmute(REAL_GET_RAW_INPUT_DATA.load(Ordering::Acquire)) };
        let res = unsafe { f(hraw, cmd, data, size, hdr_size) };
        const RID_INPUT: u32 = 0x1000_0003;
        const RIM_TYPEMOUSE: u32 = 0;
        const RIM_TYPEKEYBOARD: u32 = 1;
        if cmd == RID_INPUT && !data.is_null() && res != u32::MAX && res >= hdr_size {
            let dw_type = unsafe { *(data as *const u32) };
            let block = (dw_type == RIM_TYPEMOUSE && has_cursor_focus())
                || (dw_type == RIM_TYPEKEYBOARD && has_keyboard_focus());
            if block {
                // Zero out the payload after RAWINPUTHEADER so the game sees zero mouse/key delta.
                let payload_len = (res as usize).saturating_sub(hdr_size as usize);
                if payload_len > 0 {
                    unsafe {
                        std::ptr::write_bytes((data as *mut u8).add(hdr_size as usize), 0, payload_len);
                    }
                }
            }
        }
        res
    }

    unsafe extern "system" fn hook_get_raw_input_buffer(
        data: *mut c_void,
        size: *mut u32,
        hdr_size: u32,
    ) -> u32 {
        let f: FnGetRawInputBuffer = unsafe { std::mem::transmute(REAL_GET_RAW_INPUT_BUFFER.load(Ordering::Acquire)) };
        let res = unsafe { f(data, size, hdr_size) };
        const RIM_TYPEMOUSE: u32 = 0;
        const RIM_TYPEKEYBOARD: u32 = 1;
        if !data.is_null() && res != 0 && res != u32::MAX && (has_cursor_focus() || has_keyboard_focus()) {
            let mut cur = data as *mut u8;
            for _ in 0..res {
                let dw_type = unsafe { *(cur as *const u32) };
                let dw_size = unsafe { *(cur.add(4) as *const u32) } as usize;
                if dw_size < hdr_size as usize {
                    break;
                }
                let block = (dw_type == RIM_TYPEMOUSE && has_cursor_focus())
                    || (dw_type == RIM_TYPEKEYBOARD && has_keyboard_focus());
                if block {
                    let payload_len = dw_size.saturating_sub(hdr_size as usize);
                    if payload_len > 0 {
                        unsafe {
                            std::ptr::write_bytes(cur.add(hdr_size as usize), 0, payload_len);
                        }
                    }
                }
                // Advance aligned to pointer size (NEXTRAWINPUTBLOCK on x64).
                let step = (dw_size + (size_of::<usize>() - 1)) & !(size_of::<usize>() - 1);
                cur = unsafe { cur.add(step) };
            }
        }
        res
    }

    unsafe extern "system" fn hook_set_cursor(hcur: HCURSOR) -> HCURSOR {
        let f: FnSetCursor = unsafe { std::mem::transmute(REAL_SET_CURSOR.load(Ordering::Acquire)) };
        if has_cursor_focus() && hcur.is_null() {
            let arrow = unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) };
            return unsafe { f(arrow) };
        }
        unsafe { f(hcur) }
    }

    unsafe extern "system" fn hook_set_capture(hwnd: HWND) -> HWND {
        if has_cursor_focus() {
            return std::ptr::null_mut();
        }
        let f: FnSetCapture = unsafe { std::mem::transmute(REAL_SET_CAPTURE.load(Ordering::Acquire)) };
        unsafe { f(hwnd) }
    }

    unsafe extern "system" fn hook_get_async_key_state(vk: i32) -> i16 {
        if has_keyboard_focus() {
            return 0;
        }
        let f: FnGetAsyncKeyState = unsafe { std::mem::transmute(REAL_GET_ASYNC_KEY_STATE.load(Ordering::Acquire)) };
        unsafe { f(vk) }
    }

    fn patch_module_user32_iat(base: *mut c_void) -> usize {
        if base.is_null() {
            return 0;
        }
        let mut info: MODULEINFO = unsafe { std::mem::zeroed() };
        if unsafe { GetModuleInformation(GetCurrentProcess(), base, &mut info, size_of::<MODULEINFO>() as u32) } == 0 {
            return 0;
        }
        let image = unsafe { std::slice::from_raw_parts(base as *const u8, info.SizeOfImage as usize) };
        let wanted = [
            "SetCursorPos",
            "ClipCursor",
            "GetCursorPos",
            "GetRawInputData",
            "GetRawInputBuffer",
            "SetCursor",
            "SetCapture",
            "GetAsyncKeyState",
        ];
        let found = crate::core::pads::find_imports(image, "user32", &wanted);
        let mut patched = 0usize;
        for (name, rva) in found {
            let (slot_store, replacement): (&AtomicUsize, usize) = match name.as_str() {
                "SetCursorPos" => (&REAL_SET_CURSOR_POS, hook_set_cursor_pos as *const () as usize),
                "ClipCursor" => (&REAL_CLIP_CURSOR, hook_clip_cursor as *const () as usize),
                "GetCursorPos" => (&REAL_GET_CURSOR_POS, hook_get_cursor_pos as *const () as usize),
                "GetRawInputData" => (&REAL_GET_RAW_INPUT_DATA, hook_get_raw_input_data as *const () as usize),
                "GetRawInputBuffer" => (&REAL_GET_RAW_INPUT_BUFFER, hook_get_raw_input_buffer as *const () as usize),
                "SetCursor" => (&REAL_SET_CURSOR, hook_set_cursor as *const () as usize),
                "SetCapture" => (&REAL_SET_CAPTURE, hook_set_capture as *const () as usize),
                "GetAsyncKeyState" => (&REAL_GET_ASYNC_KEY_STATE, hook_get_async_key_state as *const () as usize),
                _ => continue,
            };
            let iat_ptr = (base as usize + rva) as *mut usize;
            let mut old_prot = 0u32;
            if unsafe { VirtualProtect(iat_ptr as *mut c_void, size_of::<usize>(), PAGE_READWRITE, &mut old_prot) } == 0 {
                continue;
            }
            let orig = unsafe { *iat_ptr };
            if orig != 0 && orig != replacement {
                let _ = slot_store.compare_exchange(0, orig, Ordering::AcqRel, Ordering::Acquire);
                unsafe { *iat_ptr = replacement };
                patched += 1;
            }
            let mut tmp = 0u32;
            unsafe {
                VirtualProtect(iat_ptr as *mut c_void, size_of::<usize>(), old_prot, &mut tmp);
            }
        }
        patched
    }

    /// Patches the host executable (`larp.exe` / `vodka.exe`) and `SDL3.dll` / `SDL2.dll` `user32.dll`
    /// IAT slots so the game cannot re-center/hide/clip/capture the cursor or read raw mouse/keyboard
    /// input while a plugin UI holds focus. Does not affect WebView2 or `revived.dll`'s own imports.
    pub fn install_iat_hooks() -> usize {
        let mut total = patch_module_user32_iat(unsafe { GetModuleHandleW(std::ptr::null()) });
        for dll in ["SDL3.dll", "SDL2.dll"] {
            let wide: Vec<u16> = dll.encode_utf16().chain(Some(0)).collect();
            let h = unsafe { GetModuleHandleW(wide.as_ptr()) };
            if !h.is_null() {
                total += patch_module_user32_iat(h);
            }
        }
        total
    }

    unsafe extern "system" fn game_wndproc_hook(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        const WM_SETCURSOR: u32 = 0x0020;
        if msg == WM_SETCURSOR && has_cursor_focus() {
            let arrow = unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) };
            if !arrow.is_null() {
                unsafe { SetCursor(arrow) };
            }
            return 1;
        }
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
