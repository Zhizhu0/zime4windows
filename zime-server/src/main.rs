#![windows_subsystem = "windows"]

mod candidate_ui;
mod clipboard_watch;
mod context_capture;
mod d2d_render;
mod input_inject;
mod pipe_server;
mod protocol;
mod session;
mod skin_media;
mod skin_render;
mod soft_keyboard;
mod status_bar;
mod toolbox_ui;
mod tray;
mod win_settings;

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows::core::{s, w, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, FreeLibrary, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT,
    WPARAM,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAGS_AND_ATTRIBUTES, FILE_GENERIC_READ,
    FILE_GENERIC_WRITE, FILE_SHARE_NONE, OPEN_EXISTING,
};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Threading::{CreateMutexW, GetCurrentThreadId};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_RCONTROL,
    VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, ChangeWindowMessageFilterEx, CreateWindowExW, DefWindowProcW, DispatchMessageW,
    FindWindowW, GetMessageW, GetWindowLongPtrW, PostMessageW, PostQuitMessage, PostThreadMessageW,
    RegisterClassExW, SetWindowLongPtrW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
    GWLP_USERDATA, KBDLLHOOKSTRUCT, MSG, MSGFLT_ALLOW, WH_KEYBOARD_LL, WM_COMMAND, WM_DESTROY,
    WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP, WNDCLASSEXW, WS_OVERLAPPEDWINDOW,
};
use zime_runtime::{icon, logger, start_settings_http_server, ZimeRuntime};

use crate::candidate_ui::CandidateWindow;
use crate::session::{EngineManager, SharedEngine, UiEvent};
use crate::soft_keyboard::SoftKeyboardWindow;
use crate::status_bar::StatusBarWindow;
use crate::toolbox_ui::ToolboxWindow;
use crate::tray::{MENU_ID_SETTINGS, MENU_ID_SOFT_KEYBOARD};
use crate::win_settings::{open_settings_window, WindowsSettingsHooks};

const WM_UI_EVENT: u32 = 0x8000 + 0x201;
const WM_EXTERNAL_CMD: u32 = 0x8000 + 0x202;
const WM_MOD_TAP: u32 = 0x8000 + 0x203;
const WM_OPEN_TOOLBOX_MENU: u32 = 0x8000 + 0x204;

static LL_HOST_HWND: AtomicUsize = AtomicUsize::new(0);
static LL_ARMED_MOD_VK: AtomicU16 = AtomicU16::new(0);
static LL_MOD_DOWN_MS: AtomicU64 = AtomicU64::new(0);
static LL_TOOLBOX_SPEC: std::sync::OnceLock<Mutex<Option<zime_runtime::ShortcutSpec>>> =
    std::sync::OnceLock::new();
static LL_TOOLBOX_LAST_MS: AtomicU64 = AtomicU64::new(0);

fn sync_ll_toolbox_spec(spec: Option<zime_runtime::ShortcutSpec>) {
    let lock = LL_TOOLBOX_SPEC.get_or_init(|| Mutex::new(None));
    if let Ok(mut g) = lock.lock() {
        *g = spec;
    }
}

#[inline]
fn modifier_family(vk: u16) -> Option<u8> {
    if vk == VK_SHIFT.0 || vk == VK_LSHIFT.0 || vk == VK_RSHIFT.0 {
        Some(1)
    } else if vk == VK_CONTROL.0 || vk == VK_LCONTROL.0 || vk == VK_RCONTROL.0 {
        Some(2)
    } else if vk == VK_MENU.0 || vk == VK_LMENU.0 || vk == VK_RMENU.0 {
        Some(3)
    } else {
        None
    }
}

