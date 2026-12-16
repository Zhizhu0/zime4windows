use std::ffi::OsStr;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows::core::{Interface, GUID, HRESULT, PCSTR, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, FreeLibrary, LocalFree, HANDLE, HLOCAL, PROPERTYKEY};
use windows::Win32::Security::Authorization::{
    ConvertStringSidToSidW, GetNamedSecurityInfoW, SetEntriesInAclW, SetNamedSecurityInfoW,
    EXPLICIT_ACCESS_W, GRANT_ACCESS, SE_FILE_OBJECT, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN,
    TRUSTEE_W,
};
use windows::Win32::Security::{
    DuplicateTokenEx, SecurityImpersonation, TokenPrimary, ACL, CONTAINER_INHERIT_ACE,
    DACL_SECURITY_INFORMATION, OBJECT_INHERIT_ACE, PSID, TOKEN_ALL_ACCESS,
};
use windows::Win32::Storage::FileSystem::{
    MoveFileExW, DELETE, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    MOVEFILE_DELAY_UNTIL_REBOOT,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
    TH32CS_SNAPPROCESS,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegOpenKeyExW,
    RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_USER,
    HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ,
    REG_VALUE_TYPE,
};
use windows::Win32::System::Threading::{
    CreateProcessW, CreateProcessWithTokenW, OpenProcess, OpenProcessToken, TerminateProcess,
    WaitForSingleObject, CREATE_NO_WINDOW, DETACHED_PROCESS, LOGON_WITH_PROFILE,
    PROCESS_INFORMATION, PROCESS_QUERY_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    STARTUPINFOW,
};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
use windows::Win32::UI::WindowsAndMessaging::{GetShellWindow, GetWindowThreadProcessId};

use crate::modules::{download_and_apply_modules, ModuleId, ModuleInstallReport};

pub const APP_VERSION: &str = "0.1.0";
pub const APP_DISPLAY_NAME: &str = "ZIME 无模式智能输入法";
pub const CLSID_ZIME_TSF: &str = "{7B84F2C1-4E93-4D6A-9A2E-5C1F8B7D3E10}";
pub const UNINSTALL_EXE_NAME: &str = "ZIME-Uninstall.exe";

/// Embedded latest release binaries (ZERO bundled dicts, N-grams, shuangpin schemes, or mappings!)
pub const ZIME_SERVER_BYTES: &[u8] = include_bytes!("../../target/release/zime-server.exe");
pub const ZIME_TSF_BYTES: &[u8] = include_bytes!("../../zime-tsf/build/Release/zime-tsf.dll");

#[derive(Debug, Clone, Default)]
pub struct ExistingInstall {
    pub com_dll_path: Option<PathBuf>,
    pub install_dir: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
}

impl ExistingInstall {
    pub fn has_existing_program(&self) -> bool {
        self.com_dll_path.is_some() || self.install_dir.is_some()
    }
}

#[derive(Debug, Clone)]
pub struct InstallOptions {
    pub install_dir: PathBuf,
    pub data_dir: PathBuf,
    pub create_shortcuts: bool,
    pub launch_after_install: bool,
    pub open_settings_on_launch: bool,
    pub selected_modules: Vec<ModuleId>,
}

pub fn wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

pub fn clean_path(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    let trimmed = s
        .strip_prefix(r"\\?\")
        .unwrap_or(&s)
        .trim()
        .trim_end_matches(['\\', '/']);
    // Preserve drive root like `C:` -> `C:\`
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        PathBuf::from(format!("{}\\", trimmed))
    } else {
        PathBuf::from(trimmed)
    }
}

pub fn default_install_dir() -> PathBuf {
    if let Ok(pf) = std::env::var("ProgramFiles") {
        let t = pf.trim();
        if !t.is_empty() {
            return clean_path(PathBuf::from(t).join("ZIME"));
        }
    }
    PathBuf::from(r"C:\Program Files\ZIME")
}

pub fn default_data_dir() -> PathBuf {
    if let Ok(la) = std::env::var("LOCALAPPDATA") {
        let t = la.trim();
        if !t.is_empty() {
            return clean_path(PathBuf::from(t).join("ZIME"));
        }
    }
    if let Ok(up) = std::env::var("USERPROFILE") {
        let t = up.trim();
        if !t.is_empty() {
            return clean_path(PathBuf::from(t).join("AppData").join("Local").join("ZIME"));
        }
    }
    PathBuf::from(r"C:\ZIMEData")
}

fn read_reg_sz(root: HKEY, subkey: &str, value_name: Option<&str>) -> Option<String> {
    let subkey_w = wide_null(subkey);
    let val_w = value_name.map(wide_null);
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
        .is_err()
        {
            return None;
        }
        let val_ptr = val_w
            .as_ref()
            .map(|v| PCWSTR(v.as_ptr()))
            .unwrap_or(PCWSTR::null());
        let mut cb: u32 = 0;
        let mut ty = REG_VALUE_TYPE::default();
        if RegQueryValueExW(hkey, val_ptr, None, Some(&mut ty), None, Some(&mut cb)).is_err()
            || cb < 2
            || ty != REG_SZ
        {
            let _ = RegCloseKey(hkey);
            return None;
        }
        let mut buf = vec![0u16; (cb as usize + 1) / 2];
        let mut read_cb = cb;
        let ok = RegQueryValueExW(
            hkey,
            val_ptr,
            None,
            None,
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut read_cb),
        )
        .is_ok();
        let _ = RegCloseKey(hkey);
        if !ok {
            return None;
        }
        let nul = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let s = String::from_utf16_lossy(&buf[..nul]).trim().to_string();
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    }
}

