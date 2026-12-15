//! Client Plugin UI subsystem (MyVived Phase 3):
//! - `input`: `FocusState` + Win32 `WndProc` subclass hook on `larp`'s game HWND (swallows keyboard/mouse
//!   while a plugin UI holds focus, with an emergency `Shift+Esc` release chord).
//! - `router`: offline-only `nui://` asset router backed by the SHA-256 verified `SyncedBundle`, strict
//!   CSP headers, and safe JS ↔ Luau IPC envelope framing.
//! - `nui` (Windows): dedicated UI thread hosting transparent WebView2 (`wry`) in an owned overlay window.

pub mod input;
pub mod router;
#[cfg(windows)]
pub mod nui;
