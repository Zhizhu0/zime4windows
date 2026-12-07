#![windows_subsystem = "windows"]

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, CreateSolidBrush, DeleteObject, FillRect, GetSysColor, SetBkMode, SetTextColor,
    COLOR_BTNFACE, FONT_CHARSET, FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION, FONT_QUALITY,
    FW_BOLD, FW_NORMAL, HBRUSH, HDC, HFONT, TRANSPARENT,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    InitCommonControlsEx, ICC_PROGRESS_CLASS, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX,
    PBM_SETPOS, PBM_SETRANGE32,
};
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName, FOS_FORCEFILESYSTEM,
    FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetSystemMetrics, GetWindowLongPtrW, GetWindowTextLengthW, GetWindowTextW, LoadCursorW,
    MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassExW, SendMessageW,
    SetWindowLongPtrW, SetWindowTextW, ShowWindow, TranslateMessage, BM_GETCHECK, BM_SETCHECK,
    BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_PUSHBUTTON, CS_HREDRAW, CS_VREDRAW, ES_AUTOHSCROLL,
    ES_AUTOVSCROLL, ES_MULTILINE, ES_READONLY, GWLP_USERDATA, IDC_ARROW, IDYES, MB_ICONERROR,
    MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK, MB_YESNO, MSG, SM_CXSCREEN, SM_CYSCREEN, SW_SHOW,
    WINDOW_STYLE, WM_COMMAND, WM_CTLCOLORSTATIC, WM_DESTROY, WM_PAINT, WM_SETFONT, WNDCLASSEXW,
    WS_BORDER, WS_CAPTION, WS_CHILD, WS_EX_CLIENTEDGE, WS_MINIMIZEBOX, WS_SYSMENU, WS_TABSTOP,
    WS_VISIBLE, WS_VSCROLL,
};

use zime_installer::engine::{
    default_data_dir, default_install_dir, detect_existing_install, run_install, run_uninstall,
    wide_null, ExistingInstall, InstallOptions, APP_DISPLAY_NAME, APP_VERSION,
};
use zime_installer::modules::{detect_modules, ModuleId, ModuleStatus};

const IDC_EDIT_INSTALL_DIR: isize = 1001;
const IDC_BTN_BROWSE_INSTALL: isize = 1002;
const IDC_EDIT_DATA_DIR: isize = 1003;
const IDC_BTN_BROWSE_DATA: isize = 1004;
const IDC_CHK_SHORTCUTS: isize = 1005;
const IDC_CHK_LAUNCH: isize = 1006;
const IDC_PROGRESS: isize = 1007;
const IDC_LOG_BOX: isize = 1008;
const IDC_BTN_ACTION: isize = 1009;
const IDC_BTN_CLOSE: isize = 1010;
const IDC_STATIC_BANNER: isize = 1011;
const IDC_STATIC_NOTICE: isize = 1012;
const IDC_STATIC_MODS_HDR: isize = 1013;
const IDC_BTN_MODS_ALL: isize = 1014;
const IDC_BTN_MODS_CLEAR: isize = 1015;
const IDC_CHK_MOD_BASE: isize = 1100;

const EN_CHANGE_CODE: usize = 0x0300;
const EM_SETSEL_MSG: u32 = 0x00B1;
const EM_SCROLLCARET_MSG: u32 = 0x00B7;

const WM_INSTALL_UPDATE: u32 = 0x8000 + 0x301;
const WM_INSTALL_DONE: u32 = 0x8000 + 0x302;

struct ProgressPayload {
    percent: u32,
    logs: Vec<String>,
    live_status: String,
    finished: bool,
    success: bool,
    final_msg: String,
}

struct InstallerUi {
    hwnd: HWND,
    h_install_edit: HWND,
    h_data_edit: HWND,
    h_btn_browse_inst: HWND,
    h_btn_browse_data: HWND,
    h_mods_hdr: HWND,
    h_btn_mods_all: HWND,
    h_btn_mods_clear: HWND,
    h_mod_checks: Vec<(ModuleId, HWND)>,
    mod_statuses: Vec<ModuleStatus>,
    h_chk_shortcuts: HWND,
    h_chk_launch: HWND,
    h_progress: HWND,
    h_log: HWND,
    h_btn_action: HWND,
    h_btn_close: HWND,
    font_title: HFONT,
    font_sub: HFONT,
    font_ui: HFONT,
    font_mono: HFONT,
    bg_brush: HBRUSH,
    banner_brush: HBRUSH,
    busy: bool,
    completed: bool,
    uninstall_mode: bool,
    shared: Arc<Mutex<ProgressPayload>>,
}

