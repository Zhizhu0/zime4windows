use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use windows::core::{BOOL, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromRect, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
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
    CreateWindowExW, DestroyWindow, EnumWindows, GetCursorPos, GetForegroundWindow, GetWindowRect,
    GetWindowTextW, IsIconic, IsWindow, IsWindowVisible, IsZoomed, SetForegroundWindow,
    SetWindowPos, ShowWindow, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SW_RESTORE,
    SW_SHOWMAXIMIZED, SW_SHOWNORMAL, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use zime_runtime::PlatformSettingsHooks;

/// Thin Windows UI hook implementation supplied to `zime-runtime`'s cross-platform settings server.
pub struct WindowsSettingsHooks {
    on_toggle_soft_kb: Arc<dyn Fn() + Send + Sync>,
    on_open_toolbox: Arc<dyn Fn(String) + Send + Sync>,
    settings_port: Arc<AtomicU16>,
    data_dir_provider: Arc<dyn Fn() -> PathBuf + Send + Sync>,
}

impl WindowsSettingsHooks {
    pub fn new(
        on_toggle_soft_kb: Arc<dyn Fn() + Send + Sync>,
        on_open_toolbox: Arc<dyn Fn(String) + Send + Sync>,
        settings_port: Arc<AtomicU16>,
        data_dir_provider: Arc<dyn Fn() -> PathBuf + Send + Sync>,
    ) -> Self {
        Self {
            on_toggle_soft_kb,
            on_open_toolbox,
            settings_port,
            data_dir_provider,
        }
    }
}

static LAST_TARGET_HWND: AtomicUsize = AtomicUsize::new(0);

fn capture_target_foreground_hwnd() {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            return;
        }
        let mut buf = [0u16; 256];
        let len = GetWindowTextW(fg, &mut buf);
        if len > 0 {
            let title = String::from_utf16_lossy(&buf[..len as usize]);
            if title.contains("ZIME 小工具")
                || title.contains("ZIME 输入法设置")
                || title.contains("ZIME 皮肤编辑器")
            {
                return;
            }
        }
        LAST_TARGET_HWND.store(fg.0 as usize, Ordering::Relaxed);
    }
}

fn commit_to_last_target_window(text: &str) -> Result<(), String> {
    if text.is_empty() {
        return Ok(());
    }
    let raw = LAST_TARGET_HWND.load(Ordering::Relaxed);
    if raw == 0 {
        return Err("未记录到目标输入窗口".to_string());
    }
    let hwnd = HWND(raw as *mut core::ffi::c_void);
    if unsafe { !IsWindow(Some(hwnd)).as_bool() } {
        return Err("目标输入窗口已关闭".to_string());
    }
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let _ = SetForegroundWindow(hwnd);
    }
    std::thread::sleep(Duration::from_millis(50));
    crate::input_inject::send_unicode_text(text);
    Ok(())
}

impl PlatformSettingsHooks for WindowsSettingsHooks {
    fn toggle_soft_keyboard(&self) {
        (self.on_toggle_soft_kb)();
    }

    fn open_skin_editor(&self, skin_id: Option<&str>) {
        let port = self.settings_port.load(Ordering::Relaxed);
        if port != 0 {
            let url = build_skin_editor_url(port, skin_id);
            let data_dir = (self.data_dir_provider)();
            open_url_app_window(&url, 1360, 860, &data_dir);
        }
    }

    fn open_toolbox(&self, tab: &str) {
        (self.on_open_toolbox)(tab.to_string());
    }

    fn copy_text(&self, text: &str) -> Result<(), String> {
        crate::clipboard_watch::set_clipboard_text(text)
    }

    fn copy_image_file(&self, path: &std::path::Path) -> Result<(), String> {
        crate::clipboard_watch::set_clipboard_image_from_png(path)
    }

    fn commit_text_to_target(&self, text: &str) -> Result<(), String> {
        commit_to_last_target_window(text)
    }

