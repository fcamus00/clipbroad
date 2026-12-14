//! Windows: `tray-icon` adds the icon through a hidden window, whose messages (clicks, the menu,
//! Explorer restarting) arrive through the message loop of the thread that created it. A timer
//! wakes that loop, so it gets to draw new views at least every [`POLL_INTERVAL`]. A message from
//! another thread would not do: an open menu runs its own loop, which throws those away.
//!
//! The icon is black on a light taskbar and white on a dark one, like the icons of Windows itself.
//! The theme is read on each wake-up, so a change shows within [`POLL_INTERVAL`]. The theme change
//! message, `WM_SETTINGCHANGE`, goes straight to the windows of `tray-icon` and never reaches this
//! loop.

use std::ptr;
use std::sync::mpsc::Receiver;

use anyhow::Result;
use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MSG, SetTimer, TranslateMessage,
};
use windows_sys::w;

use super::{POLL_INTERVAL, draw_arrived};
use crate::menu::View;

pub struct EventLoop;

impl EventLoop {
    // It cannot fail here, but can on macOS.
    #[allow(clippy::unnecessary_wraps)]
    pub fn new() -> Result<Self> {
        Ok(Self)
    }

    /// Dispatches this thread's messages and draws the views that arrived after each one, and at
    /// least every [`POLL_INTERVAL`], until the daemon has ended.
    // Win32 FFI. It keeps `self` like on the other platforms, though the loop is just this
    // thread's.
    #[allow(unsafe_code, clippy::unused_self)]
    pub fn run(&self, views: &Receiver<View>, mut draw: impl FnMut(Option<&View>)) {
        let interval = u32::try_from(POLL_INTERVAL.as_millis()).unwrap_or(u32::MAX);
        // SAFETY: plain values. No window and no callback mean it posts WM_TIMER to this thread,
        // and the process ends soon after this loop, so the timer needs no cleanup.
        unsafe { SetTimer(ptr::null_mut(), 0, interval, None) };
        let mut message = MSG::default();
        while draw_arrived(views, &mut draw) {
            // SAFETY: `message` is a valid MSG to write to. A null window means every message of
            // this thread. Returns 0 for WM_QUIT and -1 on an error (invalid arguments, none here).
            let got = unsafe { GetMessageW(&raw mut message, ptr::null_mut(), 0, 0) };
            if got == 0 || got == -1 {
                break;
            }
            // SAFETY: `message` was just filled in by GetMessageW.
            unsafe {
                TranslateMessage(&raw const message);
                DispatchMessageW(&raw const message);
            }
        }
    }
}

/// Explorer hosts the icons. If it is not up yet at login, `tray-icon` adds the icon once it is.
pub fn check_host() {}

/// Black on a light taskbar, white on a dark one.
pub fn icon_color() -> [u8; 3] {
    if light_taskbar() {
        [0, 0, 0]
    } else {
        [0xff, 0xff, 0xff]
    }
}

/// Reads `SystemUsesLightTheme`, the theme of the taskbar (the apps' theme is a separate value).
/// Without it, as before Windows 10 1903, the taskbar is dark.
#[allow(unsafe_code)] // Win32 FFI.
fn light_taskbar() -> bool {
    let mut light: u32 = 0;
    let mut size = u32::BITS / 8;
    // SAFETY: the key and value names are NUL-terminated UTF-16 literals. `light` and `size` are
    // valid to write, and `size` is the byte size of `light`. RRF_RT_REG_DWORD makes it fail
    // instead of writing anything other than a DWORD, and a null type pointer is allowed.
    let result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("SystemUsesLightTheme"),
            RRF_RT_REG_DWORD,
            ptr::null_mut(),
            (&raw mut light).cast(),
            &raw mut size,
        )
    };
    result == ERROR_SUCCESS && light != 0
}