/// Low-level Win32 keyboard hook fallback for reliable lone-modifier taps (Shift, Ctrl, Alt)
/// even inside apps whose TSF implementation suppresses modifier `OnTestKeyUp`.
unsafe extern "system" fn low_level_keyboard_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0 && lparam.0 != 0 {
        let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let is_injected = (kb.flags.0 & 0x10) != 0;
        if !is_injected {
            let msg = wparam.0 as u32;
            let vk = kb.vkCode as u16;
            let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;

            if let Some(fam) = modifier_family(vk) {
                let shift = (GetAsyncKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0;
                let ctrl = (GetAsyncKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
                let alt = (GetAsyncKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0;
                let win = (GetAsyncKeyState(VK_LWIN.0 as i32) as u16 & 0x8000) != 0
                    || (GetAsyncKeyState(VK_RWIN.0 as i32) as u16 & 0x8000) != 0;
                let other_mod = win
                    || match fam {
                        1 => ctrl || alt,
                        2 => shift || alt,
                        3 => shift || ctrl,
                        _ => true,
                    };

                if is_down {
                    let prev = LL_ARMED_MOD_VK.load(Ordering::Relaxed);
                    if other_mod {
                        LL_ARMED_MOD_VK.store(0, Ordering::Relaxed);
                    } else if prev == 0 {
                        LL_ARMED_MOD_VK.store(vk, Ordering::Relaxed);
                        LL_MOD_DOWN_MS.store(kb.time as u64, Ordering::Relaxed);
                    }
                } else if is_up {
                    let armed = LL_ARMED_MOD_VK.swap(0, Ordering::Relaxed);
                    if armed != 0 && modifier_family(armed) == Some(fam) && !other_mod {
                        let down_ms = LL_MOD_DOWN_MS.load(Ordering::Relaxed);
                        let elapsed = (kb.time as u64).wrapping_sub(down_ms);
                        if elapsed < 1500 {
                            let h_raw = LL_HOST_HWND.load(Ordering::Relaxed);
                            if h_raw != 0 {
                                let h = HWND(h_raw as *mut core::ffi::c_void);
                                let _ = PostMessageW(
                                    Some(h),
                                    WM_MOD_TAP,
                                    WPARAM(armed as usize),
                                    LPARAM(0),
                                );
                            }
                        }
                    }
                }
            } else if is_down {
                LL_ARMED_MOD_VK.store(0, Ordering::Relaxed);
                // Always catch the configured `open_toolbox` combo shortcut at the OS hook level
                // so it pops up instantaneously even if TSF hasn't synced `wants_ctrl_alt_combos`
                // or focus is outside a TSF edit control.
                if let Some(lock) = LL_TOOLBOX_SPEC.get() {
                    if let Ok(guard) = lock.try_lock() {
                        if let Some(spec) = guard.as_ref() {
                            if spec.uses_ctrl_or_alt_combo() {
                                let shift = (GetAsyncKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0;
                                let ctrl = (GetAsyncKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
                                let alt = (GetAsyncKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0;
                                let kc = zime_runtime::KeyCode::from_win32_vk(vk as u32, None);
                                let mods = zime_runtime::Modifiers { shift, ctrl, alt };
                                if spec.matches_combo(kc, mods) {
                                    let last = LL_TOOLBOX_LAST_MS.load(Ordering::Relaxed);
                                    let now_ms = kb.time as u64;
                                    if now_ms.wrapping_sub(last) > 220 {
                                        LL_TOOLBOX_LAST_MS.store(now_ms, Ordering::Relaxed);
                                        let h_raw = LL_HOST_HWND.load(Ordering::Relaxed);
                                        if h_raw != 0 {
                                            let h = HWND(h_raw as *mut core::ffi::c_void);
                                            let _ = PostMessageW(
                                                Some(h),
                                                WM_OPEN_TOOLBOX_MENU,
                                                WPARAM(0),
                                                LPARAM(0),
                                            );
                                            return LRESULT(1);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

struct AppUiState {
    shared_engine: SharedEngine,
    candidate_win: Box<CandidateWindow>,
    soft_kb_win: Box<SoftKeyboardWindow>,
    status_bar_win: Box<StatusBarWindow>,
    toolbox_win: Box<ToolboxWindow>,
    settings_port: u16,
    data_dir_provider: Arc<dyn Fn() -> PathBuf + Send + Sync>,
    event_queue: Arc<Mutex<VecDeque<UiEvent>>>,
}

fn main() {
    let args: Vec<String> = std::env::args().collect();

    // Utility CLI mode: generate multi-size zime.ico / zime_en.ico for embedding in zime-tsf.dll
    if let Some(pos) = args.iter().position(|a| a == "--generate-ico") {
        if let Some(out_path) = args.get(pos + 1) {
            let _ = icon::write_ico_file(&PathBuf::from(out_path));
        }
        return;
    }
    if let Some(pos) = args.iter().position(|a| a == "--generate-ico-en") {
        if let Some(out_path) = args.get(pos + 1) {
            let _ = icon::write_ico_file_mode(&PathBuf::from(out_path), true);
        }
        return;
    }

    let open_settings_on_start = args.iter().any(|a| a == "--settings");
    let open_softkb_on_start = args.iter().any(|a| a == "--softkb");
    let register_tip = args.iter().any(|a| a == "--register-tip");
    let register_tip_only = args.iter().any(|a| a == "--register-tip-only");

    if register_tip || register_tip_only {
        let _ = register_user_tsf_tip();
        if register_tip_only {
            return;
        }
    }

    if open_settings_on_start || open_softkb_on_start {
        let mut forwarded = false;
        if open_settings_on_start && try_forward_menu_via_pipe("settings") {
            forwarded = true;
        }
        if open_softkb_on_start && try_forward_menu_via_pipe("soft_keyboard") {
            forwarded = true;
        }
        if forwarded {
            return;
        }
    }

    std::panic::set_hook(Box::new(|info| {
        let msg = format!("Unhandled panic: {}", info);
        logger::log_line("PANIC", &msg);
        write_fallback_boot_log("PANIC", &msg);
    }));

    let single_instance_mutex: HANDLE;
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);

        let mutex_res = CreateMutexW(None, true, w!("Local\\ZimeImeServerSingleInstance"));
        let already_running = mutex_res.is_err() || GetLastError() == ERROR_ALREADY_EXISTS;
        if already_running {
            if let Ok(h) = mutex_res {
                let _ = CloseHandle(h);
            }
            let mut pipe_ok = false;
            if open_settings_on_start || open_softkb_on_start {
                for _ in 0..5 {
                    let mut sent = false;
                    if open_settings_on_start && try_forward_menu_via_pipe("settings") {
                        sent = true;
                    }
                    if open_softkb_on_start && try_forward_menu_via_pipe("soft_keyboard") {
                        sent = true;
                    }
                    if sent {
                        pipe_ok = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(80));
                }
            }
            if !pipe_ok {
                if let Ok(existing) = FindWindowW(w!("ZimeServerHostClass"), None) {
                    if open_settings_on_start {
                        let _ = PostMessageW(
                            Some(existing),
                            WM_EXTERNAL_CMD,
                            WPARAM(MENU_ID_SETTINGS),
                            LPARAM(0),
                        );
                    }
                    if open_softkb_on_start {
                        let _ = PostMessageW(
                            Some(existing),
                            WM_EXTERNAL_CMD,
                            WPARAM(MENU_ID_SOFT_KEYBOARD),
                            LPARAM(0),
                        );
                    }
                }
            }
            return;
        }
        single_instance_mutex = mutex_res.unwrap_or_default();
    }

    // Instant cold-start shell via zime-runtime; load dictionaries & N-gram LMs in background!
    let (engine_mgr, shared_runtime, app_root, packs_root, config_path) =
        match EngineManager::new_boot_shell() {
            Ok(x) => x,
            Err(e) => {
                let msg = format!("ZIME Engine boot shell error: {}", e);
                eprintln!("{}", msg);
                write_fallback_boot_log("BOOT-ERR", &msg);
                unsafe {
                    if !single_instance_mutex.is_invalid() {
                        let _ = CloseHandle(single_instance_mutex);
                    }
                }
                return;
            }
        };
    logger::init_logger(&app_root);
    let shared_engine: SharedEngine = Arc::new(Mutex::new(engine_mgr));
    let event_queue: Arc<Mutex<VecDeque<UiEvent>>> = Arc::new(Mutex::new(VecDeque::new()));

    // Start Named Pipe server immediately for zime-tsf.dll
    pipe_server::start_pipe_server(shared_engine.clone());

    let host_hwnd = match retry_boot_init("create_host_window", create_host_window) {
        Ok(h) => h,
        Err(e) => {
            logger::log_line("BOOT-ERR", &format!("create_host_window failed permanently: {}", e));
            unsafe {
                if !single_instance_mutex.is_invalid() {
                    let _ = CloseHandle(single_instance_mutex);
                }
            }
            return;
        }
    };

    let eq_clone = event_queue.clone();
    let hwnd_raw = host_hwnd.0 as usize;
    let notifier: Arc<dyn Fn(UiEvent) + Send + Sync> = Arc::new(move |ev: UiEvent| {
        if let Ok(mut q) = eq_clone.lock() {
            q.push_back(ev);
        }
        unsafe {
            let h = HWND(hwnd_raw as *mut core::ffi::c_void);
            let _ = PostMessageW(Some(h), WM_UI_EVENT, WPARAM(0), LPARAM(0));
        }
    });
    if let Ok(mut mgr) = shared_engine.lock() {
        mgr.set_ui_notifier(notifier.clone());
    }

    // Background asset preload via zime-runtime
    {
        let bg_engine = shared_engine.clone();
        let bg_app_root = app_root.clone();
        std::thread::spawn(move || {
            let t0 = std::time::Instant::now();
            match ZimeRuntime::preload_blocking(&bg_app_root, &packs_root, &config_path) {
                Ok(preloaded) => {
                    let elapsed = t0.elapsed().as_millis();
                    logger::log_line("BOOT", &format!("Background runtime loaded in {} ms", elapsed));
                    if let Ok(mut mgr) = bg_engine.lock() {
                        mgr.finish_background_load(preloaded);
                    }
                }
                Err(e) => {
                    logger::log_line("BOOT", &format!("Background runtime load failed: {}", e));
                    if let Ok(mut mgr) = bg_engine.lock() {
                        mgr.abort_background_load(&e);
                    }
                }
            }
        });
    }

    // Start cross-platform Settings HTTP server hosted by zime-runtime with Windows native hooks
    let toggle_notifier = notifier.clone();
    let toolbox_notifier = notifier.clone();
    let shared_port = Arc::new(AtomicU16::new(0));
    let data_dir_provider: Arc<dyn Fn() -> PathBuf + Send + Sync> = {
        let rt_ref = shared_runtime.clone();
        let fallback_root = app_root.clone();
        Arc::new(move || {
            rt_ref
                .lock()
                .map(|r| r.app_root().to_path_buf())
                .unwrap_or_else(|_| fallback_root.clone())
        })
    };
    let win_hooks = Arc::new(WindowsSettingsHooks::new(
        Arc::new(move || {
            toggle_notifier(UiEvent::ToggleSoftKeyboard);
        }),
        Arc::new(move |tab| {
            toolbox_notifier(UiEvent::OpenToolbox { tab, pinned: true });
        }),
        shared_port.clone(),
        data_dir_provider.clone(),
    ));
    let toolbox_runtime = shared_runtime.clone();
    let settings_port = start_settings_http_server(shared_runtime.clone(), win_hooks).unwrap_or(0);
    shared_port.store(settings_port, Ordering::Relaxed);
    clipboard_watch::start_clipboard_listener(shared_runtime.clone());
    if let Ok(rt) = shared_runtime.lock() {
        sync_ll_toolbox_spec(rt.open_toolbox_shortcut_spec());
    }

    // Start incremental Windows UIA context capturer feeding zime-runtime's ContextManager
    let ctx_capturer = Arc::new(context_capture::ContextCapturer::start(shared_engine.clone()));
    if let Ok(mut mgr) = shared_engine.lock() {
        let cap_clone = ctx_capturer.clone();
        mgr.set_context_trigger(Arc::new(move |force| cap_clone.trigger(force)));
    }

    let candidate_win = match retry_boot_init("CandidateWindow::new", || {
        CandidateWindow::new(shared_engine.clone())
    }) {
        Ok(w) => w,
        Err(e) => {
            logger::log_line("BOOT-ERR", &format!("CandidateWindow::new failed permanently: {}", e));
            unsafe {
                if !single_instance_mutex.is_invalid() {
                    let _ = CloseHandle(single_instance_mutex);
                }
            }
            return;
        }
    };
    let soft_kb_win = match retry_boot_init("SoftKeyboardWindow::new", || {
        SoftKeyboardWindow::new(shared_engine.clone())
    }) {
        Ok(w) => w,
        Err(e) => {
            logger::log_line("BOOT-ERR", &format!("SoftKeyboardWindow::new failed permanently: {}", e));
            unsafe {
                if !single_instance_mutex.is_invalid() {
                    let _ = CloseHandle(single_instance_mutex);
                }
            }
            return;
        }
    };

    let status_bar_win = match retry_boot_init("StatusBarWindow::new", || {
        StatusBarWindow::new(shared_engine.clone())
    }) {
        Ok(w) => w,
        Err(e) => {
            logger::log_line("BOOT-ERR", &format!("StatusBarWindow::new failed permanently: {}", e));
            unsafe {
                if !single_instance_mutex.is_invalid() {
                    let _ = CloseHandle(single_instance_mutex);
                }
            }
            return;
        }
    };

    let toolbox_win = match retry_boot_init("ToolboxWindow::new", || {
        ToolboxWindow::new(
            toolbox_runtime.clone(),
            shared_port.clone(),
            data_dir_provider.clone(),
        )
    }) {
        Ok(w) => w,
        Err(e) => {
            logger::log_line("BOOT-ERR", &format!("ToolboxWindow::new failed permanently: {}", e));
            unsafe {
                if !single_instance_mutex.is_invalid() {
                    let _ = CloseHandle(single_instance_mutex);
                }
            }
            return;
        }
    };

    let app_state = Box::new(AppUiState {
        shared_engine: shared_engine.clone(),
        candidate_win,
        soft_kb_win,
        status_bar_win,
        toolbox_win,
        settings_port,
        data_dir_provider: data_dir_provider.clone(),
        event_queue,
    });
    let state_ptr = Box::into_raw(app_state);
    unsafe {
        SetWindowLongPtrW(host_hwnd, GWLP_USERDATA, state_ptr as isize);
    }

    // Run WH_KEYBOARD_LL on a dedicated lock-free message-pump thread so UI rendering or
    // background engine reloads can NEVER stall system-wide keyboard input!
    LL_HOST_HWND.store(host_hwnd.0 as usize, Ordering::Relaxed);
    let ll_hook_tid = Arc::new(AtomicU32::new(0));
    let ll_tid_bg = ll_hook_tid.clone();
    let ll_thread = std::thread::spawn(move || unsafe {
        ll_tid_bg.store(GetCurrentThreadId(), Ordering::Relaxed);
        let hmod = GetModuleHandleW(None).ok().map(Into::into);
        let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), hmod, 0).ok();
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if let Some(h) = hook {
            let _ = UnhookWindowsHookEx(h);
        }
    });

    if open_settings_on_start && settings_port != 0 {
        open_settings_window(settings_port, &(data_dir_provider)());
    }
    if open_softkb_on_start {
        unsafe {
            let _ = PostMessageW(
                Some(host_hwnd),
                WM_EXTERNAL_CMD,
                WPARAM(MENU_ID_SOFT_KEYBOARD),
                LPARAM(0),
            );
        }
    }

    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        LL_HOST_HWND.store(0, Ordering::Relaxed);
        let tid = ll_hook_tid.load(Ordering::Relaxed);
        if tid != 0 {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        let _ = ll_thread.join();
        let _ = Box::from_raw(state_ptr);
        if !single_instance_mutex.is_invalid() {
            let _ = CloseHandle(single_instance_mutex);
        }
    }
}

/// Retry transient early-login initialization failures (e.g. D3D11/D2D/DirectWrite or desktop
/// subsystem still initializing right after Windows sign-in) with exponential backoff.
fn retry_boot_init<T, F>(step: &str, mut f: F) -> Result<T, String>
where
    F: FnMut() -> Result<T, String>,
{
    let delays_ms = [250u64, 500, 1000, 1500, 2000];
    let mut last_err = String::new();
    for attempt in 0..=delays_ms.len() {
        match f() {
            Ok(v) => {
                if attempt > 0 {
                    logger::log_line(
                        "BOOT",
                        &format!("{} succeeded on retry attempt {}", step, attempt),
                    );
                }
                return Ok(v);
            }
            Err(e) => {
                logger::log_line(
                    "BOOT-WARN",
                    &format!("{} attempt {} failed: {}", step, attempt + 1, e),
                );
                last_err = e;
                if let Some(&ms) = delays_ms.get(attempt) {
                    std::thread::sleep(Duration::from_millis(ms));
                }
            }
        }
    }
    Err(last_err)
}

/// Persist ZIME's TSF profile into the current interactive user's Windows 10/11 language list
/// (`HKCU\Control Panel\International\User Profile\zh-Hans-CN` and CTF SortOrder) via `input.dll`.
fn register_user_tsf_tip() -> bool {
    const TIP_ID: PCWSTR =
        w!("0804:{7B84F2C1-4E93-4D6A-9A2E-5C1F8B7D3E10}{7B84F2C1-4E93-4D6A-9A2E-5C1F8B7D3E11}");
    type InstallLayoutOrTipFn = unsafe extern "system" fn(PCWSTR, u32) -> i32;
    type InstallLayoutOrTipUserRegFn =
        unsafe extern "system" fn(PCWSTR, PCWSTR, PCWSTR, PCWSTR, u32) -> i32;

    unsafe {
        let Ok(hmod) = LoadLibraryW(w!("input.dll")) else {
            return false;
        };
        let mut ok = false;
        if let Some(proc) = GetProcAddress(hmod, s!("InstallLayoutOrTip")) {
            let f: InstallLayoutOrTipFn = std::mem::transmute(proc);
            ok = f(TIP_ID, 0) != 0;
        }
        if !ok {
            if let Some(proc) = GetProcAddress(hmod, s!("InstallLayoutOrTipUserReg")) {
                let f: InstallLayoutOrTipUserRegFn = std::mem::transmute(proc);
                ok = f(
                    PCWSTR::null(),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    TIP_ID,
                    0,
                ) != 0;
            }
        }
        let _ = FreeLibrary(hmod);
        ok
    }
}

fn write_fallback_boot_log(tag: &str, msg: &str) {
    let data_dir = std::env::var("ZIME_DATA_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("ZIME_APP_ROOT")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .map(PathBuf::from)
        .or_else(zime_runtime::packs::read_registry_data_dir)
        .unwrap_or_else(zime_runtime::packs::default_user_data_dir);
    let log_path = data_dir.join("logs").join("zime.log");
    if let Some(parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&log_path) {
        let _ = writeln!(f, "[FALLBACK][{}] {}", tag, msg);
    }
}

fn try_forward_menu_via_pipe(action: &str) -> bool {
    let pipe_w: Vec<u16> = OsStr::new(protocol::PIPE_NAME)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let payload = format!("{{\"cmd\":\"menu\",\"action\":\"{}\"}}\n", action);
    unsafe {
        let Ok(h) = CreateFileW(
            PCWSTR(pipe_w.as_ptr()),
            (FILE_GENERIC_READ | FILE_GENERIC_WRITE).0,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        ) else {
            return false;
        };
        let mut written: u32 = 0;
        let ok = WriteFile(h, Some(payload.as_bytes()), Some(&mut written), None).is_ok()
            && written as usize == payload.len();
        if ok {
            let mut resp = [0u8; 256];
            let mut read: u32 = 0;
            let _ = ReadFile(h, Some(&mut resp), Some(&mut read), None);
        }
        let _ = CloseHandle(h);
        ok
    }
}

fn create_host_window() -> Result<HWND, String> {
    unsafe {
        let hinst = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let class_name = w!("ZimeServerHostClass");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(host_wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassExW(&wc);

        let hwnd = CreateWindowExW(
            Default::default(),
            class_name,
            w!("ZIME Server Host"),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .map_err(|e| e.to_string())?;
        let _ = ChangeWindowMessageFilterEx(hwnd, WM_EXTERNAL_CMD, MSGFLT_ALLOW, None);
        Ok(hwnd)
    }
}

unsafe extern "system" fn host_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AppUiState;

    match msg {
        WM_COMMAND | WM_EXTERNAL_CMD if !ptr.is_null() => {
            let app = &*ptr;
            let cmd = wparam.0 & 0xFFFF;
            match cmd {
                MENU_ID_SETTINGS => {
                    if app.settings_port != 0 {
                        open_settings_window(app.settings_port, &(app.data_dir_provider)());
                    }
                }
                MENU_ID_SOFT_KEYBOARD => {
                    app.soft_kb_win.toggle();
                }
                _ => {}
            }
            return LRESULT(0);
        }
        WM_MOD_TAP if !ptr.is_null() => {
            let app = &*ptr;
            let vk = wparam.0 as u32;
            if let Ok(mut mgr) = app.shared_engine.lock() {
                mgr.handle_ll_modifier_tap(vk);
            }
            return LRESULT(0);
        }
        WM_OPEN_TOOLBOX_MENU if !ptr.is_null() => {
            let app = &*ptr;
            if let Ok(mut mgr) = app.shared_engine.lock() {
                mgr.toggle_toolbox_menu_external();
            }
            return LRESULT(0);
        }
        WM_UI_EVENT if !ptr.is_null() => {
            let app = &*ptr;
            let events: Vec<UiEvent> = if let Ok(mut q) = app.event_queue.lock() {
                q.drain(..).collect()
            } else {
                Vec::new()
            };
            let mut latest_cand: Option<protocol::CandidateViewState> = None;
            let mut need_refresh_cand = false;
            let mut need_open_settings = false;
            let mut open_toolbox_req: Option<(String, bool)> = None;
            let mut need_toggle_kb = false;
            let mut need_show_menu = false;
            let mut need_sync_kb = false;
            for ev in events {
                match ev {
                    UiEvent::CandidateChanged(state) => {
                        latest_cand = Some(state);
                        need_refresh_cand = false;
                    }
                    UiEvent::RefreshCandidate => {
                        latest_cand = None;
                        need_refresh_cand = true;
                    }
                    UiEvent::OpenSettings => {
                        need_open_settings = true;
                    }
                    UiEvent::OpenToolbox { tab, pinned } => {
                        open_toolbox_req = Some((tab, pinned));
                    }
                    UiEvent::ToggleSoftKeyboard => {
                        need_toggle_kb = true;
                    }
                    UiEvent::ShowContextMenu => {
                        need_show_menu = true;
                    }
                    UiEvent::ConfigChanged => {
                        need_sync_kb = true;
                    }
                }
            }
            if need_sync_kb {
                app.candidate_win.sync_skin();
                app.soft_kb_win.sync_from_engine();
                app.status_bar_win.sync_from_engine();
                if let Ok(mgr) = app.shared_engine.lock() {
                    sync_ll_toolbox_spec(mgr.open_toolbox_shortcut_spec());
                }
            }
            if need_refresh_cand {
                if let Ok(mgr) = app.shared_engine.lock() {
                    latest_cand = Some(mgr.view_state());
                }
            }
            if let Some(state) = latest_cand {
                app.candidate_win.update(state.clone());
                app.soft_kb_win.update_state(state.clone());
                app.status_bar_win.update_state(state);
            }
            if need_open_settings && app.settings_port != 0 {
                open_settings_window(app.settings_port, &(app.data_dir_provider)());
            }
            if let Some((tab, pinned)) = open_toolbox_req {
                let caret = app
                    .shared_engine
                    .lock()
                    .ok()
                    .map(|mgr| mgr.view_state().caret)
                    .unwrap_or([0; 4]);
                let parsed_tab = zime_runtime::ToolboxTab::from_str_lossy(&tab);
                app.toolbox_win.open(parsed_tab, caret, pinned);
            }
            if need_toggle_kb {
                app.soft_kb_win.toggle();
            }
            if need_show_menu {
                tray::show_context_menu(hwnd);
            }
            return LRESULT(0);
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}
