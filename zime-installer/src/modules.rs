use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::GetLastError;
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
    WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption,
    WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ACCESS_TYPE_NAMED_PROXY,
    WINHTTP_FLAG_SECURE, WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2, WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3,
    WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS, WINHTTP_OPTION_SECURE_PROTOCOLS,
    WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD,
    REG_SZ, REG_VALUE_TYPE,
};
use zime_core::{EngineConfig, KeyboardLayout, ShuangpinScheme};
use zime_runtime::RuntimeConfig;

use crate::engine::{clean_path, wide_null};

pub const DEFAULT_GITHUB_REPO_URL: &str = "https://github.com/Zhizhu0/zime-packs";
pub const DEFAULT_RAW_BASE_URL: &str = "https://raw.githubusercontent.com/Zhizhu0/zime-packs/main";
pub const DEFAULT_JSDELIVR_RAW_BASE_URL: &str =
    "https://cdn.jsdelivr.net/gh/Zhizhu0/zime-packs@main";

static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModuleId {
    ZhDict,
    EnDict,
    WordLm,
    CharLm,
    Emoji,
    Shuangpin,
    NumberMap,
    SymbolMap,
    Layout,
}

impl ModuleId {
    pub const ALL: [ModuleId; 9] = [
        ModuleId::ZhDict,
        ModuleId::EnDict,
        ModuleId::WordLm,
        ModuleId::CharLm,
        ModuleId::Emoji,
        ModuleId::Shuangpin,
        ModuleId::NumberMap,
        ModuleId::SymbolMap,
        ModuleId::Layout,
    ];