    fn render_skin_preview(
        &self,
        skin_json: &str,
        skin_dir: Option<&std::path::Path>,
        surface: &str,
        dark: bool,
    ) -> Result<Vec<u8>, String> {
        let pkg: zime_runtime::skin::SkinPackage =
            serde_json::from_str(skin_json).map_err(|e| format!("皮肤 JSON 解析失败: {}", e))?;
        crate::skin_render::render_preview_png(&pkg, skin_dir, surface, dark)
    }

    fn import_skin_package(
        &self,
        zskin_path: &str,
        skins_root: &std::path::Path,
    ) -> Result<String, String> {
        crate::skin_media::import_zskin_zip(std::path::Path::new(zskin_path), skins_root)
    }

    fn export_skin_package(
        &self,
        skin: &zime_runtime::skin::SkinPackage,
        skin_dir: Option<&std::path::Path>,
        out_path: &str,
    ) -> Result<(), String> {
        crate::skin_media::export_zskin_zip(skin, skin_dir, std::path::Path::new(out_path))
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

/// Controlled storage locations for the Settings / Skin Editor standalone window.
/// Everything lives strictly under the active user `data_dir` (`config/` & `cache/settings_ui/`),
/// never under `%TEMP%` or other uncontrolled system directories.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SettingsUiPaths {
    config_dir: PathBuf,
    profile_dir: PathBuf,
}

impl SettingsUiPaths {
    fn from_data_dir(data_dir: &Path) -> Self {
        Self {
            config_dir: data_dir.join("config"),
            profile_dir: data_dir.join("cache").join("settings_ui"),
        }
    }
}

const EDGE_DISABLED_FEATURES: &str = "OptimizationGuideModelDownloading,OptimizationHintsFetching,OptimizationTargetPrediction,msEdgeWallet,msShopping,msEdgeSidebarV2,msProvenanceData,msEdgeFRE,msEdgeMouseGestureDefaultEnabled,msEdgeMouseGestureSupported";
const LEGACY_TEMP_PROFILE_DIR: &str = "zime_settings_app_profile";

/// Disable Microsoft Edge's shell-level right-click Mouse Gestures inside our isolated `--app`
/// profile so right-drag inside the Image Editor performs stepless rotation instead of triggering
/// Edge's blue gesture trail. Does NOT touch the user's normal Edge profile or registry.
fn ensure_edge_profile_disables_mouse_gestures(profile_dir: &Path) {
    let default_dir = profile_dir.join("Default");
    let prefs_path = default_dir.join("Preferences");
    let _ = std::fs::create_dir_all(&default_dir);
    let mut root: serde_json::Value = std::fs::read_to_string(&prefs_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .filter(|v: &serde_json::Value| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}));
    if let Some(obj) = root.as_object_mut() {
        let edge_entry = obj
            .entry("edge".to_string())
            .or_insert_with(|| serde_json::json!({}));
        if let Some(edge_obj) = edge_entry.as_object_mut() {
            let mg = edge_obj
                .entry("mouse_gesture".to_string())
                .or_insert_with(|| serde_json::json!({}));
            if let Some(mg_obj) = mg.as_object_mut() {
                mg_obj.insert("enabled".to_string(), serde_json::Value::Bool(false));
            }
        }
    }
    if let Ok(json) = serde_json::to_string(&root) {
        let _ = std::fs::write(&prefs_path, json);
    }
}

/// Migrate saved window placement from the legacy `%TEMP%\zime_settings_app_profile` directory
/// into `<data_dir>\config\`, then remove the uncontrolled legacy directory best-effort.
fn migrate_legacy_temp_profile_from(legacy_dir: &Path, paths: &SettingsUiPaths) {
    if !legacy_dir.exists() || legacy_dir == paths.profile_dir {
        return;
    }
    let old_placement = legacy_dir.join(PLACEMENT_FILE_NAME);
    let new_placement = paths.config_dir.join(PLACEMENT_FILE_NAME);
    if old_placement.is_file() && !new_placement.exists() {
        let _ = std::fs::create_dir_all(&paths.config_dir);
        let _ = std::fs::copy(&old_placement, &new_placement);
    }
    let _ = std::fs::remove_dir_all(legacy_dir);
}

