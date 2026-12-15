//! Dedicated Windows UI thread hosting transparent WebView2 (`wry`) plugin overlays (MyVived Phase 3).
//!
//! - Owns a popup window (`ReVIvedNui`) parented/owned by `larp`'s game HWND, synchronized to its
//!   client rectangle and hidden whenever the game is minimized or unfocused.
//! - Click-through (`WS_EX_TRANSPARENT | WS_EX_NOACTIVATE`) while `FocusState` has no capture, so HUD
//!   overlays stay visible during gameplay without stealing focus.
//! - Interactive when a plugin calls `ui.setFocus(keyboard, cursor)`, paired with the `WndProc` gate in
//!   [`super::input`] (plus `Shift+Esc` emergency escape).
//! - Serves verified plugin HTML/CSS/JS strictly from memory via custom protocol `nui` + strict offline CSP.
//! - Gracefully disables itself if the WebView2 Runtime is not installed on the machine.

use std::collections::BTreeMap;
use std::num::NonZeroIsize;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use raw_window_handle::{HasWindowHandle, RawWindowHandle, Win32WindowHandle, WindowHandle};
use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, RECT, TRUE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
use windows_sys::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, EnumWindows, GetClassNameW, GetClientRect,
    GetForegroundWindow, GetWindow, GetWindowLongPtrW, GetWindowThreadProcessId, IsIconic, IsWindow,
    IsWindowVisible, LoadCursorW, PeekMessageW, RegisterClassExW, SetForegroundWindow, SetWindowLongPtrW,
    SetWindowPos, ShowWindow, TranslateMessage, GWL_EXSTYLE, GW_OWNER, IDC_ARROW, MSG, PM_REMOVE,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE,
    WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
};
use wry::{http, Rect as WryRect, WebView, WebViewBuilder};

use super::input;
use super::router::{build_dispatch_js, parse_ipc_envelope, NuiAssetRouter, BOOTSTRAP_JS, STRICT_CSP};
use crate::plugins::UiCommand;

const CLASS: &str = "ReVIvedNui";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

struct HwndOwner(HWND);

impl HasWindowHandle for HwndOwner {
    fn window_handle(&self) -> Result<WindowHandle<'_>, raw_window_handle::HandleError> {
        let nz = NonZeroIsize::new(self.0 as isize).ok_or(raw_window_handle::HandleError::Unavailable)?;
        let handle = Win32WindowHandle::new(nz);
        // SAFETY: `self.0` is a valid HWND for the lifetime of `&self`.
        Ok(unsafe { WindowHandle::borrow_raw(RawWindowHandle::Win32(handle)) })
    }
}

unsafe extern "system" fn nui_wndproc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(h, msg, w, l) }
}

struct Find {
    pid: u32,
    best: HWND,
    area: i64,
}

unsafe extern "system" fn enum_cb(h: HWND, l: LPARAM) -> BOOL {
    let f = unsafe { &mut *(l as *mut Find) };
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(h, &mut pid) };
    if pid != f.pid || unsafe { IsWindowVisible(h) } == 0 || !unsafe { GetWindow(h, GW_OWNER) }.is_null() {
        return TRUE;
    }
    let mut cls = [0u16; 64];
    let n = unsafe { GetClassNameW(h, cls.as_mut_ptr(), cls.len() as i32) } as usize;
    let cname = String::from_utf16_lossy(&cls[..n]);
    if cname == CLASS || cname == "ReVIvedOverlay" {
        return TRUE;
    }
    let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    unsafe { GetClientRect(h, &mut r) };
    let area = (r.right - r.left) as i64 * (r.bottom - r.top) as i64;
    if area > f.area {
        f.area = area;
        f.best = h;
    }
    TRUE
}

fn larp_window() -> Option<HWND> {
    let mut f = Find { pid: unsafe { GetCurrentProcessId() }, best: std::ptr::null_mut(), area: 0 };
    unsafe { EnumWindows(Some(enum_cb), &mut f as *mut Find as LPARAM) };
    (!f.best.is_null() && f.area >= 320 * 180).then_some(f.best)
}

fn set_click_through(hwnd: HWND, click_through: bool) {
    unsafe {
        let mut ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if click_through {
            ex |= WS_EX_TRANSPARENT | WS_EX_NOACTIVATE;
        } else {
            ex &= !(WS_EX_TRANSPARENT | WS_EX_NOACTIVATE);
        }
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex as isize);
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED | SWP_NOACTIVATE,
        );
    }
}

/// Starts the dedicated WebView2 NUI thread. Safe to call early (waits for `larp`'s window).
pub fn start(log: impl Fn(String) + Send + 'static) {
    let _ = std::thread::Builder::new()
        .name("revived-nui".into())
        .spawn(move || run(log));
}