    pub fn cli_key(self) -> &'static str {
        match self {
            ModuleId::ZhDict => "zh_dict",
            ModuleId::EnDict => "en_dict",
            ModuleId::WordLm => "word_lm",
            ModuleId::CharLm => "char_lm",
            ModuleId::Emoji => "emoji",
            ModuleId::Shuangpin => "shuangpin",
            ModuleId::NumberMap => "number_map",
            ModuleId::SymbolMap => "symbol_map",
            ModuleId::Layout => "layout",
        }
    }

    pub fn from_cli_key(s: &str) -> Option<Self> {
        let key = s.trim().to_ascii_lowercase();
        Self::ALL.iter().copied().find(|m| m.cli_key() == key)
    }

    pub fn title(self) -> &'static str {
        match self {
            ModuleId::ZhDict => "基础中文词库",
            ModuleId::EnDict => "基础英文词库",
            ModuleId::WordLm => "词级 N-gram 模型",
            ModuleId::CharLm => "字级 N-gram 模型",
            ModuleId::Emoji => "Emoji 候选映射",
            ModuleId::Shuangpin => "双拼方案 · 小鹤",
            ModuleId::NumberMap => "数字键位映射",
            ModuleId::SymbolMap => "符号键位映射",
            ModuleId::Layout => "空间键盘布局",
        }
    }

    pub fn rel_path(self) -> &'static str {
        match self {
            ModuleId::ZhDict => "dicts/base/rime_ice_zh.tsv",
            ModuleId::EnDict => "dicts/base/en_wanxiang.tsv",
            ModuleId::WordLm => "ngram/zh_trigram.bin",
            ModuleId::CharLm => "ngram/zh_char_trigram.bin",
            ModuleId::Emoji => "mappings/emoji/emoji_zh.txt",
            ModuleId::Shuangpin => "shuangpin/xiaohe.json",
            ModuleId::NumberMap => "mappings/numbers/default_qwerty_top.json",
            ModuleId::SymbolMap => "mappings/symbols/default_symbols.json",
            ModuleId::Layout => "layouts/qwerty_staggered.json",
        }
    }

    pub fn is_release_asset(self) -> bool {
        matches!(self, ModuleId::WordLm | ModuleId::CharLm)
    }

    pub fn size_hint(self) -> &'static str {
        match self {
            ModuleId::ZhDict => "~10.3 MB",
            ModuleId::EnDict => "~0.9 MB",
            ModuleId::WordLm => "~56.9 MB",
            ModuleId::CharLm => "~47.7 MB",
            ModuleId::Emoji => "~24 KB",
            ModuleId::Shuangpin => "~1 KB",
            ModuleId::NumberMap => "~1 KB",
            ModuleId::SymbolMap => "~1 KB",
            ModuleId::Layout => "~2 KB",
        }
    }

    pub fn approx_bytes(self) -> u64 {
        match self {
            ModuleId::ZhDict => 10_258_362,
            ModuleId::EnDict => 932_551,
            ModuleId::WordLm => 56_952_844,
            ModuleId::CharLm => 47_732_022,
            ModuleId::Emoji => 24_581,
            ModuleId::Shuangpin => 1_093,
            ModuleId::NumberMap => 328,
            ModuleId::SymbolMap => 736,
            ModuleId::Layout => 2_122,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ModuleStatus {
    pub id: ModuleId,
    /// True when the module is already configured in `zime_config.json` (and its referenced file exists on disk).
    pub installed: bool,
    /// True when the recommended pack file already exists in `<data_dir>/packs/<rel_path>`.
    pub local_cached: bool,
}

impl ModuleStatus {
    pub fn checkbox_label(&self) -> String {
        if self.installed {
            format!("{} (已安装)", self.id.title())
        } else if self.local_cached {
            format!("{} (本地已缓存)", self.id.title())
        } else {
            format!("{} ({})", self.id.title(), self.id.size_hint())
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ModuleInstallReport {
    pub succeeded: Vec<ModuleId>,
    pub failed: Vec<(ModuleId, String)>,
}

#[derive(Debug, Clone, Deserialize)]
struct MirrorConfig {
    #[serde(default = "default_mirror_preset")]
    preset: String,
    #[serde(default)]
    proxy_prefix: String,
    #[serde(default)]
    custom_raw_base_url: String,
    #[serde(default)]
    custom_release_base_url: String,
    #[serde(default = "default_true")]
    fallback_to_github: bool,
}

fn default_mirror_preset() -> String {
    "github".to_string()
}

fn default_true() -> bool {
    true
}

impl Default for MirrorConfig {
    fn default() -> Self {
        Self {
            preset: default_mirror_preset(),
            proxy_prefix: String::new(),
            custom_raw_base_url: String::new(),
            custom_release_base_url: String::new(),
            fallback_to_github: true,
        }
    }
}

#[derive(Debug, Deserialize)]
struct NumberMapPack {
    #[serde(default = "default_true")]
    allow_literal_digits: bool,
    number_map: HashMap<char, char>,
}

#[derive(Debug, Deserialize)]
struct SymbolMapPack {
    symbol_map: HashMap<String, Vec<String>>,
}

pub fn join_rel(root: &Path, rel: &str) -> PathBuf {
    let mut out = root.to_path_buf();
    for seg in rel.split(['/', '\\']) {
        if !seg.is_empty() && seg != "." && seg != ".." {
            out.push(seg);
        }
    }
    out
}

fn file_non_empty(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.is_file() && m.len() > 0).unwrap_or(false)
}

fn resolve_configured_asset_exists(raw: &str, packs_root: &Path) -> bool {
    let stripped = raw.trim().trim_matches(|c| c == '"' || c == '\'').trim();
    if stripped.is_empty() {
        return false;
    }
    let pb = Path::new(stripped);
    if pb.is_absolute() {
        return file_non_empty(pb);
    }
    let norm = stripped.replace('\\', "/");
    let mapped = match norm.as_str() {
        "data/rime_ice_zh.tsv" => "dicts/base/rime_ice_zh.tsv",
        "data/zh_lexicon.tsv" => "dicts/base/zh_lexicon.tsv",
        "data/en_lexicon.tsv" => "dicts/base/en_lexicon.tsv",
        "data/en_common_ext.tsv" => "dicts/base/en_common_ext.tsv",
        "data/zh_trigram.bin" => "ngram/zh_trigram.bin",
        "data/zh_char_trigram.bin" => "ngram/zh_char_trigram.bin",
        "data/corpus.txt" => "ngram/corpus.txt",
        other => other,
    };
    file_non_empty(&join_rel(packs_root, mapped))
}

/// Detect which core ZIME modules are already installed/configured in `data_dir`
/// and which ones are missing.
pub fn detect_modules(data_dir: &Path) -> Vec<ModuleStatus> {
    let packs_root = data_dir.join("packs");
    let config_path = data_dir.join("config").join("zime_config.json");
    let cfg = if config_path.exists() {
        RuntimeConfig::from_file(&config_path).ok().map(|c| c.engine)
    } else {
        None
    };

    ModuleId::ALL
        .iter()
        .copied()
        .map(|id| {
            let local_cached = file_non_empty(&join_rel(&packs_root, id.rel_path()));
            let installed = match &cfg {
                None => false,
                Some(c) => match id {
                    ModuleId::ZhDict => c
                        .zh_dicts
                        .iter()
                        .any(|p| resolve_configured_asset_exists(p, &packs_root)),
                    ModuleId::EnDict => c
                        .en_dicts
                        .iter()
                        .any(|p| resolve_configured_asset_exists(p, &packs_root)),
                    ModuleId::WordLm => c
                        .lm_bin
                        .as_deref()
                        .map(|p| resolve_configured_asset_exists(p, &packs_root))
                        .unwrap_or(false),
                    ModuleId::CharLm => c
                        .char_lm_bin
                        .as_deref()
                        .map(|p| resolve_configured_asset_exists(p, &packs_root))
                        .unwrap_or(false),
                    ModuleId::Emoji => {
                        c.emoji.enabled
                            && c.emoji
                                .dict_paths
                                .iter()
                                .any(|p| resolve_configured_asset_exists(p, &packs_root))
                    }
                    ModuleId::Shuangpin => match &c.custom_shuangpin {
                        Some(sp) => !sp.initials.is_empty(),
                        None => !c.shuangpin_scheme.trim().is_empty(),
                    },
                    ModuleId::NumberMap => !c.number_map.is_empty(),
                    ModuleId::SymbolMap => !c.symbol_map.is_empty(),
                    ModuleId::Layout => match &c.spatial.custom_layout {
                        Some(layout) => !layout.keys.is_empty(),
                        None => !c.spatial.layout_name.trim().is_empty(),
                    },
                },
            };
            ModuleStatus {
                id,
                installed,
                local_cached,
            }
        })
        .collect()
}

fn load_mirror_config(data_dir: &Path) -> MirrorConfig {
    let path = data_dir.join("config").join("mirror.json");
    fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<MirrorConfig>(&s).ok())
        .unwrap_or_default()
}

fn apply_proxy_prefix(prefix: &str, url: &str) -> String {
    let p = prefix.trim();
    if p.is_empty() {
        return url.to_string();
    }
    if p.ends_with('/') {
        format!("{}{}", p, url)
    } else {
        format!("{}/{}", p, url)
    }
}

fn repo_url() -> String {
    std::env::var("ZIME_PACKS_REPO_URL").unwrap_or_else(|_| DEFAULT_GITHUB_REPO_URL.to_string())
}

fn official_raw_base_url() -> String {
    if let Ok(v) = std::env::var("ZIME_PACKS_RAW_BASE_URL") {
        let trimmed = v.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    DEFAULT_RAW_BASE_URL.to_string()
}

fn official_release_base_url() -> String {
    if let Ok(v) = std::env::var("ZIME_PACKS_RELEASE_BASE_URL") {
        let trimmed = v.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    format!("{}/releases/latest/download", repo_url().trim_end_matches('/'))
}

fn candidate_urls(mirror: &MirrorConfig, rel_path: &str, is_release: bool) -> Vec<String> {
    let clean = rel_path.replace('\\', "/");
    let clean = clean.trim_start_matches('/');
    let file_name = clean.rsplit('/').next().unwrap_or(clean);

    let official_raw = official_raw_base_url();
    let official_rel = official_release_base_url();

    let raw_base = if let Ok(v) = std::env::var("ZIME_PACKS_RAW_BASE_URL") {
        let t = v.trim().trim_end_matches('/');
        if !t.is_empty() {
            t.to_string()
        } else {
            official_raw.clone()
        }
    } else {
        match mirror.preset.trim().to_ascii_lowercase().as_str() {
            "jsdelivr" => DEFAULT_JSDELIVR_RAW_BASE_URL.to_string(),
            "proxy" if !mirror.proxy_prefix.trim().is_empty() => {
                apply_proxy_prefix(&mirror.proxy_prefix, &official_raw)
            }
            "custom" if !mirror.custom_raw_base_url.trim().is_empty() => {
                mirror.custom_raw_base_url.trim().trim_end_matches('/').to_string()
            }
            _ => official_raw.clone(),
        }
    };

    let rel_base = if let Ok(v) = std::env::var("ZIME_PACKS_RELEASE_BASE_URL") {
        let t = v.trim().trim_end_matches('/');
        if !t.is_empty() {
            t.to_string()
        } else {
            official_rel.clone()
        }
    } else {
        match mirror.preset.trim().to_ascii_lowercase().as_str() {
            "jsdelivr" if !mirror.custom_release_base_url.trim().is_empty() => {
                mirror.custom_release_base_url.trim().trim_end_matches('/').to_string()
            }
            "proxy" if !mirror.proxy_prefix.trim().is_empty() => {
                apply_proxy_prefix(&mirror.proxy_prefix, &official_rel)
            }
            "custom" if !mirror.custom_release_base_url.trim().is_empty() => {
                mirror.custom_release_base_url.trim().trim_end_matches('/').to_string()
            }
            _ => official_rel.clone(),
        }
    };

    let primary = if is_release {
        format!("{}/{}", rel_base, file_name)
    } else {
        format!("{}/{}", raw_base, clean)
    };

    let mut urls = vec![primary.clone()];
    if mirror.fallback_to_github {
        let fallback = if is_release {
            format!("{}/{}", official_rel, file_name)
        } else {
            format!("{}/{}", official_raw, clean)
        };
        if fallback != primary {
            urls.push(fallback);
        }
    }
    urls
}

// ============================================================================
// Pure-Rust WinHTTP Downloader (mirrors zime-server/src/packs.rs)
// ============================================================================

struct WinHttpHandle(*mut core::ffi::c_void);

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

fn parse_http_url(url: &str) -> Result<(bool, String, u16, String), String> {
    let trimmed = url.trim();
    let (secure, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!("仅支持 http/https URL: {}", trimmed));
    };
    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = if let Some((h, p)) = authority.rsplit_once(':') {
        let parsed = p
            .parse::<u16>()
            .map_err(|_| format!("无效端口号: {}", authority))?;
        (h.to_string(), parsed)
    } else {
        (authority.to_string(), if secure { 443 } else { 80 })
    };
    if host.is_empty() {
        return Err(format!("无效主机名: {}", trimmed));
    }
    Ok((secure, host, port, path_and_query.to_string()))
}

fn normalize_winhttp_proxy(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("socks") {
        return None;
    }
    if trimmed.contains('=') {
        let mut https_val = None;
        let mut http_val = None;
        for part in trimmed.split(';') {
            if let Some((k, v)) = part.split_once('=') {
                let kl = k.trim().to_ascii_lowercase();
                let vt = v
                    .trim()
                    .trim_start_matches("http://")
                    .trim_start_matches("https://")
                    .trim_end_matches('/');
                if vt.is_empty() {
                    continue;
                }
                match kl.as_str() {
                    "https" => https_val = Some(vt.to_string()),
                    "http" => http_val = Some(vt.to_string()),
                    _ => {}
                }
            }
        }
        return https_val.or(http_val);
    }
    let stripped = trimmed
        .trim_start_matches("http://")
        .trim_start_matches("https://")
        .trim_end_matches('/');
    if stripped.is_empty() {
        None
    } else {
        Some(stripped.to_string())
    }
}

fn detect_winhttp_proxy() -> Option<String> {
    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        if let Ok(val) = std::env::var(key) {
            if let Some(norm) = normalize_winhttp_proxy(&val) {
                return Some(norm);
            }
        }
    }

    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings"),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
        .is_err()
        {
            return None;
        }

        let mut enable: u32 = 0;
        let mut enable_len: u32 = std::mem::size_of::<u32>() as u32;
        let mut val_type = REG_VALUE_TYPE::default();
        let enabled_ok = RegQueryValueExW(
            hkey,
            w!("ProxyEnable"),
            None,
            Some(&mut val_type),
            Some(&mut enable as *mut u32 as *mut u8),
            Some(&mut enable_len),
        )
        .is_ok()
            && val_type == REG_DWORD
            && enable != 0;

        if !enabled_ok {
            let _ = RegCloseKey(hkey);
            return None;
        }

        let mut buf_bytes: u32 = 0;
        let mut str_type = REG_VALUE_TYPE::default();
        if RegQueryValueExW(
            hkey,
            w!("ProxyServer"),
            None,
            Some(&mut str_type),
            None,
            Some(&mut buf_bytes),
        )
        .is_err()
            || buf_bytes < 2
            || str_type != REG_SZ
        {
            let _ = RegCloseKey(hkey);
            return None;
        }

        let mut wide = vec![0u16; (buf_bytes as usize + 1) / 2];
        let mut read_bytes = buf_bytes;
        let ok = RegQueryValueExW(
            hkey,
            w!("ProxyServer"),
            None,
            None,
            Some(wide.as_mut_ptr() as *mut u8),
            Some(&mut read_bytes),
        )
        .is_ok();
        let _ = RegCloseKey(hkey);
        if !ok {
            return None;
        }

        let nul_pos = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
        let raw = String::from_utf16_lossy(&wide[..nul_pos]);
        normalize_winhttp_proxy(&raw)
    }
}

fn winhttp_download_once(
    url: &str,
    tmp_path: &Path,
    proxy: Option<&str>,
    on_bytes: &mut dyn FnMut(u64, Option<u64>),
) -> Result<(u32, u64), String> {
    let (secure, host, port, path_and_query) = parse_http_url(url)?;

    unsafe {
        let agent_w = wide_null("ZIME-Installer/0.1 (WinHTTP)");
        let proxy_w = proxy.map(wide_null);
        let bypass_w = wide_null("<local>");

        let h_session = if let Some(pw) = &proxy_w {
            WinHttpOpen(
                PCWSTR(agent_w.as_ptr()),
                WINHTTP_ACCESS_TYPE_NAMED_PROXY,
                PCWSTR(pw.as_ptr()),
                PCWSTR(bypass_w.as_ptr()),
                0,
            )
        } else {
            WinHttpOpen(
                PCWSTR(agent_w.as_ptr()),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            )
        };
        if h_session.is_null() {
            return Err(format!("WinHttpOpen 失败: {:?}", GetLastError()));
        }
        let session = WinHttpHandle(h_session);

        let _ = WinHttpSetTimeouts(session.0, 15_000, 15_000, 30_000, 120_000);

        let tls_flags: u32 =
            WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2 | WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3;
        let _ = WinHttpSetOption(
            Some(session.0),
            WINHTTP_OPTION_SECURE_PROTOCOLS,
            Some(&tls_flags.to_ne_bytes()),
        );

        let host_w = wide_null(&host);
        let h_connect = WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), port, 0);
        if h_connect.is_null() {
            return Err(format!("连接 {} 失败: {:?}", host, GetLastError()));
        }
        let connect = WinHttpHandle(h_connect);

        let verb_w = wide_null("GET");
        let path_w = wide_null(&path_and_query);
        let req_flags = if secure {
            WINHTTP_FLAG_SECURE
        } else {
            WINHTTP_OPEN_REQUEST_FLAGS(0)
        };
        let h_request = WinHttpOpenRequest(
            connect.0,
            PCWSTR(verb_w.as_ptr()),
            PCWSTR(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            req_flags,
        );
        if h_request.is_null() {
            return Err(format!("WinHttpOpenRequest 失败: {:?}", GetLastError()));
        }
        let request = WinHttpHandle(h_request);

        let redir_policy: u32 = WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS;
        let _ = WinHttpSetOption(
            Some(request.0),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(&redir_policy.to_ne_bytes()),
        );

        WinHttpSendRequest(request.0, None, None, 0, 0, 0)
            .map_err(|e| format!("发送请求失败: {}", e))?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut())
            .map_err(|e| format!("接收响应失败: {}", e))?;

        let mut status_code: u32 = 0;
        let mut status_size: u32 = std::mem::size_of::<u32>() as u32;
        let mut header_index: u32 = 0;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status_code as *mut u32 as *mut core::ffi::c_void),
            &mut status_size,
            &mut header_index,
        )
        .map_err(|e| format!("读取 HTTP 状态码失败: {}", e))?;

        if status_code != 200 {
            return Ok((status_code, 0));
        }

        let total_expected: Option<u64> = {
            let mut cl_buf = [0u16; 64];
            let mut cl_size = (cl_buf.len() * 2) as u32;
            let mut cl_idx: u32 = 0;
            if WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_CONTENT_LENGTH,
                PCWSTR::null(),
                Some(cl_buf.as_mut_ptr() as *mut core::ffi::c_void),
                &mut cl_size,
                &mut cl_idx,
            )
            .is_ok()
            {
                let chars = (cl_size as usize) / 2;
                let s = String::from_utf16_lossy(&cl_buf[..chars.min(cl_buf.len())]);
                s.trim()
                    .trim_end_matches('\0')
                    .parse::<u64>()
                    .ok()
                    .filter(|&v| v > 0)
            } else {
                None
            }
        };

        let file = File::create(tmp_path)
            .map_err(|e| format!("创建临时下载文件 {} 失败: {}", tmp_path.display(), e))?;
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        let mut buf = vec![0u8; 64 * 1024];
        let mut total: u64 = 0;
        let mut last_emit = Instant::now();

        on_bytes(0, total_expected);

        loop {
            let mut bytes_read: u32 = 0;
            WinHttpReadData(
                request.0,
                buf.as_mut_ptr() as *mut core::ffi::c_void,
                buf.len() as u32,
                &mut bytes_read,
            )
            .map_err(|e| format!("读取网络数据失败: {}", e))?;
            if bytes_read == 0 {
                break;
            }
            writer
                .write_all(&buf[..bytes_read as usize])
                .map_err(|e| format!("写入下载文件失败: {}", e))?;
            total += bytes_read as u64;
            if last_emit.elapsed() >= Duration::from_millis(120) {
                on_bytes(total, total_expected);
                last_emit = Instant::now();
            }
        }

        writer
            .flush()
            .map_err(|e| format!("刷新下载缓冲失败: {}", e))?;
        on_bytes(total, total_expected.or(Some(total)));
        Ok((status_code, total))
    }
}