impl Drop for InstallerUi {
    fn drop(&mut self) {
        unsafe {
            for f in [self.font_title, self.font_sub, self.font_ui, self.font_mono] {
                if !f.0.is_null() {
                    let _ = DeleteObject(f.into());
                }
            }
            if !self.bg_brush.0.is_null() {
                let _ = DeleteObject(self.bg_brush.into());
            }
            if !self.banner_brush.0.is_null() {
                let _ = DeleteObject(self.banner_brush.into());
            }
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let uninstall_mode = args.iter().any(|a| a.eq_ignore_ascii_case("--uninstall"));
    let silent_mode = args.iter().any(|a| a.eq_ignore_ascii_case("--silent"));

    if silent_mode {
        run_cli_silent(&args, uninstall_mode);
        return;
    }

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let icc = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_STANDARD_CLASSES | ICC_PROGRESS_CLASS,
        };
        let _ = InitCommonControlsEx(&icc);
    }

    let existing = detect_existing_install();

    if uninstall_mode {
        let kept = existing
            .data_dir
            .clone()
            .unwrap_or_else(default_data_dir);
        let inst = existing
            .install_dir
            .clone()
            .or_else(|| existing.com_dll_path.as_ref().and_then(|p| p.parent().map(|d| d.to_path_buf())))
            .unwrap_or_else(default_install_dir);
        let prompt = format!(
            "确定要卸载 {} 吗？\n\n• 将移除程序目录中的程序文件：\n  {}\n\n• 以下用户数据目录将完整保留（绝不删除）：\n  {}",
            APP_DISPLAY_NAME,
            inst.display(),
            kept.display()
        );
        let prompt_w = wide_null(&prompt);
        let title_w = wide_null("卸载 ZIME 输入法");
        let ans = unsafe {
            MessageBoxW(
                None,
                PCWSTR(prompt_w.as_ptr()),
                PCWSTR(title_w.as_ptr()),
                MB_YESNO | MB_ICONQUESTION,
            )
        };
        if ans != IDYES {
            unsafe { CoUninitialize() };
            return;
        }
    }

    run_gui(existing, uninstall_mode);
    unsafe { CoUninitialize() };
}

fn run_cli_silent(args: &[String], uninstall_mode: bool) {
    if uninstall_mode {
        let res = run_uninstall(&mut |_p, _msg| {});
        if res.is_err() {
            std::process::exit(1);
        }
        return;
    }

    let existing = detect_existing_install();
    let get_arg = |flag: &str| -> Option<String> {
        args.iter()
            .position(|a| a.eq_ignore_ascii_case(flag))
            .and_then(|i| args.get(i + 1))
            .cloned()
    };

    let install_dir = get_arg("--install-dir")
        .map(PathBuf::from)
        .or(existing.install_dir)
        .unwrap_or_else(default_install_dir);
    let data_dir = get_arg("--data-dir")
        .map(PathBuf::from)
        .or(existing.data_dir)
        .unwrap_or_else(default_data_dir);
    let no_shortcuts = args.iter().any(|a| a.eq_ignore_ascii_case("--no-shortcuts"));
    let no_launch = args.iter().any(|a| a.eq_ignore_ascii_case("--no-launch"));
    let download_missing = args
        .iter()
        .any(|a| a.eq_ignore_ascii_case("--download-missing"));

    let mut selected_modules: Vec<ModuleId> = Vec::new();
    if let Some(raw_list) = get_arg("--modules") {
        for part in raw_list.split(',') {
            if let Some(m) = ModuleId::from_cli_key(part) {
                if !selected_modules.contains(&m) {
                    selected_modules.push(m);
                }
            }
        }
    } else if download_missing {
        for st in detect_modules(&data_dir) {
            if !st.installed {
                selected_modules.push(st.id);
            }
        }
    }

    let opts = InstallOptions {
        install_dir,
        data_dir,
        create_shortcuts: !no_shortcuts,
        launch_after_install: !no_launch,
        open_settings_on_launch: false,
        selected_modules,
    };
    if run_install(&opts, &mut |_p, _msg, _live| {}).is_err() {
        std::process::exit(1);
    }
}

fn pick_folder(owner: HWND, initial: &str, title: &str) -> Option<String> {
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let opts = dialog.GetOptions().ok()?;
        let _ = dialog.SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM);

        let title_w = wide_null(title);
        let _ = dialog.SetTitle(PCWSTR(title_w.as_ptr()));

        let trimmed = initial.trim();
        if !trimmed.is_empty() {
            let init_w = wide_null(trimmed);
            if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(
                PCWSTR(init_w.as_ptr()),
                None,
            ) {
                let _ = dialog.SetFolder(&item);
            }
        }

        if dialog.Show(Some(owner)).is_err() {
            return None;
        }
        let result = dialog.GetResult().ok()?;
        let pwstr = result.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let chosen = pwstr.to_string().ok();
        CoTaskMemFree(Some(pwstr.0 as *const core::ffi::c_void));
        chosen
    }
}

fn get_edit_text(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len + 1) as usize];
        let got = GetWindowTextW(hwnd, &mut buf);
        String::from_utf16_lossy(&buf[..got as usize]).trim().to_string()
    }
}

