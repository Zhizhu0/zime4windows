use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, PostMessageW, SetForegroundWindow,
    TrackPopupMenuEx, MF_STRING, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTBUTTON, WM_NULL,
};

pub const MENU_ID_SETTINGS: usize = 1001;
pub const MENU_ID_SOFT_KEYBOARD: usize = 1002;

fn wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

/// Show the clean 2-option right-click context menu when user right-clicks
/// the native Windows TSF Taskbar Input Indicator (`GUID_LBI_INPUTMODE`):
///   1. 设置
///   2. 软键盘
pub fn show_context_menu(hwnd: HWND) {
    unsafe {
        let Ok(hmenu) = CreatePopupMenu() else {
            return;
        };
        let label_settings = wide_null("设置");
        let label_softkb = wide_null("软键盘");

        let _ = AppendMenuW(
            hmenu,
            MF_STRING,
            MENU_ID_SETTINGS,
            PCWSTR(label_settings.as_ptr()),
        );
        let _ = AppendMenuW(
            hmenu,
            MF_STRING,
            MENU_ID_SOFT_KEYBOARD,
            PCWSTR(label_softkb.as_ptr()),
        );

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenuEx(
            hmenu,
            (TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON).0,
            pt.x,
            pt.y,
            hwnd,
            None,
        );
        let _ = PostMessageW(Some(hwnd), WM_NULL, Default::default(), Default::default());
        let _ = DestroyMenu(hmenu);
    }
}