fn download_url_to_file(
    url: &str,
    dst: &Path,
    on_bytes: &mut dyn FnMut(u64, Option<u64>),
) -> Result<u64, String> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("无法创建目录 {}: {}", parent.display(), e))?;
    }
    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dst.with_extension(format!(
        "{}.downloading.{}.{}",
        dst.extension().and_then(|e| e.to_str()).unwrap_or("tmp"),
        std::process::id(),
        seq
    ));
    let _ = fs::remove_file(&tmp);

    let sys_proxy = detect_winhttp_proxy();
    let mut last_err = String::new();
    for attempt in 1..=3 {
        let _ = fs::remove_file(&tmp);
        match winhttp_download_once(url, &tmp, sys_proxy.as_deref(), on_bytes) {
            Ok((200, total)) if total > 0 => {
                if dst.exists() {
                    let _ = fs::remove_file(dst);
                }
                fs::rename(&tmp, dst)
                    .map_err(|e| format!("保存下载文件到 {} 失败: {}", dst.display(), e))?;
                return Ok(total);
            }
            Ok((200, _)) => {
                let _ = fs::remove_file(&tmp);
                last_err = format!("下载的文件为空: {}", url);
            }
            Ok((code, _)) => {
                let _ = fs::remove_file(&tmp);
                if (400..500).contains(&code) {
                    return Err(format!("下载失败 ({}): HTTP {}", url, code));
                }
                last_err = format!("HTTP {}", code);
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                last_err = e;
            }
        }
        if attempt < 3 {
            thread::sleep(Duration::from_millis(500 * attempt as u64));
        }
    }
    Err(format!("下载失败 ({}): {}", url, last_err))
}