fn set_font(hwnd: HWND, font: HFONT) {
    unsafe {
        let _ = SendMessageW(hwnd, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
    }
}

fn make_font(height_px: i32, bold: bool, face: &str) -> HFONT {
    let face_w = wide_null(face);
    unsafe {
        CreateFontW(
            -height_px,
            0,
            0,
            0,
            if bold { FW_BOLD.0 as i32 } else { FW_NORMAL.0 as i32 },
            0,
            0,
            0,
            FONT_CHARSET(1), // DEFAULT_CHARSET
            FONT_OUTPUT_PRECISION(0),
            FONT_CLIP_PRECISION(0),
            FONT_QUALITY(5), // CLEARTYPE_QUALITY
            0,
            PCWSTR(face_w.as_ptr()),
        )
    }
}

fn run_gui(existing: ExistingInstall, uninstall_mode: bool) {
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let class_name = w!("ZimeSetupMainWindow");
        let bg_brush = CreateSolidBrush(COLORREF(GetSysColor(COLOR_BTNFACE)));
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: bg_brush,
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassExW(&wc);

        let win_title = if uninstall_mode {
            format!("卸载 {} v{}", APP_DISPLAY_NAME, APP_VERSION)
        } else {
            format!("{} v{} 安装程序", APP_DISPLAY_NAME, APP_VERSION)
        };
        let win_title_w = wide_null(&win_title);

        let base_w = 640;
        let base_h = if uninstall_mode { 360 } else { 672 };
        let sx = GetSystemMetrics(SM_CXSCREEN);
        let sy = GetSystemMetrics(SM_CYSCREEN);

        let hwnd = CreateWindowExW(
            Default::default(),
            class_name,
            PCWSTR(win_title_w.as_ptr()),
            WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
            (sx - base_w) / 2,
            (sy - base_h) / 2,
            base_w,
            base_h,
            None,
            None,
            Some(hinst),
            None,
        )
        .expect("CreateWindowExW failed");

        let dpi = GetDpiForWindow(hwnd).max(96) as f32;
        let sc = |v: i32| -> i32 { ((v as f32) * dpi / 96.0).round() as i32 };

        // Resize window to DPI-scaled dimensions and recenter
        let scaled_w = sc(base_w);
        let scaled_h = sc(base_h);
        let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowPos(
            hwnd,
            None,
            (sx - scaled_w) / 2,
            (sy - scaled_h) / 2,
            scaled_w,
            scaled_h,
            Default::default(),
        );

        let font_title = make_font(sc(20), true, "Microsoft YaHei UI");
        let font_sub = make_font(sc(13), false, "Microsoft YaHei UI");
        let font_ui = make_font(sc(14), false, "Microsoft YaHei UI");
        let font_mono = make_font(sc(12), false, "Consolas");
        let banner_brush = CreateSolidBrush(COLORREF(0x00F1E8E0)); // subtle warm indigo-tinted tint (BGR)

        let mk_ctrl = |cls: PCWSTR,
                       txt: &str,
                       ex: windows::Win32::UI::WindowsAndMessaging::WINDOW_EX_STYLE,
                       style: WINDOW_STYLE,
                       x: i32,
                       y: i32,
                       w_: i32,
                       h_: i32,
                       id: isize|
         -> HWND {
            let tw = wide_null(txt);
            CreateWindowExW(
                ex,
                cls,
                PCWSTR(tw.as_ptr()),
                WS_CHILD | WS_VISIBLE | style,
                sc(x),
                sc(y),
                sc(w_),
                sc(h_),
                Some(hwnd),
                Some(windows::Win32::UI::WindowsAndMessaging::HMENU(id as *mut core::ffi::c_void)),
                Some(hinst),
                None,
            )
            .unwrap_or_default()
        };

        // Top header banner text
        let header_title = if uninstall_mode {
            "正在卸载 ZIME 无模式智能输入法"
        } else {
            "ZIME 无模式智能输入法 · 安装向导"
        };
        let h_hdr = mk_ctrl(w!("STATIC"), header_title, Default::default(), Default::default(), 22, 16, 580, 28, IDC_STATIC_BANNER);
        set_font(h_hdr, font_title);

        let header_sub = if uninstall_mode {
            "将注销系统输入法并移除程序文件，所有用户配置、词库与个人词典将完整保留"
        } else {
            "程序与用户数据完全分离 · 可按需勾选自动下载未安装模块包，或安装后在设置中心管理"
        };
        let h_sub = mk_ctrl(w!("STATIC"), header_sub, Default::default(), Default::default(), 22, 46, 580, 20, IDC_STATIC_BANNER);
        set_font(h_sub, font_sub);

        let mut h_install_edit = HWND::default();
        let mut h_data_edit = HWND::default();
        let mut h_btn_browse_inst = HWND::default();
        let mut h_btn_browse_data = HWND::default();
        let mut h_mods_hdr = HWND::default();
        let mut h_btn_mods_all = HWND::default();
        let mut h_btn_mods_clear = HWND::default();
        let mut h_mod_checks: Vec<(ModuleId, HWND)> = Vec::new();
        let mut mod_statuses: Vec<ModuleStatus> = Vec::new();
        let mut h_chk_shortcuts = HWND::default();
        let mut h_chk_launch = HWND::default();

        let progress_y;
        let log_y;
        let log_h;
        let btn_y;

        if !uninstall_mode {
            // Existing install detection notice
            let notice = if existing.has_existing_program() {
                let old_loc = existing
                    .com_dll_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .or_else(|| existing.install_dir.as_ref().map(|p| p.display().to_string()))
                    .unwrap_or_default();
                format!("检测到旧版 ZIME（{}），安装将自动卸载旧版程序并完整保留全部用户文件。", old_loc)
            } else {
                "全新安装：已自动检测未安装的模块包（默认不勾选），勾选后安装时将自动下载并启用。".to_string()
            };
            let h_notice = mk_ctrl(w!("STATIC"), &notice, Default::default(), Default::default(), 22, 82, 580, 34, IDC_STATIC_NOTICE);
            set_font(h_notice, font_sub);

            // Install dir
            let h_l1 = mk_ctrl(w!("STATIC"), "程序安装目录（可修改）：", Default::default(), Default::default(), 22, 124, 300, 20, 0);
            set_font(h_l1, font_ui);

            let init_inst = existing
                .install_dir
                .clone()
                .unwrap_or_else(default_install_dir);
            h_install_edit = mk_ctrl(
                w!("EDIT"),
                &init_inst.to_string_lossy(),
                WS_EX_CLIENTEDGE,
                WINDOW_STYLE(ES_AUTOHSCROLL as u32) | WS_TABSTOP,
                22,
                148,
                482,
                28,
                IDC_EDIT_INSTALL_DIR,
            );
            set_font(h_install_edit, font_ui);
            h_btn_browse_inst = mk_ctrl(
                w!("BUTTON"),
                "浏览...",
                Default::default(),
                WINDOW_STYLE(BS_PUSHBUTTON as u32) | WS_TABSTOP,
                512,
                147,
                90,
                30,
                IDC_BTN_BROWSE_INSTALL,
            );
            set_font(h_btn_browse_inst, font_ui);

            // User data dir
            let h_l2 = mk_ctrl(
                w!("STATIC"),
                "用户数据目录（独立于程序目录，卸载/升级绝不删除，可修改）：",
                Default::default(),
                Default::default(),
                22,
                186,
                580,
                20,
                0,
            );
            set_font(h_l2, font_ui);

            let init_data = existing
                .data_dir
                .clone()
                .unwrap_or_else(default_data_dir);
            h_data_edit = mk_ctrl(
                w!("EDIT"),
                &init_data.to_string_lossy(),
                WS_EX_CLIENTEDGE,
                WINDOW_STYLE(ES_AUTOHSCROLL as u32) | WS_TABSTOP,
                22,
                210,
                482,
                28,
                IDC_EDIT_DATA_DIR,
            );
            set_font(h_data_edit, font_ui);
            h_btn_browse_data = mk_ctrl(
                w!("BUTTON"),
                "浏览...",
                Default::default(),
                WINDOW_STYLE(BS_PUSHBUTTON as u32) | WS_TABSTOP,
                512,
                209,
                90,
                30,
                IDC_BTN_BROWSE_DATA,
            );
            set_font(h_btn_browse_data, font_ui);

            // Optional module packs auto-detection section (default ALL UNCHECKED)
            mod_statuses = detect_modules(&init_data);
            let missing_cnt = mod_statuses.iter().filter(|s| !s.installed).count();
            let mods_hdr_text = format_modules_header(missing_cnt);
            h_mods_hdr = mk_ctrl(
                w!("STATIC"),
                &mods_hdr_text,
                Default::default(),
                Default::default(),
                22,
                250,
                420,
                20,
                IDC_STATIC_MODS_HDR,
            );
            set_font(h_mods_hdr, font_ui);

            h_btn_mods_all = mk_ctrl(
                w!("BUTTON"),
                "全选未安装",
                Default::default(),
                WINDOW_STYLE(BS_PUSHBUTTON as u32) | WS_TABSTOP,
                448,
                247,
                84,
                24,
                IDC_BTN_MODS_ALL,
            );
            set_font(h_btn_mods_all, font_sub);
            let _ = EnableWindow(h_btn_mods_all, missing_cnt > 0);

            h_btn_mods_clear = mk_ctrl(
                w!("BUTTON"),
                "清空",
                Default::default(),
                WINDOW_STYLE(BS_PUSHBUTTON as u32) | WS_TABSTOP,
                538,
                247,
                64,
                24,
                IDC_BTN_MODS_CLEAR,
            );
            set_font(h_btn_mods_clear, font_sub);
            let _ = EnableWindow(h_btn_mods_clear, missing_cnt > 0);

            for (idx, st) in mod_statuses.iter().enumerate() {
                let (x, y, w_) = if idx < 5 {
                    (26, 276 + (idx as i32) * 24, 282)
                } else {
                    (318, 276 + ((idx - 5) as i32) * 24, 284)
                };
                let chk = mk_ctrl(
                    w!("BUTTON"),
                    &st.checkbox_label(),
                    Default::default(),
                    WINDOW_STYLE(BS_AUTOCHECKBOX as u32) | WS_TABSTOP,
                    x,
                    y,
                    w_,
                    22,
                    IDC_CHK_MOD_BASE + idx as isize,
                );
                set_font(chk, font_sub);
                // Strictly default UNCHECKED; disable already-installed modules
                let _ = SendMessageW(chk, BM_SETCHECK, Some(WPARAM(0)), Some(LPARAM(0)));
                let _ = EnableWindow(chk, !st.installed);
                h_mod_checks.push((st.id, chk));
            }

            // Standard installer checkboxes
            h_chk_shortcuts = mk_ctrl(
                w!("BUTTON"),
                "创建「开始菜单」快捷方式（ZIME 设置 / 软键盘 / 卸载）",
                Default::default(),
                WINDOW_STYLE(BS_AUTOCHECKBOX as u32) | WS_TABSTOP,
                22,
                404,
                560,
                22,
                IDC_CHK_SHORTCUTS,
            );
            set_font(h_chk_shortcuts, font_ui);
            let _ = SendMessageW(h_chk_shortcuts, BM_SETCHECK, Some(WPARAM(1)), Some(LPARAM(0)));

            h_chk_launch = mk_ctrl(
                w!("BUTTON"),
                "安装完成后启动 ZIME 后台服务并打开设置中心",
                Default::default(),
                WINDOW_STYLE(BS_AUTOCHECKBOX as u32) | WS_TABSTOP,
                22,
                430,
                560,
                22,
                IDC_CHK_LAUNCH,
            );
            set_font(h_chk_launch, font_ui);
            let _ = SendMessageW(h_chk_launch, BM_SETCHECK, Some(WPARAM(1)), Some(LPARAM(0)));

            progress_y = 460;
            log_y = 486;
            log_h = 92;
            btn_y = 590;
        } else {
            progress_y = 88;
            log_y = 118;
            log_h = 152;
            btn_y = 282;
        }

        let h_progress = mk_ctrl(
            w!("msctls_progress32"),
            "",
            Default::default(),
            Default::default(),
            22,
            progress_y,
            580,
            18,
            IDC_PROGRESS,
        );
        let _ = SendMessageW(h_progress, PBM_SETRANGE32, Some(WPARAM(0)), Some(LPARAM(100)));

        let h_log = mk_ctrl(
            w!("EDIT"),
            if uninstall_mode {
                "准备卸载 ZIME...\r\n"
            } else {
                "请确认安装目录与用户数据目录后，点击「开始安装」。\r\n"
            },
            WS_EX_CLIENTEDGE,
            WINDOW_STYLE((ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32) | WS_VSCROLL | WS_BORDER,
            22,
            log_y,
            580,
            log_h,
            IDC_LOG_BOX,
        );
        set_font(h_log, font_mono);

        let action_label = if uninstall_mode { "正在卸载..." } else { "开始安装" };
        let h_btn_action = mk_ctrl(
            w!("BUTTON"),
            action_label,
            Default::default(),
            WINDOW_STYLE(BS_DEFPUSHBUTTON as u32) | WS_TABSTOP,
            396,
            btn_y,
            104,
            32,
            IDC_BTN_ACTION,
        );
        set_font(h_btn_action, font_ui);

        let h_btn_close = mk_ctrl(
            w!("BUTTON"),
            if uninstall_mode { "关闭" } else { "取消" },
            Default::default(),
            WINDOW_STYLE(BS_PUSHBUTTON as u32) | WS_TABSTOP,
            508,
            btn_y,
            94,
            32,
            IDC_BTN_CLOSE,
        );
        set_font(h_btn_close, font_ui);

        let shared = Arc::new(Mutex::new(ProgressPayload {
            percent: 0,
            logs: Vec::new(),
            live_status: String::new(),
            finished: false,
            success: false,
            final_msg: String::new(),
        }));

        let ui = Box::new(InstallerUi {
            hwnd,
            h_install_edit,
            h_data_edit,
            h_btn_browse_inst,
            h_btn_browse_data,
            h_mods_hdr,
            h_btn_mods_all,
            h_btn_mods_clear,
            h_mod_checks,
            mod_statuses,
            h_chk_shortcuts,
            h_chk_launch,
            h_progress,
            h_log,
            h_btn_action,
            h_btn_close,
            font_title,
            font_sub,
            font_ui,
            font_mono,
            bg_brush,
            banner_brush,
            busy: false,
            completed: false,
            uninstall_mode,
            shared,
        });
        let ptr = Box::into_raw(ui);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);

        let _ = ShowWindow(hwnd, SW_SHOW);

        if uninstall_mode {
            start_uninstall_worker(&mut *ptr);
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = Box::from_raw(ptr);
    }
}

fn format_modules_header(missing_cnt: usize) -> String {
    if missing_cnt == 0 {
        "可选模块包（检测到全部核心模块均已安装）：".to_string()
    } else {
        format!(
            "可选模块包（检测到 {} 项未安装，默认不勾选，勾选后自动下载）：",
            missing_cnt
        )
    }
}

fn refresh_module_detection(ui: &mut InstallerUi) {
    if ui.uninstall_mode || ui.h_mod_checks.is_empty() {
        return;
    }
    let data_dir_str = get_edit_text(ui.h_data_edit);
    let data_dir = if data_dir_str.is_empty() {
        default_data_dir()
    } else {
        PathBuf::from(data_dir_str)
    };
    let statuses = detect_modules(&data_dir);
    let missing_cnt = statuses.iter().filter(|s| !s.installed).count();

    unsafe {
        if !ui.h_mods_hdr.0.is_null() {
            let hdr_w = wide_null(&format_modules_header(missing_cnt));
            let _ = SetWindowTextW(ui.h_mods_hdr, PCWSTR(hdr_w.as_ptr()));
        }
        let allow_bulk = !ui.busy && !ui.completed && missing_cnt > 0;
        if !ui.h_btn_mods_all.0.is_null() {
            let _ = EnableWindow(ui.h_btn_mods_all, allow_bulk);
        }
        if !ui.h_btn_mods_clear.0.is_null() {
            let _ = EnableWindow(ui.h_btn_mods_clear, allow_bulk);
        }

        for ((_, chk), st) in ui.h_mod_checks.iter().zip(statuses.iter()) {
            let lbl_w = wide_null(&st.checkbox_label());
            let _ = SetWindowTextW(*chk, PCWSTR(lbl_w.as_ptr()));
            if st.installed {
                let _ = SendMessageW(*chk, BM_SETCHECK, Some(WPARAM(0)), Some(LPARAM(0)));
                let _ = EnableWindow(*chk, false);
            } else {
                let _ = EnableWindow(*chk, !ui.busy && !ui.completed);
            }
        }
    }
    ui.mod_statuses = statuses;
}

fn set_all_missing_modules_checked(ui: &InstallerUi, checked: bool) {
    if ui.busy || ui.completed || ui.uninstall_mode {
        return;
    }
    unsafe {
        for ((_, chk), st) in ui.h_mod_checks.iter().zip(ui.mod_statuses.iter()) {
            if !st.installed {
                let val = if checked { 1 } else { 0 };
                let _ = SendMessageW(*chk, BM_SETCHECK, Some(WPARAM(val)), Some(LPARAM(0)));
            }
        }
    }
}

fn set_controls_enabled(ui: &InstallerUi, enabled: bool) {
    let missing_cnt = ui.mod_statuses.iter().filter(|s| !s.installed).count();
    unsafe {
        for h in [
            ui.h_install_edit,
            ui.h_data_edit,
            ui.h_btn_browse_inst,
            ui.h_btn_browse_data,
            ui.h_chk_shortcuts,
            ui.h_chk_launch,
            ui.h_btn_action,
            ui.h_btn_close,
        ] {
            if !h.0.is_null() {
                let _ = EnableWindow(h, enabled);
            }
        }
        if !ui.h_btn_mods_all.0.is_null() {
            let _ = EnableWindow(ui.h_btn_mods_all, enabled && missing_cnt > 0);
        }
        if !ui.h_btn_mods_clear.0.is_null() {
            let _ = EnableWindow(ui.h_btn_mods_clear, enabled && missing_cnt > 0);
        }
        for ((_, chk), st) in ui.h_mod_checks.iter().zip(ui.mod_statuses.iter()) {
            if !chk.0.is_null() {
                let _ = EnableWindow(*chk, enabled && !st.installed);
            }
        }
    }
}

fn start_install_worker(ui: &mut InstallerUi) {
    let install_dir = get_edit_text(ui.h_install_edit);
    let data_dir = get_edit_text(ui.h_data_edit);
    if install_dir.is_empty() || data_dir.is_empty() {
        let msg = wide_null("请填写有效的程序安装目录和用户数据目录。");
        let title = wide_null("路径不能为空");
        unsafe {
            MessageBoxW(
                Some(ui.hwnd),
                PCWSTR(msg.as_ptr()),
                PCWSTR(title.as_ptr()),
                MB_OK | MB_ICONERROR,
            );
        }
        return;
    }

    let create_shortcuts = unsafe { SendMessageW(ui.h_chk_shortcuts, BM_GETCHECK, None, None).0 != 0 };
    let launch_after = unsafe { SendMessageW(ui.h_chk_launch, BM_GETCHECK, None, None).0 != 0 };
    let mut selected_modules: Vec<ModuleId> = Vec::new();
    for ((mod_id, chk), st) in ui.h_mod_checks.iter().zip(ui.mod_statuses.iter()) {
        if !st.installed {
            let is_checked = unsafe { SendMessageW(*chk, BM_GETCHECK, None, None).0 != 0 };
            if is_checked {
                selected_modules.push(*mod_id);
            }
        }
    }

    ui.busy = true;
    set_controls_enabled(ui, false);
    if let Ok(mut st) = ui.shared.lock() {
        st.percent = 0;
        st.logs.clear();
        st.live_status.clear();
        st.finished = false;
    }

    let opts = InstallOptions {
        install_dir: PathBuf::from(install_dir),
        data_dir: PathBuf::from(data_dir),
        create_shortcuts,
        launch_after_install: launch_after,
        open_settings_on_launch: launch_after,
        selected_modules,
    };
    let shared = ui.shared.clone();
    let hwnd_raw = ui.hwnd.0 as usize;

    thread::spawn(move || {
        let res = run_install(&opts, &mut |pct, msg_opt, live_opt| {
            if let Ok(mut st) = shared.lock() {
                st.percent = pct;
                if let Some(msg) = msg_opt {
                    st.logs.push(msg.to_string());
                }
                if let Some(live) = live_opt {
                    st.live_status = live.to_string();
                }
            }
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(hwnd_raw as *mut core::ffi::c_void)),
                    WM_INSTALL_UPDATE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        });
        if let Ok(mut st) = shared.lock() {
            st.finished = true;
            st.live_status.clear();
            match res {
                Ok(report) => {
                    st.percent = 100;
                    st.success = true;
                    let mut mod_summary = String::new();
                    if !report.succeeded.is_empty() {
                        mod_summary.push_str(&format!(
                            "\n\n已自动下载并启用 {} 个模块包。",
                            report.succeeded.len()
                        ));
                    }
                    if !report.failed.is_empty() {
                        let names: Vec<&str> = report.failed.iter().map(|(m, _)| m.title()).collect();
                        mod_summary.push_str(&format!(
                            "\n以下 {} 个模块包下载失败（可在设置中心重试）：\n{}",
                            report.failed.len(),
                            names.join("、")
                        ));
                    }
                    st.final_msg = format!(
                        "{} 安装成功！\n\n程序目录：{}\n用户数据目录：{}{} \n\n提示：按 Win + Space 即可切换至「ZIME 无模式智能输入法」。",
                        APP_DISPLAY_NAME,
                        opts.install_dir.display(),
                        opts.data_dir.display(),
                        mod_summary
                    );
                }
                Err(e) => {
                    st.success = false;
                    st.logs.push(format!("错误: {}", e));
                    st.final_msg = format!("安装失败：\n{}", e);
                }
            }
        }
        unsafe {
            let _ = PostMessageW(
                Some(HWND(hwnd_raw as *mut core::ffi::c_void)),
                WM_INSTALL_DONE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    });
}

fn start_uninstall_worker(ui: &mut InstallerUi) {
    ui.busy = true;
    set_controls_enabled(ui, false);
    if let Ok(mut st) = ui.shared.lock() {
        st.percent = 0;
        st.logs.clear();
        st.live_status.clear();
        st.finished = false;
    }
    let shared = ui.shared.clone();
    let hwnd_raw = ui.hwnd.0 as usize;

    thread::spawn(move || {
        let res = run_uninstall(&mut |pct, msg| {
            if let Ok(mut st) = shared.lock() {
                st.percent = pct;
                st.logs.push(msg.to_string());
            }
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(hwnd_raw as *mut core::ffi::c_void)),
                    WM_INSTALL_UPDATE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        });
        if let Ok(mut st) = shared.lock() {
            st.finished = true;
            match res {
                Ok(kept) => {
                    st.percent = 100;
                    st.success = true;
                    let kept_str = kept
                        .map(|p| p.display().to_string())
                        .unwrap_or_default();
                    st.final_msg = format!(
                        "{} 已成功卸载。\n\n您的所有用户配置、词库与个人词典均已完整保留在：\n{}",
                        APP_DISPLAY_NAME, kept_str
                    );
                }
                Err(e) => {
                    st.success = false;
                    st.logs.push(format!("错误: {}", e));
                    st.final_msg = format!("卸载失败：\n{}", e);
                }
            }
        }
        unsafe {
            let _ = PostMessageW(
                Some(HWND(hwnd_raw as *mut core::ffi::c_void)),
                WM_INSTALL_DONE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    });
}

fn refresh_progress_ui(ui: &InstallerUi) {
    let (pct, text) = if let Ok(st) = ui.shared.lock() {
        let mut t = st.logs.join("\r\n");
        if !st.live_status.is_empty() {
            if !t.is_empty() {
                t.push_str("\r\n");
            }
            t.push_str(&st.live_status);
        }
        (st.percent, t)
    } else {
        return;
    };
    unsafe {
        let _ = SendMessageW(ui.h_progress, PBM_SETPOS, Some(WPARAM(pct as usize)), Some(LPARAM(0)));
        let tw = wide_null(&text);
        let _ = SetWindowTextW(ui.h_log, PCWSTR(tw.as_ptr()));
        let len = tw.len().saturating_sub(1);
        let _ = SendMessageW(ui.h_log, EM_SETSEL_MSG, Some(WPARAM(len)), Some(LPARAM(len as isize)));
        let _ = SendMessageW(ui.h_log, EM_SCROLLCARET_MSG, None, None);
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut InstallerUi;

    match msg {
        WM_CTLCOLORSTATIC if !ptr.is_null() => {
            let ui = &*ptr;
            let hdc = HDC(wparam.0 as *mut core::ffi::c_void);
            let ctrl = HWND(lparam.0 as *mut core::ffi::c_void);
            let id = windows::Win32::UI::WindowsAndMessaging::GetDlgCtrlID(ctrl) as isize;
            SetBkMode(hdc, TRANSPARENT);
            if id == IDC_STATIC_BANNER {
                SetTextColor(hdc, COLORREF(0x004A2B1D));
                return LRESULT(ui.banner_brush.0 as isize);
            }
            if id == IDC_STATIC_NOTICE {
                SetTextColor(hdc, COLORREF(0x00155A9A));
            }
            return LRESULT(ui.bg_brush.0 as isize);
        }
        WM_PAINT if !ptr.is_null() => {
            let ui = &*ptr;
            let mut ps = windows::Win32::Graphics::Gdi::PAINTSTRUCT::default();
            let hdc = windows::Win32::Graphics::Gdi::BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut rc);
            let dpi = GetDpiForWindow(hwnd).max(96) as f32;
            let banner_rc = RECT {
                left: 0,
                top: 0,
                right: rc.right,
                bottom: ((74.0 * dpi / 96.0).round()) as i32,
            };
            FillRect(hdc, &banner_rc, ui.banner_brush);
            let _ = windows::Win32::Graphics::Gdi::EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        WM_COMMAND if !ptr.is_null() => {
            let ui = &mut *ptr;
            let id = (wparam.0 & 0xFFFF) as isize;
            let notify = (wparam.0 >> 16) & 0xFFFF;
            match id {
                IDC_BTN_BROWSE_INSTALL => {
                    let cur = get_edit_text(ui.h_install_edit);
                    if let Some(chosen) = pick_folder(hwnd, &cur, "选择 ZIME 程序安装目录") {
                        let w = wide_null(&chosen);
                        let _ = SetWindowTextW(ui.h_install_edit, PCWSTR(w.as_ptr()));
                    }
                }
                IDC_BTN_BROWSE_DATA => {
                    let cur = get_edit_text(ui.h_data_edit);
                    if let Some(chosen) = pick_folder(hwnd, &cur, "选择 ZIME 用户数据目录") {
                        let w = wide_null(&chosen);
                        let _ = SetWindowTextW(ui.h_data_edit, PCWSTR(w.as_ptr()));
                        refresh_module_detection(ui);
                    }
                }
                IDC_EDIT_DATA_DIR if notify == EN_CHANGE_CODE => {
                    if !ui.busy && !ui.completed {
                        refresh_module_detection(ui);
                    }
                }
                IDC_BTN_MODS_ALL => {
                    set_all_missing_modules_checked(ui, true);
                }
                IDC_BTN_MODS_CLEAR => {
                    set_all_missing_modules_checked(ui, false);
                }
                IDC_BTN_ACTION => {
                    if ui.completed {
                        let _ = DestroyWindow(hwnd);
                    } else if !ui.busy && !ui.uninstall_mode {
                        start_install_worker(ui);
                    }
                }
                IDC_BTN_CLOSE => {
                    if !ui.busy {
                        let _ = DestroyWindow(hwnd);
                    }
                }
                _ => {}
            }
            return LRESULT(0);
        }
        WM_INSTALL_UPDATE if !ptr.is_null() => {
            refresh_progress_ui(&*ptr);
            return LRESULT(0);
        }
        WM_INSTALL_DONE if !ptr.is_null() => {
            let ui = &mut *ptr;
            refresh_progress_ui(ui);
            ui.busy = false;
            let (success, final_msg) = if let Ok(st) = ui.shared.lock() {
                (st.success, st.final_msg.clone())
            } else {
                (false, String::new())
            };
            if success {
                ui.completed = true;
                refresh_module_detection(ui);
                let done_lbl = wide_null("完成");
                let _ = SetWindowTextW(ui.h_btn_action, PCWSTR(done_lbl.as_ptr()));
                let _ = EnableWindow(ui.h_btn_action, true);
                let _ = EnableWindow(ui.h_btn_close, true);
                let msg_w = wide_null(&final_msg);
                let title_w = wide_null(if ui.uninstall_mode { "卸载完成" } else { "安装完成" });
                MessageBoxW(
                    Some(hwnd),
                    PCWSTR(msg_w.as_ptr()),
                    PCWSTR(title_w.as_ptr()),
                    MB_OK | MB_ICONINFORMATION,
                );
            } else {
                set_controls_enabled(ui, true);
                let msg_w = wide_null(&final_msg);
                let title_w = wide_null(if ui.uninstall_mode { "卸载失败" } else { "安装失败" });
                MessageBoxW(
                    Some(hwnd),
                    PCWSTR(msg_w.as_ptr()),
                    PCWSTR(title_w.as_ptr()),
                    MB_OK | MB_ICONERROR,
                );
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