fn write_reg_sz(root: HKEY, subkey: &str, value_name: &str, value: &str) -> Result<(), String> {
    let subkey_w = wide_null(subkey);
    let val_name_w = wide_null(value_name);
    let val_w = wide_null(value);
    let bytes: &[u8] =
        unsafe { std::slice::from_raw_parts(val_w.as_ptr() as *const u8, val_w.len() * 2) };
    unsafe {
        let mut hkey = HKEY::default();
        RegCreateKeyExW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
        .ok()
        .map_err(|e| format!("打开注册表 {} 失败: {}", subkey, e))?;
        let res = RegSetValueExW(
            hkey,
            PCWSTR(val_name_w.as_ptr()),
            Some(0),
            REG_SZ,
            Some(bytes),
        );
        let _ = RegCloseKey(hkey);
        res.ok()
            .map_err(|e| format!("写入注册表 {}\\{} 失败: {}", subkey, value_name, e))
    }
}

fn write_reg_dword(root: HKEY, subkey: &str, value_name: &str, value: u32) -> Result<(), String> {
    let subkey_w = wide_null(subkey);
    let val_name_w = wide_null(value_name);
    let bytes = value.to_le_bytes();
    unsafe {
        let mut hkey = HKEY::default();
        RegCreateKeyExW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
        .ok()
        .map_err(|e| format!("打开注册表 {} 失败: {}", subkey, e))?;
        let res = RegSetValueExW(
            hkey,
            PCWSTR(val_name_w.as_ptr()),
            Some(0),
            REG_DWORD,
            Some(&bytes),
        );
        let _ = RegCloseKey(hkey);
        res.ok()
            .map_err(|e| format!("写入注册表 {}\\{} 失败: {}", subkey, value_name, e))
    }
}

fn delete_reg_value_ignore_err(root: HKEY, subkey: &str, value_name: &str) {
    let subkey_w = wide_null(subkey);
    let val_w = wide_null(value_name);
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            KEY_WRITE,
            &mut hkey,
        )
        .is_ok()
        {
            let _ = RegDeleteValueW(hkey, PCWSTR(val_w.as_ptr()));
            let _ = RegCloseKey(hkey);
        }
    }
}

pub fn detect_existing_install() -> ExistingInstall {
    let clsid_inproc = format!(r"CLSID\{}\InprocServer32", CLSID_ZIME_TSF);
    let com_dll_path = read_reg_sz(HKEY_CLASSES_ROOT, &clsid_inproc, None)
        .map(|s| clean_path(PathBuf::from(s)));

    let install_dir = read_reg_sz(HKEY_LOCAL_MACHINE, r"Software\ZIME", Some("InstallDir"))
        .or_else(|| {
            read_reg_sz(
                HKEY_LOCAL_MACHINE,
                r"Software\Microsoft\Windows\CurrentVersion\Uninstall\ZIME",
                Some("InstallLocation"),
            )
        })
        .map(|s| clean_path(PathBuf::from(s)));

    let data_dir = read_reg_sz(HKEY_CURRENT_USER, r"Software\ZIME", Some("DataDir"))
        .or_else(|| read_reg_sz(HKEY_LOCAL_MACHINE, r"Software\ZIME", Some("DataDir")))
        .map(|s| clean_path(PathBuf::from(s)));

    ExistingInstall {
        com_dll_path,
        install_dir,
        data_dir,
    }
}

/// Terminate all running `zime-server.exe` processes cleanly via Win32 ToolHelp API.
pub fn stop_zime_server_processes(log: &mut dyn FnMut(&str)) {
    let mut pids = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let nul = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..nul]);
                if name.eq_ignore_ascii_case("zime-server.exe") {
                    pids.push(entry.th32ProcessID);
                }
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }

    if pids.is_empty() {
        log("未检测到运行中的 zime-server.exe 进程。");
        return;
    }

    for pid in pids {
        log(&format!("正在停止运行中的 zime-server.exe (PID {})...", pid));
        unsafe {
            if let Ok(h) = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, false, pid) {
                let _ = TerminateProcess(h, 0);
                let _ = WaitForSingleObject(h, 2500);
                let _ = CloseHandle(h);
            }
        }
    }
    thread::sleep(Duration::from_millis(250));
}