/// Build Edge `--app` launch arguments keeping the isolated profile strictly lean:
/// disables component auto-downloads (ProvenanceData, Wallet, Shopping, CRX cache, etc.),
/// background networking, telemetry, and persistent HTTP/media/shader disk caches.
fn build_edge_app_args(
    url: &str,
    profile_dir: &Path,
    width: u32,
    height: u32,
    saved: Option<SavedWindowPlacement>,
) -> Vec<String> {
    let mut args = vec![
        format!("--app={}", url),
        format!("--user-data-dir={}", profile_dir.display()),
    ];
    if let Some(p) = saved {
        args.push(format!("--window-position={},{}", p.left, p.top));
        args.push(format!("--window-size={},{}", p.width, p.height));
        if p.maximized {
            args.push("--start-maximized".to_string());
        }
    } else {
        args.push(format!("--window-size={},{}", width, height));
    }
    args.extend([
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--disable-component-update".to_string(),
        "--disable-background-networking".to_string(),
        "--disable-sync".to_string(),
        "--disable-default-apps".to_string(),
        "--disable-extensions".to_string(),
        "--disable-component-extensions-with-background-pages".to_string(),
        "--disable-domain-reliability".to_string(),
        "--disable-breakpad".to_string(),
        "--disable-crash-reporter".to_string(),
        "--no-pings".to_string(),
        "--metrics-recording-only".to_string(),
        "--disable-gpu-shader-disk-cache".to_string(),
        "--disk-cache-size=1".to_string(),
        "--media-cache-size=1".to_string(),
        "--aggressive-cache-discard".to_string(),
        "--disable-pinch".to_string(),
        "--overscroll-history-navigation=0".to_string(),
        format!("--disable-features={}", EDGE_DISABLED_FEATURES),
    ]);
    args
}

/// Focus existing Settings window or open a clean standalone desktop app window via Edge `--app`.
pub fn open_settings_window(port: u16, data_dir: &Path) {
    if focus_existing_settings_window() {
        return;
    }

    let url = format!("http://127.0.0.1:{}/", port);
    open_url_app_window(&url, 1220, 820, data_dir);
}

/// Open the standalone Toolbox app window (`calc`, `clipboard`, `phrases`, or `symbols`)
/// while capturing the caller's active foreground window so one-click commit sends text back cleanly.
pub fn open_toolbox_window(port: u16, tab: &str, data_dir: &Path) {
    capture_target_foreground_hwnd();
    let safe_tab = match tab.trim().to_ascii_lowercase().as_str() {
        "clipboard" | "phrases" | "symbols" => tab.trim().to_ascii_lowercase(),
        _ => "calc".to_string(),
    };
    let url = format!("http://127.0.0.1:{}/toolbox?tab={}", port, safe_tab);
    open_url_app_window(&url, 520, 680, data_dir);
}