fn run(log: impl Fn(String)) {
    unsafe {
        let _ = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
    }

    let inst = unsafe { GetModuleHandleW(std::ptr::null()) };
    let class = wide(CLASS);
    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(nui_wndproc),
        hInstance: inst,
        hCursor: unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) },
        lpszClassName: class.as_ptr(),
        ..unsafe { std::mem::zeroed() }
    };
    if unsafe { RegisterClassExW(&wc) } == 0 {
        log("nui: RegisterClassExW failed; plugin UIs disabled".into());
        unsafe { CoUninitialize() };
        return;
    }

    let owner = loop {
        if let Some(h) = larp_window() {
            break h;
        }
        std::thread::sleep(Duration::from_millis(500));
    };

    if input::hook::install(owner) {
        let iat = input::hook::install_iat_hooks();
        log(format!("nui: WndProc input focus gate installed ({iat} user32 IAT hooks)"));
    } else {
        let iat = input::hook::install_iat_hooks();
        log(format!("nui: WndProc hook failed; installed {iat} user32 IAT hooks"));
    }

    let title = wide("ReVIved NUI");
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE,
            class.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            0,
            0,
            16,
            16,
            owner,
            std::ptr::null_mut(),
            inst,
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        log("nui: CreateWindowExW failed; plugin UIs disabled".into());
        input::hook::uninstall();
        unsafe { CoUninitialize() };
        return;
    }

    let router = Arc::new(RwLock::new(NuiAssetRouter::new(None)));
    let mut views: BTreeMap<String, (WebView, bool)> = BTreeMap::new();
    let mut webview_failed = false;
    let mut last_rect = (0i32, 0i32, 0i32, 0i32);
    let mut visible_window = false;
    let mut interactive = false;
    let mut focus_plugin: Option<String> = None;

    loop {
        if unsafe { IsWindow(owner) } == 0 {
            break;
        }

        // Pump Win32 messages for WebView2.
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        while unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        // Handle emergency Shift+Esc focus release from WndProc hook or WebView2 IPC.
        if input::take_emergency_release() {
            if interactive {
                interactive = false;
                set_click_through(hwnd, true);
                unsafe {
                    SetForegroundWindow(owner);
                }
            }
            for (plugin, (wv, vis)) in &mut views {
                if *vis {
                    *vis = false;
                    let _ = wv.set_visible(false);
                    let _ = wv.evaluate_script("window.dispatchEvent(new MessageEvent('message', { data: { type: '__escape' } }));");
                    if let Ok(mut q) = crate::game::UI_MESSAGES_IN.lock() {
                        q.push((plugin.clone(), "close".into(), b"{}".to_vec()));
                    }
                }
            }
        }

        // Refresh verified asset bundle if Phase 2 finished a new sync.
        if let Some(bundle) = crate::game::UI_BUNDLE_IN.lock().ok().and_then(|mut b| b.take()) {
            if let Ok(mut r) = router.write() {
                r.set_bundle(Some(bundle));
            }
        }

        // Drain UI commands from client Luau scripts.
        let cmds: Vec<UiCommand> = crate::game::UI_COMMANDS_OUT
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();

        for cmd in cmds {
            match cmd {
                UiCommand::LoadPage { plugin, entry_path } => {
                    if webview_failed {
                        continue;
                    }
                    let url = NuiAssetRouter::page_url(&plugin, &entry_path);
                    let r_clone = Arc::clone(&router);
                    let p_ipc = plugin.clone();
                    let w = last_rect.2.max(16) as u32;
                    let h = last_rect.3.max(16) as u32;
                    let built = WebViewBuilder::new()
                        .with_transparent(true)
                        .with_visible(false)
                        .with_bounds(WryRect {
                            position: wry::dpi::LogicalPosition::new(0, 0).into(),
                            size: wry::dpi::PhysicalSize::new(w, h).into(),
                        })
                        .with_initialization_script(BOOTSTRAP_JS)
                        .with_navigation_handler(|nav| NuiAssetRouter::is_allowed_navigation(&nav))
                        .with_custom_protocol("nui".into(), move |_id, req| {
                            let uri = req.uri().to_string();
                            let resp = r_clone
                                .read()
                                .map(|r| r.resolve(&uri))
                                .unwrap_or(super::router::AssetResponse {
                                    status: 500,
                                    content_type: "text/plain",
                                    body: b"router lock error".to_vec(),
                                });
                            http::Response::builder()
                                .status(resp.status)
                                .header("Content-Type", resp.content_type)
                                .header("Content-Security-Policy", STRICT_CSP)
                                .body(std::borrow::Cow::Owned(resp.body))
                                .unwrap_or_else(|_| http::Response::new(std::borrow::Cow::Borrowed(&[][..])))
                        })
                        .with_ipc_handler(move |req| {
                            if let Some((channel, payload)) = parse_ipc_envelope(req.body()) {
                                if channel == "__escape" {
                                    input::trigger_emergency_release();
                                    return;
                                }
                                if let Ok(mut q) = crate::game::UI_MESSAGES_IN.lock() {
                                    if q.len() < 128 {
                                        q.push((p_ipc.clone(), channel, payload));
                                    }
                                }
                            }
                        })
                        .with_url(&url)
                        .build_as_child(&HwndOwner(hwnd));
                    match built {
                        Ok(wv) => {
                            views.insert(plugin, (wv, false));
                        }
                        Err(e) => {
                            webview_failed = true;
                            log(format!("nui: WebView2 unavailable ({e}); falling back to Scaleform alerts"));
                        }
                    }
                }
                UiCommand::Show { plugin, visible } => {
                    if let Some((wv, vis)) = views.get_mut(&plugin) {
                        *vis = visible;
                        let _ = wv.set_visible(visible);
                    }
                }
                UiCommand::SetFocus { plugin, keyboard, cursor } => {
                    let want = keyboard || cursor;
                    input::set_focus(if want { Some(plugin.as_str()) } else { None }, keyboard, cursor);
                    focus_plugin = want.then_some(plugin.clone());
                    if interactive != want {
                        interactive = want;
                        set_click_through(hwnd, !want);
                        if want {
                            if visible_window {
                                unsafe { SetForegroundWindow(hwnd) };
                                if let Some((wv, _)) = views.get(&plugin) {
                                    let _ = wv.focus();
                                }
                            }
                        } else {
                            if !views.values().any(|(_, v)| *v) && visible_window {
                                visible_window = false;
                                unsafe { ShowWindow(hwnd, SW_HIDE) };
                            }
                            unsafe { SetForegroundWindow(owner) };
                        }
                    }
                }
                UiCommand::Send { plugin, json } => {
                    if let Some((wv, _)) = views.get(&plugin) {
                        if let Some(js) = build_dispatch_js(&json) {
                            let _ = wv.evaluate_script(&js);
                        }
                    }
                }
                UiCommand::ClearAll => {
                    views.clear();
                    if interactive {
                        interactive = false;
                        set_click_through(hwnd, true);
                    }
                    input::release_all();
                }
            }
        }

        // Synchronize overlay window position, size and visibility with `larp`'s window.
        let any_view_visible = views.values().any(|(_, v)| *v);
        let fg = unsafe { GetForegroundWindow() };
        let mut fg_pid = 0u32;
        if !fg.is_null() {
            unsafe { GetWindowThreadProcessId(fg, &mut fg_pid) };
        }
        let our_fg = fg_pid == unsafe { GetCurrentProcessId() };
        let show_now = any_view_visible && our_fg && unsafe { IsIconic(owner) } == 0;

        if show_now {
            let mut rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
            unsafe { GetClientRect(owner, &mut rc) };
            let mut pt = POINT { x: 0, y: 0 };
            unsafe { ClientToScreen(owner, &mut pt) };
            let w = (rc.right - rc.left).max(16);
            let h = (rc.bottom - rc.top).max(16);
            let cur = (pt.x, pt.y, w, h);
            if cur != last_rect || !visible_window {
                let newly_shown = !visible_window;
                last_rect = cur;
                visible_window = true;
                let flags = if interactive && newly_shown {
                    SWP_NOZORDER | SWP_SHOWWINDOW
                } else {
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW
                };
                unsafe {
                    SetWindowPos(hwnd, std::ptr::null_mut(), pt.x, pt.y, w, h, flags);
                }
                let bounds = WryRect {
                    position: wry::dpi::LogicalPosition::new(0, 0).into(),
                    size: wry::dpi::PhysicalSize::new(w as u32, h as u32).into(),
                };
                for (wv, _) in views.values() {
                    let _ = wv.set_bounds(bounds);
                }
                if interactive && newly_shown {
                    unsafe { SetForegroundWindow(hwnd) };
                    if let Some(p) = focus_plugin.as_deref() {
                        if let Some((wv, _)) = views.get(p) {
                            let _ = wv.focus();
                        }
                    }
                }
            }
        } else if visible_window {
            visible_window = false;
            unsafe { ShowWindow(hwnd, SW_HIDE) };
            if interactive {
                interactive = false;
                set_click_through(hwnd, true);
                input::release_all();
            }
        }

        std::thread::sleep(Duration::from_millis(8));
    }

    views.clear();
    input::release_all();
    input::hook::uninstall();
    unsafe { CoUninitialize() };
}