/// Call `DllRegisterServer` or `DllUnregisterServer` directly on a TSF DLL without spawning `regsvr32`.
fn call_dll_reg_entry(dll_path: &Path, entry_name: &str) -> Result<(), String> {
    if !dll_path.exists() {
        return Err(format!("DLL 文件不存在: {}", dll_path.display()));
    }
    let path_w = wide_null(&dll_path.to_string_lossy());
    let mut c_name = entry_name.as_bytes().to_vec();
    c_name.push(0);

    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let hmod = LoadLibraryW(PCWSTR(path_w.as_ptr()))
            .map_err(|e| format!("LoadLibrary({}) 失败: {}", dll_path.display(), e))?;
        let proc = GetProcAddress(hmod, PCSTR(c_name.as_ptr()));
        let res = match proc {
            Some(func) => {
                let f: unsafe extern "system" fn() -> HRESULT = std::mem::transmute(func);
                let hr = f();
                if hr.is_ok() {
                    Ok(())
                } else {
                    Err(format!("{} 返回 HRESULT 0x{:08X}", entry_name, hr.0 as u32))
                }
            }
            None => Err(format!("在 {} 中找不到导出函数 {}", dll_path.display(), entry_name)),
        };
        let _ = FreeLibrary(hmod);
        CoUninitialize();
        res
    }
}

/// Remove a binary file; if locked by another process (common for loaded TSF IME DLLs),
/// rename it to `<name>.old.<ts>` and schedule Windows deletion of the `.old.*` copy on next reboot.
///
/// IMPORTANT: Never schedule `MOVEFILE_DELAY_UNTIL_REBOOT` on the original path when `allow_delete_in_place`
/// is false (i.e. during install/upgrade), otherwise Windows would delete the newly written binary after reboot!
pub fn remove_or_schedule_delete(
    path: &Path,
    allow_delete_in_place: bool,
    log: &mut dyn FnMut(&str),
) {
    if !path.exists() {
        return;
    }
    if fs::remove_file(path).is_ok() {
        return;
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let old_name = format!(
        "{}.old.{}.{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("zime"),
        std::process::id(),
        ts
    );
    let renamed = path.with_file_name(old_name);
    let target_to_schedule = if fs::rename(path, &renamed).is_ok() {
        log(&format!(
            "文件正被其他应用占用，已重命名为 {} 并计划重启后自动清理。",
            renamed.file_name().unwrap_or_default().to_string_lossy()
        ));
        Some(renamed)
    } else if allow_delete_in_place {
        Some(path.to_path_buf())
    } else {
        log(&format!(
            "警告: 无法移除或重命名被占用的文件 {}（将尝试直接覆盖写入）",
            path.display()
        ));
        None
    };
    if let Some(target) = target_to_schedule {
        let w = wide_null(&target.to_string_lossy());
        unsafe {
            let _ = MoveFileExW(PCWSTR(w.as_ptr()), PCWSTR::null(), MOVEFILE_DELAY_UNTIL_REBOOT);
        }
    }
}

/// Remove ONLY ZIME program binaries from `dir` — NEVER deletes user files (`config/`, `data/`, `packs/`, `logs/`, etc.)!
pub fn cleanup_program_binaries_only(
    dir: &Path,
    skip_path: Option<&Path>,
    allow_delete_in_place: bool,
    log: &mut dyn FnMut(&str),
) {
    if !dir.exists() {
        return;
    }
    let skip_norm = skip_path.map(|p| clean_path(p.to_path_buf()).to_string_lossy().to_ascii_lowercase());
    let is_skipped = |p: &Path| -> bool {
        if let Some(sk) = &skip_norm {
            clean_path(p.to_path_buf())
                .to_string_lossy()
                .to_ascii_lowercase()
                == *sk
        } else {
            false
        }
    };

    for fname in ["zime-tsf.dll", "zime-server.exe", UNINSTALL_EXE_NAME] {
        let p = dir.join(fname);
        if p.exists() && !is_skipped(&p) {
            remove_or_schedule_delete(&p, allow_delete_in_place, log);
        }
    }

    // Also clean up any previous `zime-tsf.dll.old.*` / `zime-server.exe.old.*` leftovers
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                let lower = name.to_ascii_lowercase();
                if (lower.starts_with("zime-tsf.dll.old.")
                    || lower.starts_with("zime-server.exe.old."))
                    && !is_skipped(&p)
                {
                    let _ = fs::remove_file(&p);
                }
            }
        }
    }
}