pub fn open_url_app_window(url: &str, width: u32, height: u32, data_dir: &Path) {
    let edge_candidates = [
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
    ];

    if let Some(edge) = edge_candidates.iter().find(|p| PathBuf::from(p).exists()) {
        let paths = SettingsUiPaths::from_data_dir(data_dir);
        let legacy_dir = std::env::temp_dir().join(LEGACY_TEMP_PROFILE_DIR);
        migrate_legacy_temp_profile_from(&legacy_dir, &paths);

        let _ = std::fs::create_dir_all(&paths.config_dir);
        let _ = std::fs::create_dir_all(&paths.profile_dir);
        ensure_edge_profile_disables_mouse_gestures(&paths.profile_dir);
        let (app_key, title_needle) = classify_app_window(url);
        let saved = load_window_placement(&paths.config_dir, app_key)
            .map(resolve_placement_for_monitors);

        let mut cmd = Command::new(edge);
        cmd.args(build_edge_app_args(
            url,
            &paths.profile_dir,
            width,
            height,
            saved,
        ));
        let _ = cmd.spawn();

        spawn_window_placement_tracker(paths.config_dir, app_key, title_needle, saved);
        return;
    }

    let open_w: Vec<u16> = OsStr::new("open").encode_wide().chain(Some(0)).collect();
    let url_w: Vec<u16> = OsStr::new(url).encode_wide().chain(Some(0)).collect();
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
                    "zskin" => ("ZIME 皮肤包 (*.zskin)", "*.zskin"),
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

            // Ensure the file picker opens in front of the Settings / Skin Editor window
            // rather than behind it (especially important when invoked from an HTTP worker thread).
            let mut cursor = windows::Win32::Foundation::POINT::default();
            let _ = GetCursorPos(&mut cursor);
            let owner = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                windows::core::w!("STATIC"),
                windows::core::w!(""),
                WS_POPUP,
                cursor.x,
                cursor.y,
                1,
                1,
                None,
                None,
                None,
                None,
            )
            .ok()
            .filter(|h| !h.0.is_null());
            let show_owner = if let Some(ow) = owner {
                let _ = SetWindowPos(ow, Some(HWND_TOPMOST), cursor.x, cursor.y, 0, 0, SWP_NOSIZE);
                let _ = SetForegroundWindow(ow);
                Some(ow)
            } else {
                let fg = GetForegroundWindow();
                if !fg.0.is_null() { Some(fg) } else { None }
            };

            let show_res = dialog.Show(show_owner);
            if let Some(ow) = owner {
                let _ = DestroyWindow(ow);
            }
            if show_res.is_err() {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct SavedWindowPlacement {
    left: i32,
    top: i32,
    width: i32,
    height: i32,
    maximized: bool,
}

const PLACEMENT_FILE_NAME: &str = "zime_window_placement.json";
const MIN_WIN_WIDTH: i32 = 480;
const MIN_WIN_HEIGHT: i32 = 360;

fn build_skin_editor_url(port: u16, skin_id: Option<&str>) -> String {
    match skin_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => format!(
            "http://127.0.0.1:{}/skin-editor?id={}",
            port,
            zime_runtime::skin_api::url_encode(id)
        ),
        None => format!("http://127.0.0.1:{}/skin-editor", port),
    }
}

fn classify_app_window(url: &str) -> (&'static str, &'static str) {
    if url.contains("/skin-editor") {
        ("skin_editor", "ZIME 皮肤编辑器")
    } else if url.contains("/toolbox/image") {
        ("image_editor", "ZIME 图片预览")
    } else if url.contains("/toolbox") {
        ("toolbox", "ZIME 小工具")
    } else {
        ("settings", "ZIME 输入法设置")
    }
}

fn active_trackers() -> &'static Mutex<HashSet<String>> {
    static SET: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashSet::new()))
}

fn placement_store_mutex() -> &'static Mutex<()> {
    static MTX: OnceLock<Mutex<()>> = OnceLock::new();
    MTX.get_or_init(|| Mutex::new(()))
}

fn load_window_placement(config_dir: &Path, app_key: &str) -> Option<SavedWindowPlacement> {
    let _guard = placement_store_mutex().lock().ok()?;
    let path = config_dir.join(PLACEMENT_FILE_NAME);
    let raw = std::fs::read_to_string(path).ok()?;
    let map: BTreeMap<String, SavedWindowPlacement> = serde_json::from_str(&raw).ok()?;
    let p = *map.get(app_key)?;
    if p.width < MIN_WIN_WIDTH || p.height < MIN_WIN_HEIGHT {
        return None;
    }
    Some(p)
}

