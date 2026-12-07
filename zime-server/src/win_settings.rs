use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use windows::core::{BOOL, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName, ShellExecuteW,
    FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowTextW, IsIconic, IsWindowVisible, SetForegroundWindow, ShowWindow,
    SW_RESTORE, SW_SHOWNORMAL,
};
use zime_runtime::PlatformSettingsHooks;

/// Thin Windows UI hook implementation supplied to `zime-runtime`'s cross-platform settings server.
pub struct WindowsSettingsHooks {
    on_toggle_soft_kb: Arc<dyn Fn() + Send + Sync>,
}

impl WindowsSettingsHooks {
    pub fn new(on_toggle_soft_kb: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self { on_toggle_soft_kb }
    }
}

impl PlatformSettingsHooks for WindowsSettingsHooks {
    fn toggle_soft_keyboard(&self) {
        (self.on_toggle_soft_kb)();
    }

    fn pick_file(
        &self,
        title: &str,
        initial: &str,
        filter: &str,
    ) -> Result<Option<String>, String> {
        pick_local_dialog(title, initial, false, filter)
    }

    fn pick_folder(&self, title: &str, initial: &str) -> Result<Option<String>, String> {
        pick_local_dialog(title, initial, true, "all")
    }
}

/// Focus existing Settings window or open a clean standalone desktop app window via Edge `--app`.
pub fn open_settings_window(port: u16) {
    if focus_existing_settings_window() {
        return;
    }

    let url = format!("http://127.0.0.1:{}/", port);
    let edge_candidates = [
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
    ];

    if let Some(edge) = edge_candidates.iter().find(|p| PathBuf::from(p).exists()) {
        let profile_dir = std::env::temp_dir().join("zime_settings_app_profile");
        let _ = std::fs::create_dir_all(&profile_dir);
        let _ = Command::new(edge)
            .arg(format!("--app={}", url))
            .arg(format!("--user-data-dir={}", profile_dir.display()))
            .arg("--window-size=1140,780")
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .spawn();
        return;
    }

    let open_w: Vec<u16> = OsStr::new("open").encode_wide().chain(Some(0)).collect();
    let url_w: Vec<u16> = OsStr::new(&url).encode_wide().chain(Some(0)).collect();
    unsafe {
        let _ = ShellExecuteW(
            None,
            PCWSTR(open_w.as_ptr()),
            PCWSTR(url_w.as_ptr()),
            None,
            None,
            SW_SHOWNORMAL,
        );
    }
}

fn pick_local_dialog(
    title: &str,
    initial: &str,
    folder_only: bool,
    filter: &str,
) -> Result<Option<String>, String> {
    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(Some(0)).collect()
    }
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let res = (|| -> Result<Option<String>, String> {
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)
                    .map_err(|e| format!("无法打开系统文件选择器: {}", e))?;
            let mut opts = dialog.GetOptions().unwrap_or_default();
            opts |= FOS_FORCEFILESYSTEM;
            if folder_only {
                opts |= FOS_PICKFOLDERS;
            } else {
                opts |= FOS_FILEMUSTEXIST;
            }
            let _ = dialog.SetOptions(opts);

            let title_w = to_wide(title);
            let _ = dialog.SetTitle(PCWSTR(title_w.as_ptr()));

            if !folder_only {
                let (name1, spec1) = match filter {
                    "dict" => ("词库文件 (*.tsv;*.yaml;*.txt)", "*.tsv;*.yaml;*.yml;*.txt"),
                    "ngram" => ("N-gram 二进制模型 (*.bin)", "*.bin"),
                    "corpus" => ("文本语料 (*.txt)", "*.txt"),
                    "json" => ("JSON 配置文件 (*.json)", "*.json"),
                    _ => ("所有文件 (*.*)", "*.*"),
                };
                let n1 = to_wide(name1);
                let s1 = to_wide(spec1);
                let n2 = to_wide("所有文件 (*.*)");
                let s2 = to_wide("*.*");
                let specs = if filter == "all" {
                    vec![COMDLG_FILTERSPEC {
                        pszName: PCWSTR(n1.as_ptr()),
                        pszSpec: PCWSTR(s1.as_ptr()),
                    }]
                } else {
                    vec![
                        COMDLG_FILTERSPEC {
                            pszName: PCWSTR(n1.as_ptr()),
                            pszSpec: PCWSTR(s1.as_ptr()),
                        },
                        COMDLG_FILTERSPEC {
                            pszName: PCWSTR(n2.as_ptr()),
                            pszSpec: PCWSTR(s2.as_ptr()),
                        },
                    ]
                };
                let _ = dialog.SetFileTypes(&specs);
            }

            let trimmed = initial.trim().trim_matches(|c| c == '"' || c == '\'');
            if !trimmed.is_empty() {
                let p = PathBuf::from(trimmed);
                let dir_to_open = if p.is_dir() {
                    Some(p)
                } else {
                    p.parent().filter(|d| d.is_dir()).map(|d| d.to_path_buf())
                };
                if let Some(d) = dir_to_open {
                    let dw = to_wide(&d.to_string_lossy());
                    if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(
                        PCWSTR(dw.as_ptr()),
                        None,
                    ) {
                        let _ = dialog.SetFolder(&item);
                    }
                }
            }

            if dialog.Show(None).is_err() {
                return Ok(None);
            }
            let item = dialog
                .GetResult()
                .map_err(|e| format!("获取选中路径失败: {}", e))?;
            let pwstr = item
                .GetDisplayName(SIGDN_FILESYSPATH)
                .map_err(|e| format!("读取路径字符串失败: {}", e))?;
            let chosen = pwstr.to_string().ok();
            CoTaskMemFree(Some(pwstr.0 as *const core::ffi::c_void));
            Ok(chosen)
        })();
        CoUninitialize();
        res
    }
}

fn focus_existing_settings_window() -> bool {
    let mut found = HWND::default();
    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }
        let mut buf = [0u16; 256];
        let len = GetWindowTextW(hwnd, &mut buf);
        if len > 0 {
            let title = String::from_utf16_lossy(&buf[..len as usize]);
            if title.contains("ZIME 输入法设置") {
                *(lparam.0 as *mut HWND) = hwnd;
                return BOOL(0);
            }
        }
        BOOL(1)
    }

    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(&mut found as *mut HWND as isize));
        if !found.0.is_null() {
            if IsIconic(found).as_bool() {
                let _ = ShowWindow(found, SW_RESTORE);
            }
            let _ = SetForegroundWindow(found);
            return true;
        }
    }
    false
}