/// Grant a SID (`S-1-15-2-1`, `S-1-15-2-2`, `S-1-5-11`, etc.) inherited permissions on `dir` via pure Win32 ACL API.
fn grant_dir_acl_for_sids(dir: &Path, sids: &[&str], access_mask: u32) -> Result<(), String> {
    let dir_w = wide_null(&dir.to_string_lossy());
    unsafe {
        let mut old_dacl: *mut ACL = std::ptr::null_mut();
        let mut sec_desc = windows::Win32::Security::PSECURITY_DESCRIPTOR::default();
        let err = GetNamedSecurityInfoW(
            PCWSTR(dir_w.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(&mut old_dacl),
            None,
            &mut sec_desc,
        );
        if err.0 != 0 {
            return Err(format!("GetNamedSecurityInfoW({}) 失败: error {}", dir.display(), err.0));
        }

        let mut allocated_sids: Vec<PSID> = Vec::new();
        let mut eas: Vec<EXPLICIT_ACCESS_W> = Vec::new();

        for sid_str in sids {
            let sw = wide_null(sid_str);
            let mut psid = PSID::default();
            if ConvertStringSidToSidW(PCWSTR(sw.as_ptr()), &mut psid).is_ok() && !psid.is_invalid()
            {
                allocated_sids.push(psid);
                let mut trustee = TRUSTEE_W::default();
                trustee.TrusteeForm = TRUSTEE_IS_SID;
                trustee.TrusteeType = TRUSTEE_IS_UNKNOWN;
                trustee.ptstrName = PWSTR(psid.0 as *mut u16);

                eas.push(EXPLICIT_ACCESS_W {
                    grfAccessPermissions: access_mask,
                    grfAccessMode: GRANT_ACCESS,
                    grfInheritance: CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE,
                    Trustee: trustee,
                });
            }
        }

        let mut new_dacl: *mut ACL = std::ptr::null_mut();
        let acl_err = SetEntriesInAclW(
            Some(&eas),
            if old_dacl.is_null() {
                None
            } else {
                Some(old_dacl as *const ACL)
            },
            &mut new_dacl,
        );

        let set_res = if acl_err.0 == 0 {
            let serr = SetNamedSecurityInfoW(
                PCWSTR(dir_w.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(new_dacl as *const ACL),
                None,
            );
            if serr.0 == 0 {
                Ok(())
            } else {
                Err(format!(
                    "SetNamedSecurityInfoW({}) 失败: error {}",
                    dir.display(),
                    serr.0
                ))
            }
        } else {
            Err(format!("SetEntriesInAclW 失败: error {}", acl_err.0))
        };

        if !new_dacl.is_null() {
            let _ = LocalFree(Some(HLOCAL(new_dacl as *mut core::ffi::c_void)));
        }
        for psid in allocated_sids {
            let _ = LocalFree(Some(HLOCAL(psid.0)));
        }
        if !sec_desc.0.is_null() {
            let _ = LocalFree(Some(HLOCAL(sec_desc.0)));
        }
        set_res
    }
}

fn create_shortcut(
    lnk_path: &Path,
    target: &Path,
    args: &str,
    description: &str,
    icon_path: &Path,
    working_dir: &Path,
    app_user_model_id: &str,
) -> Result<(), String> {
    if let Some(parent) = lnk_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建快捷方式目录失败: {}", e))?;
    }
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let res = (|| -> Result<(), String> {
            let sl: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("CoCreateInstance(ShellLink) 失败: {}", e))?;
            let target_w = wide_null(&target.to_string_lossy());
            let args_w = wide_null(args);
            let desc_w = wide_null(description);
            let icon_w = wide_null(&icon_path.to_string_lossy());
            let work_w = wide_null(&working_dir.to_string_lossy());
            let lnk_w = wide_null(&lnk_path.to_string_lossy());

            sl.SetPath(PCWSTR(target_w.as_ptr()))
                .map_err(|e| format!("SetPath 失败: {}", e))?;
            if !args.is_empty() {
                sl.SetArguments(PCWSTR(args_w.as_ptr()))
                    .map_err(|e| format!("SetArguments 失败: {}", e))?;
            }
            sl.SetDescription(PCWSTR(desc_w.as_ptr()))
                .map_err(|e| format!("SetDescription 失败: {}", e))?;
            sl.SetIconLocation(PCWSTR(icon_w.as_ptr()), 0)
                .map_err(|e| format!("SetIconLocation 失败: {}", e))?;
            sl.SetWorkingDirectory(PCWSTR(work_w.as_ptr()))
                .map_err(|e| format!("SetWorkingDirectory 失败: {}", e))?;

            // Assign distinct System.AppUserModel.ID so Windows 11 Start Menu never collapses
            // multiple shortcuts targeting `zime-server.exe` (`--settings` vs `--softkb`).
            if !app_user_model_id.is_empty() {
                if let Ok(ps) = sl.cast::<IPropertyStore>() {
                    let pkey_aumid = PROPERTYKEY {
                        fmtid: GUID::from_u128(0x9F4C2855_9F79_4B39_A8D0_E1D42DE1D5F3),
                        pid: 5,
                    };
                    let pv = PROPVARIANT::from(app_user_model_id);
                    let _ = ps.SetValue(&pkey_aumid, &pv);
                    let _ = ps.Commit();
                }
            }

            let pf: IPersistFile = sl
                .cast()
                .map_err(|e| format!("QueryInterface(IPersistFile) 失败: {}", e))?;
            pf.Save(PCWSTR(lnk_w.as_ptr()), true)
                .map_err(|e| format!("保存快捷方式 {} 失败: {}", lnk_path.display(), e))?;
            Ok(())
        })();
        CoUninitialize();
        res
    }
}

fn start_menu_zime_dir() -> PathBuf {
    let base = std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".to_string());
    PathBuf::from(base)
        .join("Microsoft")
        .join("Windows")
        .join("Start Menu")
        .join("Programs")
        .join("ZIME")
}