fn save_window_placement(config_dir: &Path, app_key: &str, placement: SavedWindowPlacement) {
    if placement.width < MIN_WIN_WIDTH || placement.height < MIN_WIN_HEIGHT {
        return;
    }
    let Ok(_guard) = placement_store_mutex().lock() else {
        return;
    };
    let _ = std::fs::create_dir_all(config_dir);
    let path = config_dir.join(PLACEMENT_FILE_NAME);
    let mut map: BTreeMap<String, SavedWindowPlacement> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    map.insert(app_key.to_string(), placement);
    let Ok(json) = serde_json::to_string_pretty(&map) else {
        return;
    };
    let tmp = config_dir.join(format!("{}.tmp", PLACEMENT_FILE_NAME));
    if std::fs::write(&tmp, json).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// Clamp or recenter a saved virtual-screen placement inside `work` (`(left, top, right, bottom)`)
/// so the window stays on its original monitor when still connected (including negative coordinates
/// on left/top secondary monitors) and gracefully falls back to the nearest monitor when detached.
fn clamp_placement_to_work_area(
    saved: SavedWindowPlacement,
    work: (i32, i32, i32, i32),
) -> SavedWindowPlacement {
    let (wl, wt, wr, wb) = work;
    let work_w = (wr - wl).max(MIN_WIN_WIDTH);
    let work_h = (wb - wt).max(MIN_WIN_HEIGHT);
    let width = saved.width.clamp(MIN_WIN_WIDTH, work_w);
    let height = saved.height.clamp(MIN_WIN_HEIGHT, work_h);

    let sr = saved.left.saturating_add(saved.width);
    let sb = saved.top.saturating_add(saved.height);
    let overlap_x = (sr.min(wr) - saved.left.max(wl)).max(0);
    let overlap_y = (sb.min(wb) - saved.top.max(wt)).max(0);

    let (left, top) = if overlap_x >= 120 && overlap_y >= 60 {
        let l = saved.left.clamp(wl, (wr - width).max(wl));
        let t = saved.top.clamp(wt, (wb - height).max(wt));
        (l, t)
    } else {
        // Original monitor disconnected or window completely off-screen: center on nearest work area.
        let l = wl + (work_w - width) / 2;
        let t = wt + (work_h - height) / 2;
        (l, t)
    };

    SavedWindowPlacement {
        left,
        top,
        width,
        height,
        maximized: saved.maximized,
    }
}

fn resolve_placement_for_monitors(saved: SavedWindowPlacement) -> SavedWindowPlacement {
    let rc = RECT {
        left: saved.left,
        top: saved.top,
        right: saved.left.saturating_add(saved.width),
        bottom: saved.top.saturating_add(saved.height),
    };
    unsafe {
        let hmon = MonitorFromRect(&rc, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            let w = mi.rcWork;
            return clamp_placement_to_work_area(saved, (w.left, w.top, w.right, w.bottom));
        }
    }
    saved
}

fn find_window_by_title(needle: &str) -> Option<HWND> {
    struct Search<'a> {
        needle: &'a str,
        self_pid: u32,
        found: HWND,
    }
    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }
        // Never match our own process's native popups (e.g. D2D `ToolboxWindow` titled "ZIME 小工具").
        let state = &mut *(lparam.0 as *mut Search<'_>);
        let mut pid = 0u32;
        windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == state.self_pid {
            return BOOL(1);
        }
        let mut buf = [0u16; 256];
        let len = GetWindowTextW(hwnd, &mut buf);
        if len > 0 {
            let title = String::from_utf16_lossy(&buf[..len as usize]);
            if title.contains(state.needle) {
                state.found = hwnd;
                return BOOL(0);
            }
        }
        BOOL(1)
    }

    let mut state = Search {
        needle,
        self_pid: unsafe { windows::Win32::System::Threading::GetCurrentProcessId() },
        found: HWND::default(),
    };
    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(&mut state as *mut Search<'_> as isize));
    }
    if state.found.0.is_null() {
        None
    } else {
        Some(state.found)
    }
}