fn ensure_remote_asset(
    packs_root: &Path,
    mirror: &MirrorConfig,
    rel_path: &str,
    is_release: bool,
    on_bytes: &mut dyn FnMut(u64, Option<u64>),
) -> Result<(PathBuf, bool), String> {
    let local_path = clean_path(join_rel(packs_root, rel_path));
    if file_non_empty(&local_path) {
        return Ok((local_path, true));
    }
    let urls = candidate_urls(mirror, rel_path, is_release);
    let mut last_err = String::new();
    for url in &urls {
        match download_url_to_file(url, &local_path, on_bytes) {
            Ok(_) => return Ok((local_path, false)),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

fn format_bytes(n: u64) -> String {
    if n >= 1024 * 1024 {
        format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
    } else if n >= 1024 {
        format!("{:.1} KB", n as f64 / 1024.0)
    } else {
        format!("{} B", n)
    }
}

fn push_unique_path(list: &mut Vec<String>, local_str: String, rel_path: &str) {
    let norm_target = local_str.replace('\\', "/").to_ascii_lowercase();
    let norm_rel = rel_path.trim_start_matches('/').replace('\\', "/").to_ascii_lowercase();
    list.retain(|p| {
        let np = p.replace('\\', "/").to_ascii_lowercase();
        np != norm_target && !np.ends_with(&format!("/{}", norm_rel)) && np != norm_rel
    });
    list.push(local_str);
}

fn load_or_create_config(data_dir: &Path) -> RuntimeConfig {
    let config_path = data_dir.join("config").join("zime_config.json");
    if config_path.exists() {
        if let Ok(cfg) = RuntimeConfig::from_file(&config_path) {
            return cfg;
        }
    }
    let mut cfg = RuntimeConfig::empty();
    cfg.engine.user_model.profile_path =
        clean_path(data_dir.join("data").join("user_profile.json"))
            .to_string_lossy()
            .to_string();
    cfg
}

/// Apply a locally downloaded module file to `cfg` (same config format as `zime-server`).
pub fn apply_local_module_to_config(
    cfg: &mut EngineConfig,
    module: ModuleId,
    local_path: &Path,
) -> Result<(), String> {
    let local_str = clean_path(local_path.to_path_buf())
        .to_string_lossy()
        .to_string();
    match module {
        ModuleId::ZhDict => {
            push_unique_path(&mut cfg.zh_dicts, local_str, module.rel_path());
        }
        ModuleId::EnDict => {
            push_unique_path(&mut cfg.en_dicts, local_str, module.rel_path());
        }
        ModuleId::WordLm => {
            cfg.lm_bin = Some(local_str);
        }
        ModuleId::CharLm => {
            cfg.char_lm_bin = Some(local_str);
        }
        ModuleId::Emoji => {
            cfg.emoji.enabled = true;
            push_unique_path(&mut cfg.emoji.dict_paths, local_str, module.rel_path());
        }
        ModuleId::Shuangpin => {
            let txt = fs::read_to_string(local_path)
                .map_err(|e| format!("读取双拼方案失败: {}", e))?;
            let scheme: ShuangpinScheme = serde_json::from_str(&txt)
                .map_err(|e| format!("解析双拼方案 JSON 失败: {}", e))?;
            cfg.shuangpin_scheme = scheme.name.clone();
            cfg.custom_shuangpin = Some(scheme);
        }
        ModuleId::NumberMap => {
            let txt = fs::read_to_string(local_path)
                .map_err(|e| format!("读取数字映射失败: {}", e))?;
            let pack: NumberMapPack = serde_json::from_str(&txt)
                .map_err(|e| format!("解析数字映射 JSON 失败: {}", e))?;
            cfg.number_map = pack.number_map;
            cfg.allow_literal_digits = pack.allow_literal_digits;
        }
        ModuleId::SymbolMap => {
            let txt = fs::read_to_string(local_path)
                .map_err(|e| format!("读取符号映射失败: {}", e))?;
            let pack: SymbolMapPack = serde_json::from_str(&txt)
                .map_err(|e| format!("解析符号映射 JSON 失败: {}", e))?;
            cfg.symbol_map = pack.symbol_map;
        }
        ModuleId::Layout => {
            let txt = fs::read_to_string(local_path)
                .map_err(|e| format!("读取键盘布局失败: {}", e))?;
            let layout: KeyboardLayout = serde_json::from_str(&txt)
                .map_err(|e| format!("解析键盘布局 JSON 失败: {}", e))?;
            let raw_val: serde_json::Value = serde_json::from_str(&txt).unwrap_or_default();
            let key_groups: HashMap<char, Vec<char>> = raw_val
                .get("key_groups")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            cfg.spatial.layout_name = layout.name.clone();
            cfg.spatial.custom_layout = Some(layout);
            cfg.spatial.key_groups = key_groups;
        }
    }
    Ok(())
}

/// Download (if not locally cached) and enable all `selected` modules into `data_dir`.
/// Progress is mapped linearly across `[pct_start, pct_end]`.
/// `on_progress(pct, log_line_opt, live_status_opt)`:
/// - `log_line_opt`: appended as a permanent line in the installer log box
/// - `live_status_opt`: replaces the live in-progress status line (`Some("")` clears it)
pub fn download_and_apply_modules(
    data_dir: &Path,
    selected: &[ModuleId],
    pct_start: u32,
    pct_end: u32,
    on_progress: &mut dyn FnMut(u32, Option<&str>, Option<&str>),
) -> ModuleInstallReport {
    let mut report = ModuleInstallReport::default();
    if selected.is_empty() {
        return report;
    }

    let packs_root = data_dir.join("packs");
    let config_dir = data_dir.join("config");
    let config_path = config_dir.join("zime_config.json");
    let _ = fs::create_dir_all(&packs_root);
    let _ = fs::create_dir_all(&config_dir);

    let mirror = load_mirror_config(data_dir);

    // Best-effort sync manifest.json so Settings Resource Center has the catalog immediately
    if !file_non_empty(&packs_root.join("manifest.json")) {
        on_progress(
            pct_start,
            Some("正在同步扩展包资源清单 (manifest.json)..."),
            None,
        );
        let mut noop = |_got: u64, _tot: Option<u64>| {};
        if let Err(e) = ensure_remote_asset(&packs_root, &mirror, "manifest.json", false, &mut noop) {
            on_progress(
                pct_start,
                Some(&format!("提示: 同步 manifest.json 失败（不影响模块下载）: {}", e)),
                None,
            );
        }
    }

    let mut cfg = load_or_create_config(data_dir);

    // Give tiny config JSON files a small floor weight so progress visibly moves on every item
    const MIN_WEIGHT: u64 = 128 * 1024;
    let weights: Vec<u64> = selected
        .iter()
        .map(|m| m.approx_bytes().max(MIN_WEIGHT))
        .collect();
    let total_weight: u64 = weights.iter().sum::<u64>().max(1);
    let mut completed_weight: u64 = 0;
    let pct_span = pct_end.saturating_sub(pct_start);

    for (idx, &module) in selected.iter().enumerate() {
        let item_weight = weights[idx];
        let base_pct = pct_start + ((completed_weight * pct_span as u64) / total_weight) as u32;
        on_progress(
            base_pct,
            Some(&format!(
                "[{}/{}] 正在准备「{}」({})...",
                idx + 1,
                selected.len(),
                module.title(),
                module.size_hint()
            )),
            None,
        );

        let mut on_bytes = |got: u64, total_opt: Option<u64>| {
            let expected = total_opt.unwrap_or_else(|| module.approx_bytes()).max(1);
            let frac = (got as f64 / expected as f64).clamp(0.0, 1.0);
            let cur_w = completed_weight + ((item_weight as f64) * frac) as u64;
            let pct = (pct_start + ((cur_w * pct_span as u64) / total_weight) as u32).min(pct_end);
            let live = match total_opt {
                Some(tot) if tot > 0 => format!(
                    "  ↳ 正在下载「{}」: {} / {} ({}%)",
                    module.title(),
                    format_bytes(got),
                    format_bytes(tot),
                    ((got * 100) / tot).min(100)
                ),
                _ => format!("  ↳ 正在下载「{}」: {}", module.title(), format_bytes(got)),
            };
            on_progress(pct, None, Some(&live));
        };

        match ensure_remote_asset(
            &packs_root,
            &mirror,
            module.rel_path(),
            module.is_release_asset(),
            &mut on_bytes,
        ) {
            Ok((local_path, was_cached)) => {
                match apply_local_module_to_config(&mut cfg.engine, module, &local_path) {
                    Ok(()) => {
                        if let Err(e) = cfg.save_to_file(&config_path) {
                            let err_msg = format!("写入配置失败: {}", e);
                            on_progress(
                                base_pct,
                                Some(&format!("警告: 启用「{}」失败: {}", module.title(), err_msg)),
                                Some(""),
                            );
                            report.failed.push((module, err_msg));
                        } else {
                            let note = if was_cached {
                                format!("  ✓ 已复用本地缓存并启用「{}」", module.title())
                            } else {
                                format!("  ✓ 已下载并启用「{}」", module.title())
                            };
                            completed_weight += item_weight;
                            let done_pct =
                                (pct_start + ((completed_weight * pct_span as u64) / total_weight) as u32)
                                    .min(pct_end);
                            on_progress(done_pct, Some(&note), Some(""));
                            report.succeeded.push(module);
                            continue;
                        }
                    }
                    Err(e) => {
                        on_progress(
                            base_pct,
                            Some(&format!("警告: 应用「{}」失败: {}", module.title(), e)),
                            Some(""),
                        );
                        report.failed.push((module, e));
                    }
                }
            }
            Err(e) => {
                on_progress(
                    base_pct,
                    Some(&format!(
                        "警告: 下载「{}」失败: {}（安装完成后可在设置中心重试）",
                        module.title(),
                        e
                    )),
                    Some(""),
                );
                report.failed.push((module, e));
            }
        }
        completed_weight += item_weight;
    }

    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "zime_mod_test_{}_{}_{}",
            tag,
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_detect_modules_empty_dir_reports_all_uninstalled() {
        let tmp = make_temp_dir("empty");
        let statuses = detect_modules(&tmp);
        assert_eq!(statuses.len(), ModuleId::ALL.len());
        assert!(statuses.iter().all(|s| !s.installed && !s.local_cached));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_detect_and_apply_cached_modules_preserves_existing_settings() {
        let tmp = make_temp_dir("apply");
        let packs = tmp.join("packs");
        fs::create_dir_all(packs.join("dicts/base")).unwrap();
        fs::create_dir_all(packs.join("shuangpin")).unwrap();
        fs::create_dir_all(packs.join("mappings/numbers")).unwrap();
        fs::create_dir_all(packs.join("mappings/symbols")).unwrap();
        fs::create_dir_all(packs.join("mappings/emoji")).unwrap();
        fs::create_dir_all(packs.join("layouts")).unwrap();
        fs::create_dir_all(tmp.join("config")).unwrap();

        // Pre-seed local cached pack files (no network needed)
        fs::write(packs.join("manifest.json"), "{}").unwrap();
        fs::write(packs.join("dicts/base/rime_ice_zh.tsv"), "你好\tni hao\t1000\n").unwrap();
        fs::write(packs.join("dicts/base/en_wanxiang.tsv"), "hello\t1000\n").unwrap();
        fs::write(packs.join("mappings/emoji/emoji_zh.txt"), "赞\t👍\n").unwrap();
        fs::write(
            packs.join("shuangpin/xiaohe.json"),
            r#"{"name":"xiaohe","initials":{"n":"n"},"finals":{"i":["i"]},"zero_initial":{"aa":"a"}}"#,
        )
        .unwrap();
        fs::write(
            packs.join("mappings/numbers/default_qwerty_top.json"),
            r#"{"name":"default_qwerty_top","allow_literal_digits":true,"number_map":{"q":"1"}}"#,
        )
        .unwrap();
        fs::write(
            packs.join("mappings/symbols/default_symbols.json"),
            r#"{"name":"default_symbols","symbol_map":{"n":["，"]}}"#,
        )
        .unwrap();
        fs::write(
            packs.join("layouts/qwerty_staggered.json"),
            r#"{"name":"qwerty","unit_x":0.1,"unit_y":0.3,"keys":[{"key":"a","x":0.1,"y":0.5,"width":0.1,"height":0.3}]}"#,
        )
        .unwrap();

        // Pre-existing user config with custom decoder beam_size (should be preserved!)
        let mut initial_cfg = RuntimeConfig::empty();
        initial_cfg.engine.decoder.beam_size = 128;
        initial_cfg
            .save_to_file(&tmp.join("config/zime_config.json"))
            .unwrap();

        // Before applying: cached on disk, but NOT installed/configured yet
        let before = detect_modules(&tmp);
        let zh_before = before.iter().find(|s| s.id == ModuleId::ZhDict).unwrap();
        assert!(!zh_before.installed);
        assert!(zh_before.local_cached);

        let selected = [
            ModuleId::ZhDict,
            ModuleId::EnDict,
            ModuleId::Shuangpin,
            ModuleId::NumberMap,
            ModuleId::SymbolMap,
            ModuleId::Layout,
            ModuleId::Emoji,
        ];
        let mut logs = Vec::new();
        let report = download_and_apply_modules(&tmp, &selected, 50, 95, &mut |_p, line, _live| {
            if let Some(l) = line {
                logs.push(l.to_string());
            }
        });

        assert_eq!(report.succeeded.len(), selected.len());
        assert!(report.failed.is_empty());

        // Re-detect: the 7 selected modules must now report installed=true,
        // while WordLm and CharLm (not selected) must still report installed=false!
        let after = detect_modules(&tmp);
        for st in &after {
            let expected_installed = selected.contains(&st.id);
            assert_eq!(
                st.installed, expected_installed,
                "unexpected installed status for {:?}",
                st.id
            );
        }

        // Verify custom user setting was preserved
        let reloaded = RuntimeConfig::from_file(&tmp.join("config/zime_config.json")).unwrap().engine;
        assert_eq!(reloaded.decoder.beam_size, 128);
        assert_eq!(reloaded.shuangpin_scheme, "xiaohe");
        assert!(reloaded.emoji.enabled);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_candidate_urls_respects_mirror_presets() {
        let mut m = MirrorConfig::default();
        m.preset = "jsdelivr".to_string();
        let urls = candidate_urls(&m, "dicts/base/rime_ice_zh.tsv", false);
        assert_eq!(urls.len(), 2);
        assert!(urls[0].contains("cdn.jsdelivr.net"));
        assert!(urls[1].contains("raw.githubusercontent.com"));

        m.preset = "proxy".to_string();
        m.proxy_prefix = "https://gh-proxy.example/".to_string();
        let rel_urls = candidate_urls(&m, "ngram/zh_trigram.bin", true);
        assert_eq!(rel_urls.len(), 2);
        assert!(rel_urls[0].starts_with("https://gh-proxy.example/https://github.com/"));
        assert!(rel_urls[0].ends_with("/releases/latest/download/zh_trigram.bin"));
    }
}