/// Launch `exe_path` de-elevated (medium user integrity) via Explorer's token so normal users
/// can manage/stop `zime-server.exe` without Access Denied. Falls back to `CreateProcessW`.
pub fn launch_de_elevated(exe_path: &Path, args: &str, working_dir: &Path) -> Result<(), String> {
    let cmd_str = if args.trim().is_empty() {
        format!("\"{}\"", exe_path.display())
    } else {
        format!("\"{}\" {}", exe_path.display(), args.trim())
    };
    let exe_w = wide_null(&exe_path.to_string_lossy());
    let work_w = wide_null(&working_dir.to_string_lossy());

    unsafe {
        let shell_hwnd = GetShellWindow();
        if !shell_hwnd.0.is_null() {
            let mut shell_pid: u32 = 0;
            GetWindowThreadProcessId(shell_hwnd, Some(&mut shell_pid));
            if shell_pid != 0 {
                if let Ok(h_proc) = OpenProcess(PROCESS_QUERY_INFORMATION, false, shell_pid) {
                    let mut h_tok = HANDLE::default();
                    let ok_tok = OpenProcessToken(h_proc, TOKEN_ALL_ACCESS, &mut h_tok).is_ok();
                    let _ = CloseHandle(h_proc);
                    if ok_tok {
                        let mut h_dup = HANDLE::default();
                        let dup_ok = DuplicateTokenEx(
                            h_tok,
                            TOKEN_ALL_ACCESS,
                            None,
                            SecurityImpersonation,
                            TokenPrimary,
                            &mut h_dup,
                        )
                        .is_ok();
                        let _ = CloseHandle(h_tok);
                        if dup_ok {
                            let mut cmd_w = wide_null(&cmd_str);
                            let si = STARTUPINFOW {
                                cb: std::mem::size_of::<STARTUPINFOW>() as u32,
                                ..Default::default()
                            };
                            let mut pi = PROCESS_INFORMATION::default();
                            let launch_ok = CreateProcessWithTokenW(
                                h_dup,
                                LOGON_WITH_PROFILE,
                                PCWSTR(exe_w.as_ptr()),
                                Some(PWSTR(cmd_w.as_mut_ptr())),
                                DETACHED_PROCESS | CREATE_NO_WINDOW,
                                None,
                                PCWSTR(work_w.as_ptr()),
                                &si,
                                &mut pi,
                            )
                            .is_ok();
                            let _ = CloseHandle(h_dup);
                            if launch_ok {
                                let _ = CloseHandle(pi.hProcess);
                                let _ = CloseHandle(pi.hThread);
                                return Ok(());
                            }
                        }
                    }
                }
            }
        }

        // Fallback: standard CreateProcessW
        let mut cmd_w = wide_null(&cmd_str);
        let si = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            ..Default::default()
        };
        let mut pi = PROCESS_INFORMATION::default();
        CreateProcessW(
            PCWSTR(exe_w.as_ptr()),
            Some(PWSTR(cmd_w.as_mut_ptr())),
            None,
            None,
            false,
            DETACHED_PROCESS | CREATE_NO_WINDOW,
            None,
            PCWSTR(work_w.as_ptr()),
            &si,
            &mut pi,
        )
        .map_err(|e| format!("启动 {} 失败: {}", exe_path.display(), e))?;
        let _ = CloseHandle(pi.hProcess);
        let _ = CloseHandle(pi.hThread);
        Ok(())
    }
}

/// Uninstall any existing ZIME installation cleanly WITHOUT deleting any user files.
pub fn uninstall_previous_version(
    target_new_install_dir: Option<&Path>,
    log: &mut dyn FnMut(&str),
) -> ExistingInstall {
    let existing = detect_existing_install();

    stop_zime_server_processes(log);

    // Collect candidate old DLL paths & old binary directories
    let mut old_dlls: Vec<PathBuf> = Vec::new();
    let mut old_dirs: Vec<PathBuf> = Vec::new();

    if let Some(dll) = &existing.com_dll_path {
        old_dlls.push(dll.clone());
        if let Some(p) = dll.parent() {
            old_dirs.push(clean_path(p.to_path_buf()));
        }
    }
    if let Some(dir) = &existing.install_dir {
        let dll = dir.join("zime-tsf.dll");
        if !old_dlls.iter().any(|d| d.eq_ignore_ascii_case(&dll)) {
            old_dlls.push(dll);
        }
        if !old_dirs.iter().any(|d| d.eq_ignore_ascii_case(dir)) {
            old_dirs.push(dir.clone());
        }
    }

    // Unregister old COM/TSF DLL(s)
    for dll in &old_dlls {
        if dll.exists() {
            log(&format!("正在注销旧版 TSF 组件: {}", dll.display()));
            if let Err(e) = call_dll_reg_entry(dll, "DllUnregisterServer") {
                log(&format!("警告: 注销旧版 TSF 时提示: {}（将继续清理注册表）", e));
            }
        }
    }

    // Ensure COM CLSID entry is cleaned even if old DLL was already missing
    let clsid_key = format!(r"CLSID\{}", CLSID_ZIME_TSF);
    let clsid_w = wide_null(&clsid_key);
    unsafe {
        let _ = RegDeleteTreeW(HKEY_CLASSES_ROOT, PCWSTR(clsid_w.as_ptr()));
    }

    let current_exe = std::env::current_exe().ok().map(clean_path);
    for dir in &old_dirs {
        let same_as_target = target_new_install_dir
            .map(|t| dir.eq_ignore_ascii_case(&clean_path(t.to_path_buf())))
            .unwrap_or(false);
        log(&format!(
            "正在清理旧版程序二进制文件（保留全部用户文件）: {}",
            dir.display()
        ));
        cleanup_program_binaries_only(dir, current_exe.as_deref(), !same_as_target, log);

        // Remove old directory ONLY if completely empty and not the new install target
        if !same_as_target {
            let _ = fs::remove_dir(dir);
        }
    }

    existing
}