fn apply_placement_to_hwnd(hwnd: HWND, p: SavedWindowPlacement) {
    unsafe {
        let is_zoomed = IsZoomed(hwnd).as_bool();
        if p.maximized {
            let target_rc = RECT {
                left: p.left,
                top: p.top,
                right: p.left.saturating_add(p.width),
                bottom: p.top.saturating_add(p.height),
            };
            let target_mon = MonitorFromRect(&target_rc, MONITOR_DEFAULTTONEAREST);
            let cur_mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            if !is_zoomed || cur_mon != target_mon {
                if is_zoomed {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                }
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    p.left,
                    p.top,
                    p.width,
                    p.height,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                let _ = ShowWindow(hwnd, SW_SHOWMAXIMIZED);
            }
            return;
        }
        if is_zoomed {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let _ = SetWindowPos(
            hwnd,
            None,
            p.left,
            p.top,
            p.width,
            p.height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

fn read_hwnd_placement(hwnd: HWND, fallback: Option<SavedWindowPlacement>) -> Option<SavedWindowPlacement> {
    unsafe {
        if IsIconic(hwnd).as_bool() {
            return None;
        }
        let maximized = IsZoomed(hwnd).as_bool();
        if maximized {
            let mut base = fallback.unwrap_or(SavedWindowPlacement {
                left: 100,
                top: 80,
                width: 1220,
                height: 820,
                maximized: true,
            });
            // Keep the restored window rect tied to the monitor where the user maximized it.
            let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                let w = mi.rcWork;
                let base_rc = RECT {
                    left: base.left,
                    top: base.top,
                    right: base.left.saturating_add(base.width),
                    bottom: base.top.saturating_add(base.height),
                };
                if MonitorFromRect(&base_rc, MONITOR_DEFAULTTONEAREST) != hmon {
                    base = clamp_placement_to_work_area(
                        SavedWindowPlacement { maximized: true, ..base },
                        (w.left, w.top, w.right, w.bottom),
                    );
                }
            }
            base.maximized = true;
            return Some(base);
        }

        let mut rc = RECT::default();
        if GetWindowRect(hwnd, &mut rc).is_err() {
            return None;
        }
        let width = rc.right - rc.left;
        let height = rc.bottom - rc.top;
        if width < MIN_WIN_WIDTH || height < MIN_WIN_HEIGHT {
            return None;
        }
        Some(SavedWindowPlacement {
            left: rc.left,
            top: rc.top,
            width,
            height,
            maximized: false,
        })
    }
}

fn spawn_window_placement_tracker(
    config_dir: PathBuf,
    app_key: &'static str,
    title_needle: &'static str,
    initial_restore: Option<SavedWindowPlacement>,
) {
    {
        let Ok(mut set) = active_trackers().lock() else {
            return;
        };
        if !set.insert(app_key.to_string()) {
            return;
        }
    }

    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(12);
        let mut target = None;
        while Instant::now() < deadline {
            if let Some(hwnd) = find_window_by_title(title_needle) {
                target = Some(hwnd);
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }

        let Some(hwnd) = target else {
            if let Ok(mut set) = active_trackers().lock() {
                set.remove(app_key);
            }
            return;
        };

        // Edge `--app` frequently ignores `--window-position`/`--window-size` on Windows when a
        // background browser process exists or DPI differs across monitors. Enforce placement once
        // directly via Win32 right after the HWND appears.
        let mut last_normal = initial_restore;
        if let Some(p) = initial_restore {
            apply_placement_to_hwnd(hwnd, p);
            std::thread::sleep(Duration::from_millis(320));
            if unsafe { IsWindow(Some(hwnd)).as_bool() } {
                let needs_reapply = match read_hwnd_placement(hwnd, last_normal) {
                    Some(cur) if !p.maximized => {
                        (cur.left - p.left).abs() > 4
                            || (cur.top - p.top).abs() > 4
                            || (cur.width - p.width).abs() > 4
                            || (cur.height - p.height).abs() > 4
                    }
                    Some(cur) => cur.maximized != p.maximized,
                    None => false,
                };
                if needs_reapply {
                    apply_placement_to_hwnd(hwnd, p);
                }
            }
        }

        let mut last_saved = initial_restore;
        loop {
            std::thread::sleep(Duration::from_millis(400));
            if unsafe { !IsWindow(Some(hwnd)).as_bool() } {
                break;
            }
            if let Some(cur) = read_hwnd_placement(hwnd, last_normal) {
                if !cur.maximized {
                    last_normal = Some(cur);
                }
                if last_saved != Some(cur) {
                    save_window_placement(&config_dir, app_key, cur);
                    last_saved = Some(cur);
                }
            }
        }

        if let Some(cur) = last_saved {
            save_window_placement(&config_dir, app_key, cur);
        }
        if let Ok(mut set) = active_trackers().lock() {
            set.remove(app_key);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{
        clamp_placement_to_work_area, load_window_placement, save_window_placement,
        SavedWindowPlacement,
    };

    #[test]
    fn test_window_placement_roundtrip_and_multi_monitor_clamp() {
        let dir = std::env::temp_dir().join(format!(
            "zime_win_placement_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let p = SavedWindowPlacement {
            left: -1400,
            top: 120,
            width: 1100,
            height: 760,
            maximized: false,
        };
        save_window_placement(&dir, "settings", p);
        assert_eq!(load_window_placement(&dir, "settings"), Some(p));
        assert_eq!(load_window_placement(&dir, "skin_editor"), None);
        assert_eq!(
            super::build_skin_editor_url(12345, None),
            "http://127.0.0.1:12345/skin-editor"
        );
        assert_eq!(
            super::build_skin_editor_url(12345, Some("shorekeeper-01")),
            "http://127.0.0.1:12345/skin-editor?id=shorekeeper-01"
        );
        assert_eq!(
            super::build_skin_editor_url(12345, Some("我的 皮肤&1")),
            "http://127.0.0.1:12345/skin-editor?id=%E6%88%91%E7%9A%84%20%E7%9A%AE%E8%82%A4%261"
        );

        // Still on left secondary monitor (`[-1920, 0, 0, 1040]`): preserve exact negative coords.
        let kept = clamp_placement_to_work_area(p, (-1920, 0, 0, 1040));
        assert_eq!(kept, p);

        // Secondary monitor disconnected -> falls back centered onto primary (`[0, 0, 1536, 816]`).
        let fallback = clamp_placement_to_work_area(p, (0, 0, 1536, 816));
        assert_eq!(fallback.left, (1536 - 1100) / 2);
        assert_eq!(fallback.top, (816 - 760) / 2);
        assert_eq!(fallback.width, 1100);
        assert_eq!(fallback.height, 760);

        // Slightly overhanging right/bottom edge gets clamped inside work area.
        let edge = SavedWindowPlacement {
            left: 1200,
            top: 600,
            width: 900,
            height: 700,
            maximized: true,
        };
        let clamped = clamp_placement_to_work_area(edge, (0, 0, 1536, 816));
        assert_eq!(clamped.left, 1536 - 900);
        assert_eq!(clamped.top, 816 - 700);
        assert!(clamped.maximized);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_settings_ui_paths_edge_flags_and_legacy_migration() {
        let root = std::env::temp_dir().join(format!(
            "zime_settings_ui_paths_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let data_dir = root.join("custom_data");
        let legacy_dir = root.join("legacy_temp_profile");
        std::fs::create_dir_all(&legacy_dir).unwrap();

        let paths = super::SettingsUiPaths::from_data_dir(&data_dir);
        assert_eq!(paths.config_dir, data_dir.join("config"));
        assert_eq!(paths.profile_dir, data_dir.join("cache").join("settings_ui"));

        let saved = SavedWindowPlacement {
            left: 100,
            top: 80,
            width: 1200,
            height: 800,
            maximized: true,
        };
        save_window_placement(&legacy_dir, "settings", saved);
        std::fs::write(legacy_dir.join("dummy_cache.bin"), b"123").unwrap();

        super::migrate_legacy_temp_profile_from(&legacy_dir, &paths);
        assert_eq!(load_window_placement(&paths.config_dir, "settings"), Some(saved));
        assert!(!legacy_dir.exists());

        let args = super::build_edge_app_args(
            "http://127.0.0.1:8888/",
            &paths.profile_dir,
            1220,
            820,
            Some(saved),
        );
        assert!(args.contains(&format!("--user-data-dir={}", paths.profile_dir.display())));
        assert!(args.contains(&"--disable-component-update".to_string()));
        assert!(args.contains(&"--disable-background-networking".to_string()));
        assert!(args.contains(&"--disable-gpu-shader-disk-cache".to_string()));
        assert!(args.contains(&"--disk-cache-size=1".to_string()));
        assert!(args.contains(&"--media-cache-size=1".to_string()));
        assert!(args.contains(&"--start-maximized".to_string()));
        assert!(args.iter().any(|a| a.starts_with("--disable-features=") && a.contains("msProvenanceData")));

        let _ = std::fs::remove_dir_all(&root);
    }
}