trait PathEqIgnoreCase {
    fn eq_ignore_ascii_case(&self, other: &Path) -> bool;
}

impl PathEqIgnoreCase for Path {
    fn eq_ignore_ascii_case(&self, other: &Path) -> bool {
        self.to_string_lossy()
            .eq_ignore_ascii_case(&other.to_string_lossy())
    }
}

/// Execute full installation:
/// 1. Stop & uninstall old ZIME without touching user files
/// 2. Write fresh `zime-server.exe`, `zime-tsf.dll`, and `ZIME-Uninstall.exe` to `install_dir`
/// 3. Create `data_dir` (preserving any existing user files inside)
/// 4. Configure AppContainer ACLs on `install_dir` and user write ACLs on `data_dir`
/// 5. Write Registry (`InstallDir`, `DataDir`, Windows Uninstall entry)
/// 6. Register `zime-tsf.dll` with Windows TSF & configure autostart/shortcuts
/// 7. Download & enable any user-selected optional module packs into `data_dir`
/// 8. Launch `zime-server.exe` de-elevated
pub fn run_install(
    opts: &InstallOptions,
    on_progress: &mut dyn FnMut(u32, Option<&str>, Option<&str>),
) -> Result<ModuleInstallReport, String> {
    let install_dir = clean_path(opts.install_dir.clone());
    let data_dir = clean_path(opts.data_dir.clone());

    if install_dir.as_os_str().is_empty() || !install_dir.is_absolute() {
        return Err("请输入有效的程序安装绝对路径（例如 C:\\Program Files\\ZIME）".to_string());
    }
    if data_dir.as_os_str().is_empty() || !data_dir.is_absolute() {
        return Err("请输入有效的用户数据目录绝对路径".to_string());
    }

    let has_modules = !opts.selected_modules.is_empty();
    let p = |raw: u32| -> u32 {
        if has_modules {
            // Compress core install steps [0..94] -> [0..48] so module downloads get [50..94]
            (raw * 48) / 94
        } else {
            raw
        }
    };

    on_progress(p(10), Some("正在检测并卸载旧版 ZIME（不删除任何用户文件）..."), None);
    let mut step_log = |msg: &str| on_progress(p(20), Some(msg), None);
    let _prev = uninstall_previous_version(Some(&install_dir), &mut step_log);

    on_progress(p(35), Some(&format!("正在创建程序目录: {}", install_dir.display())), None);
    fs::create_dir_all(&install_dir)
        .map_err(|e| format!("无法创建程序安装目录 {}: {}", install_dir.display(), e))?;

    let target_server = install_dir.join("zime-server.exe");
    let target_dll = install_dir.join("zime-tsf.dll");
    let target_uninst = install_dir.join(UNINSTALL_EXE_NAME);

    // Handle locked existing files gracefully before writing fresh payloads
    let mut log_write = |msg: &str| on_progress(p(45), Some(msg), None);
    if target_dll.exists() {
        remove_or_schedule_delete(&target_dll, false, &mut log_write);
    }
    if target_server.exists() {
        remove_or_schedule_delete(&target_server, false, &mut log_write);
    }

    on_progress(p(48), Some("正在释放 zime-server.exe 与 zime-tsf.dll..."), None);
    fs::write(&target_server, ZIME_SERVER_BYTES)
        .map_err(|e| format!("写入 {} 失败: {}", target_server.display(), e))?;
    fs::write(&target_dll, ZIME_TSF_BYTES)
        .map_err(|e| format!("写入 {} 失败: {}", target_dll.display(), e))?;

    if let Ok(self_exe) = std::env::current_exe() {
        let self_clean = clean_path(self_exe);
        if !self_clean.eq_ignore_ascii_case(&target_uninst) {
            let _ = fs::copy(&self_clean, &target_uninst);
        }
    }

    on_progress(
        p(60),
        Some(&format!("正在准备用户数据目录（保留已有文件）: {}", data_dir.display())),
        None,
    );
    fs::create_dir_all(&data_dir)
        .map_err(|e| format!("无法创建用户数据目录 {}: {}", data_dir.display(), e))?;
    for sub in ["config", "data", "packs", "logs"] {
        let _ = fs::create_dir_all(data_dir.join(sub));
    }

    on_progress(p(70), Some("正在配置 AppContainer 与用户读写权限..."), None);
    let rx_mask = FILE_GENERIC_READ.0 | FILE_GENERIC_EXECUTE.0;
    if let Err(e) = grant_dir_acl_for_sids(&install_dir, &["S-1-15-2-1", "S-1-15-2-2"], rx_mask) {
        on_progress(p(72), Some(&format!("提示: 设置 AppContainer ACL 返回: {}", e)), None);
    }
    let rw_mask = FILE_GENERIC_READ.0 | FILE_GENERIC_WRITE.0 | FILE_GENERIC_EXECUTE.0 | DELETE.0;
    if let Err(e) = grant_dir_acl_for_sids(&data_dir, &["S-1-5-11"], rw_mask) {
        on_progress(p(74), Some(&format!("提示: 设置用户数据目录 ACL 返回: {}", e)), None);
    }

    on_progress(p(78), Some("正在写入安装目录、用户数据目录与系统卸载项..."), None);
    let inst_str = install_dir.to_string_lossy().to_string();
    let data_str = data_dir.to_string_lossy().to_string();
    write_reg_sz(HKEY_LOCAL_MACHINE, r"Software\ZIME", "InstallDir", &inst_str)?;
    write_reg_sz(HKEY_LOCAL_MACHINE, r"Software\ZIME", "DataDir", &data_str)?;
    write_reg_sz(HKEY_LOCAL_MACHINE, r"Software\ZIME", "Version", APP_VERSION)?;
    let _ = write_reg_sz(HKEY_CURRENT_USER, r"Software\ZIME", "InstallDir", &inst_str);
    let _ = write_reg_sz(HKEY_CURRENT_USER, r"Software\ZIME", "DataDir", &data_str);

    let uninst_key = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\ZIME";
    write_reg_sz(HKEY_LOCAL_MACHINE, uninst_key, "DisplayName", APP_DISPLAY_NAME)?;
    write_reg_sz(HKEY_LOCAL_MACHINE, uninst_key, "DisplayVersion", APP_VERSION)?;
    write_reg_sz(HKEY_LOCAL_MACHINE, uninst_key, "Publisher", "ZIME")?;
    write_reg_sz(HKEY_LOCAL_MACHINE, uninst_key, "InstallLocation", &inst_str)?;
    write_reg_sz(
        HKEY_LOCAL_MACHINE,
        uninst_key,
        "DisplayIcon",
        &format!("{},0", target_dll.display()),
    )?;
    write_reg_sz(
        HKEY_LOCAL_MACHINE,
        uninst_key,
        "UninstallString",
        &format!("\"{}\" --uninstall", target_uninst.display()),
    )?;
    let est_kb = ((ZIME_SERVER_BYTES.len() + ZIME_TSF_BYTES.len()) / 1024).max(1) as u32;
    let _ = write_reg_dword(HKEY_LOCAL_MACHINE, uninst_key, "EstimatedSize", est_kb);
    let _ = write_reg_dword(HKEY_LOCAL_MACHINE, uninst_key, "NoModify", 1);
    let _ = write_reg_dword(HKEY_LOCAL_MACHINE, uninst_key, "NoRepair", 1);

    on_progress(p(86), Some("正在注册 Windows TSF 系统输入法..."), None);
    call_dll_reg_entry(&target_dll, "DllRegisterServer")?;

    on_progress(p(90), Some("正在配置 Windows 登录自启动后台服务..."), None);
    let autostart_cmd = format!("\"{}\"", target_server.to_string_lossy());
    let _ = write_reg_sz(
        HKEY_LOCAL_MACHINE,
        r"Software\Microsoft\Windows\CurrentVersion\Run",
        "ZIME",
        &autostart_cmd,
    );

    if opts.create_shortcuts {
        on_progress(p(92), Some("正在创建「开始菜单」快捷方式..."), None);
        let sm_dir = start_menu_zime_dir();
        let _ = create_shortcut(
            &sm_dir.join("ZIME 设置.lnk"),
            &target_server,
            "--settings",
            "打开 ZIME 输入法设置与扩展包资源中心",
            &target_dll,
            &install_dir,
            "ZIME.Settings",
        );
        let _ = create_shortcut(
            &sm_dir.join("ZIME 软键盘.lnk"),
            &target_server,
            "--softkb",
            "打开 ZIME 归一化坐标软键盘",
            &target_dll,
            &install_dir,
            "ZIME.SoftKeyboard",
        );
        let _ = create_shortcut(
            &sm_dir.join("卸载 ZIME.lnk"),
            &target_uninst,
            "--uninstall",
            "卸载 ZIME 输入法（保留用户数据目录）",
            &target_uninst,
            &install_dir,
            "ZIME.Uninstall",
        );
    }

    let mod_report = if has_modules {
        on_progress(
            50,
            Some(&format!(
                "正在自动下载并启用已勾选的 {} 个模块包...",
                opts.selected_modules.len()
            )),
            None,
        );
        download_and_apply_modules(&data_dir, &opts.selected_modules, 50, 94, on_progress)
    } else {
        ModuleInstallReport::default()
    };

    if opts.launch_after_install {
        let has_config = data_dir.join("config").join("zime_config.json").exists();
        let launch_args = if opts.open_settings_on_launch || !has_config {
            "--register-tip --settings"
        } else {
            "--register-tip"
        };
        on_progress(96, Some("正在以普通用户权限注册语言列表并启动 ZIME 后台服务..."), Some(""));
        if let Err(e) = launch_de_elevated(&target_server, launch_args, &install_dir) {
            on_progress(98, Some(&format!("提示: 自动启动服务失败: {}（可手动启动）", e)), None);
        }
    } else {
        on_progress(96, Some("正在以普通用户权限注册 Windows 语言列表..."), Some(""));
        let _ = launch_de_elevated(&target_server, "--register-tip-only", &install_dir);
    }

    on_progress(
        100,
        Some(&format!(
            "安装完成！程序目录: {} | 用户数据目录: {}",
            install_dir.display(),
            data_dir.display()
        )),
        Some(""),
    );
    Ok(mod_report)
}

/// Execute clean uninstallation: removes binaries, TSF registration, shortcuts, and Uninstall entry,
/// while preserving ALL user files in `DataDir`.
pub fn run_uninstall(on_progress: &mut dyn FnMut(u32, &str)) -> Result<Option<PathBuf>, String> {
    on_progress(15, "正在停止服务并注销 ZIME Windows TSF 输入法...");
    let mut step_log = |msg: &str| on_progress(45, msg);
    let existing = uninstall_previous_version(None, &mut step_log);

    on_progress(70, "正在移除「开始菜单」快捷方式与系统卸载项...");
    let sm_dir = start_menu_zime_dir();
    if sm_dir.exists() {
        let _ = fs::remove_dir_all(&sm_dir);
    }

    let uninst_key = wide_null(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\ZIME");
    unsafe {
        let _ = RegDeleteTreeW(HKEY_LOCAL_MACHINE, PCWSTR(uninst_key.as_ptr()));
    }
    delete_reg_value_ignore_err(HKEY_LOCAL_MACHINE, r"Software\ZIME", "InstallDir");
    delete_reg_value_ignore_err(HKEY_CURRENT_USER, r"Software\ZIME", "InstallDir");
    delete_reg_value_ignore_err(
        HKEY_LOCAL_MACHINE,
        r"Software\Microsoft\Windows\CurrentVersion\Run",
        "ZIME",
    );
    delete_reg_value_ignore_err(
        HKEY_CURRENT_USER,
        r"Software\Microsoft\Windows\CurrentVersion\Run",
        "ZIME",
    );

    // If running from `<InstallDir>\ZIME-Uninstall.exe`, schedule self-deletion on reboot
    if let Ok(self_exe) = std::env::current_exe() {
        if self_exe
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.eq_ignore_ascii_case(UNINSTALL_EXE_NAME))
            .unwrap_or(false)
        {
            let w = wide_null(&self_exe.to_string_lossy());
            unsafe {
                let _ = MoveFileExW(PCWSTR(w.as_ptr()), PCWSTR::null(), MOVEFILE_DELAY_UNTIL_REBOOT);
            }
            if let Some(parent) = self_exe.parent() {
                let pw = wide_null(&parent.to_string_lossy());
                unsafe {
                    let _ = MoveFileExW(
                        PCWSTR(pw.as_ptr()),
                        PCWSTR::null(),
                        MOVEFILE_DELAY_UNTIL_REBOOT,
                    );
                }
            }
        }
    }

    let kept_data = existing.data_dir.unwrap_or_else(default_data_dir);
    on_progress(
        100,
        &format!(
            "卸载完成！用户数据目录已完整保留: {}",
            kept_data.display()
        ),
    );
    Ok(Some(kept_data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cleanup_preserves_user_files_and_removes_only_binaries() {
        let tmp = std::env::temp_dir().join(format!(
            "zime_inst_test_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        fs::create_dir_all(tmp.join("config")).unwrap();
        fs::create_dir_all(tmp.join("data")).unwrap();
        fs::create_dir_all(tmp.join("packs")).unwrap();

        fs::write(tmp.join("zime-server.exe"), b"fake-exe").unwrap();
        fs::write(tmp.join("zime-tsf.dll"), b"fake-dll").unwrap();
        fs::write(tmp.join("zime-tsf.dll.old.123"), b"old-dll").unwrap();
        fs::write(tmp.join("config").join("zime_config.json"), b"{\"keep\":true}").unwrap();
        fs::write(tmp.join("data").join("user_profile.json"), b"{\"words\":1}").unwrap();
        fs::write(tmp.join("packs").join("manifest.json"), b"{}").unwrap();
        fs::write(tmp.join("my_notes.txt"), b"user-file").unwrap();

        let mut logs = Vec::new();
        cleanup_program_binaries_only(&tmp, None, true, &mut |m| logs.push(m.to_string()));

        assert!(!tmp.join("zime-server.exe").exists());
        assert!(!tmp.join("zime-tsf.dll").exists());
        assert!(!tmp.join("zime-tsf.dll.old.123").exists());

        // User files MUST be 100% preserved!
        assert!(tmp.join("config").join("zime_config.json").exists());
        assert!(tmp.join("data").join("user_profile.json").exists());
        assert!(tmp.join("packs").join("manifest.json").exists());
        assert!(tmp.join("my_notes.txt").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_embedded_payloads_non_empty_and_default_dirs_separated() {
        assert!(ZIME_SERVER_BYTES.len() > 100_000, "embedded zime-server.exe too small");
        assert!(ZIME_TSF_BYTES.len() > 20_000, "embedded zime-tsf.dll too small");
        let inst = default_install_dir();
        let data = default_data_dir();
        assert_ne!(
            inst.to_string_lossy().to_ascii_lowercase(),
            data.to_string_lossy().to_ascii_lowercase(),
            "default install dir and user data dir must be separate locations"
        );
    }
}
