//! Ultra-minimal, native Direct2D floating Toolbox popup windows (`WS_EX_LAYERED` + rounded glass card).
//!
//! Features:
//! - Guaranteed keyboard focus via `AttachThreadInput` + `SetForegroundWindow` + `SetFocus`
//! - Calculator: live eval, full keyboard + numpad input, `Enter` commits result, `Ctrl+Enter`
//!   commits full expression (`1+1=2`), auto-clears after commit
//! - Clipboard: persisted across restarts, text & PNG image thumbnails, per-item pin & delete,
//!   one-click text commit (`SendInput`) or image paste (`CF_DIB` + `Ctrl+V`)
//! - Quick Phrases: inline add / edit / delete directly inside a native themed popup editor
//!   (uses real Win32 `EDIT` controls so Chinese IME works flawlessly!)
//! - Symbols: 9 rich categories including full Mandarin Pinyin tones, arrows, math, units, etc.
//! - Automatically hides on blur (`WA_INACTIVE`) or `Esc`

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_RECT_F,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1DeviceContext, D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1,
    D2D1_INTERPOLATION_MODE_LINEAR, D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_BOLD,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING,
    IDWriteFactory, IDWriteTextFormat,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreatePen, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint,
    FillRect, GetMonitorInfoW, InvalidateRect, MonitorFromPoint, RoundRect, SelectObject,
    SetBkColor, SetBkMode, SetTextColor, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET,
    DEFAULT_PITCH, DT_LEFT, DT_SINGLELINE, DT_VCENTER, FW_NORMAL, FW_SEMIBOLD, HBRUSH, HFONT,
    MONITORINFO, MONITOR_DEFAULTTONEAREST, OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, SetFocus, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN,
    VK_ESCAPE, VK_RETURN, VK_SHIFT, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CreateWindowExW, DefWindowProcW, GetClientRect, GetCursorPos,
    GetForegroundWindow, GetWindowLongPtrW, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, IsChild, IsIconic, IsWindow, LoadCursorW, RegisterClassExW,
    SendMessageW, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow,
    CS_HREDRAW, CS_VREDRAW, ES_AUTOHSCROLL, ES_AUTOVSCROLL, ES_MULTILINE, ES_NUMBER, ES_WANTRETURN,
    GWLP_USERDATA, IDC_ARROW, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_RESTORE,
    SW_SHOW, WM_ACTIVATE, WM_CAPTURECHANGED, WM_CHAR, WM_COMMAND, WM_CTLCOLOREDIT, WM_KEYDOWN,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_SETFONT, WNDCLASSEXW,
    WS_CHILD, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_TABSTOP, WS_VISIBLE,
    WS_VSCROLL,
};
use zime_runtime::toolbox::{
    builtin_symbol_categories, ClipboardKind, ClipboardSettings, ClipboardSortMode, SymbolCategory,
    ToolboxTab,
};
use zime_runtime::{SharedRuntime, ToolboxSnapshot};

use crate::candidate_ui::system_is_dark_mode;
use crate::d2d_render::D2dRenderer;

const SHADOW_PAD: f32 = 12.0;
const WM_MOUSELEAVE_MSG: u32 = 0x02A3;
const WA_INACTIVE: usize = 0;
const THUMB_W: u32 = 44;
const THUMB_H: u32 = 34;
const HDR_H: f32 = 38.0;
const PHRASE_ROW_H: f32 = 52.0;
const PHRASE_ROW_GAP: f32 = 6.0;
const PHRASE_FOOTER_H: f32 = 24.0;

#[derive(Debug, Clone)]
enum TbHitKind {
    Close,
    TogglePin,
    CalcKey(&'static str),
    CalcCopy,
    CalcCommit,
    ClipCommitText(u64, String),
    ClipCommitImage(u64, PathBuf),
    ClipPreviewImage(u64),
    ClipToggleSettings,
    ClipSortMode(ClipboardSortMode),
    ClipPin(u64),
    ClipDelete(u64),
    ClipClear,
    PhraseAdd,
    PhraseEdit(u64),
    PhraseDelete(u64),
    PhraseSave,
    PhraseCancel,
    PhraseCommit(String),
    SymbolCat(usize),
    SymbolCommit(String),
}

#[derive(Debug, Clone)]
struct TbHit {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    kind: TbHitKind,
}

impl TbHit {
    fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }
}

struct Palette {
    bg: D2D1_COLOR_F,
    card: D2D1_COLOR_F,
    subtle: D2D1_COLOR_F,
    hover: D2D1_COLOR_F,
    border: D2D1_COLOR_F,
    text: D2D1_COLOR_F,
    muted: D2D1_COLOR_F,
    accent: D2D1_COLOR_F,
    accent_soft: D2D1_COLOR_F,
    amber: D2D1_COLOR_F,
    amber_soft: D2D1_COLOR_F,
    danger: D2D1_COLOR_F,
    danger_soft: D2D1_COLOR_F,
    shadow: D2D1_COLOR_F,
    white: D2D1_COLOR_F,
}

fn c(r: u8, g: u8, b: u8, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: r as f32 / 255.0,
        g: g as f32 / 255.0,
        b: b as f32 / 255.0,
        a,
    }
}

impl Palette {
    fn for_theme(dark: bool) -> Self {
        if dark {
            Self {
                bg: c(20, 26, 39, 0.98),
                card: c(29, 38, 56, 1.0),
                subtle: c(34, 44, 65, 1.0),
                hover: c(46, 59, 86, 1.0),
                border: c(255, 255, 255, 0.11),
                text: c(241, 245, 249, 1.0),
                muted: c(148, 163, 184, 1.0),
                accent: c(91, 130, 255, 1.0),
                accent_soft: c(91, 130, 255, 0.20),
                amber: c(251, 191, 36, 1.0),
                amber_soft: c(245, 158, 11, 0.18),
                danger: c(248, 113, 113, 1.0),
                danger_soft: c(239, 68, 68, 0.18),
                shadow: c(0, 0, 0, 0.36),
                white: c(255, 255, 255, 1.0),
            }
        } else {
            Self {
                bg: c(255, 255, 255, 0.98),
                card: c(248, 250, 253, 1.0),
                subtle: c(241, 245, 249, 1.0),
                hover: c(228, 236, 250, 1.0),
                border: c(15, 23, 42, 0.10),
                text: c(15, 23, 42, 1.0),
                muted: c(100, 116, 139, 1.0),
                accent: c(59, 102, 245, 1.0),
                accent_soft: c(59, 102, 245, 0.12),
                amber: c(217, 119, 6, 1.0),
                amber_soft: c(245, 158, 11, 0.14),
                danger: c(239, 68, 68, 1.0),
                danger_soft: c(239, 68, 68, 0.12),
                shadow: c(15, 23, 42, 0.18),
                white: c(255, 255, 255, 1.0),
            }
        }
    }
}

fn tab_size(tab: ToolboxTab) -> (f32, f32) {
    match tab {
        ToolboxTab::Calc => (272.0, 368.0),
        ToolboxTab::Clipboard => (326.0, 368.0),
        ToolboxTab::Phrases => (326.0, 364.0),
        ToolboxTab::Symbols => (340.0, 324.0),
    }
}

struct CachedThumb {
    w: u32,
    h: u32,
    bgra: Vec<u8>,
}

struct ToolboxInner {
    runtime: SharedRuntime,
    settings_port: Arc<AtomicU16>,
    data_dir_provider: Arc<dyn Fn() -> PathBuf + Send + Sync>,
    renderer: D2dRenderer,
    visible: bool,
    tab: ToolboxTab,
    target_hwnd: usize,
    anchor_x: i32,
    anchor_y: i32,
    dpi_scale: f32,
    calc_expr: String,
    calc_result: String,
    calc_is_err: bool,
    clip_settings_open: bool,
    clip_search_query: String,
    clip_clear_confirm_until: Option<Instant>,
    main_hwnd: HWND,
    clip_overlay_hwnd: HWND,
    clip_search_edit_hwnd: HWND,
    clip_max_edit_hwnd: HWND,
    sym_cat_idx: usize,
    sym_cats: Vec<SymbolCategory>,
    scroll_y: f32,
    max_scroll: f32,
    hover_idx: Option<usize>,
    hits: Vec<TbHit>,
    snapshot: ToolboxSnapshot,
    thumbs: HashMap<String, CachedThumb>,
    phrase_editing: bool,
    phrase_edit_id: Option<u64>,
    phrase_sel_idx: usize,
    editor_overlay_hwnd: HWND,
    title_edit_hwnd: HWND,
    trigger_edit_hwnd: HWND,
    content_edit_hwnd: HWND,
    edit_bg_brush: HBRUSH,
    edit_font: HFONT,
    label_font: HFONT,
    win_x: i32,
    win_y: i32,
    user_moved: bool,
    pinned: bool,
    dragging: bool,
    drag_offset_x: i32,
    drag_offset_y: i32,
    opened_at: Instant,
    suppress_next_char: bool,
}

pub struct ToolboxWindow {
    hwnd: HWND,
    inner: Box<Mutex<ToolboxInner>>,
}

impl ToolboxWindow {
    pub fn new(
        runtime: SharedRuntime,
        settings_port: Arc<AtomicU16>,
        data_dir_provider: Arc<dyn Fn() -> PathBuf + Send + Sync>,
    ) -> Result<Box<Self>, String> {
        unsafe {
            let hinst = GetModuleHandleW(None).map_err(|e| e.to_string())?;
            let class_name = w!("ZimeMiniToolboxWindowClass");
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(toolbox_wnd_proc),
                hInstance: hinst.into(),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: class_name,
                ..Default::default()
            };
            RegisterClassExW(&wc);

            let renderer = D2dRenderer::new()?;
            let snapshot = runtime
                .lock()
                .map(|r| r.toolbox_snapshot())
                .unwrap_or_else(|_| ToolboxSnapshot {
                    calc_history: Vec::new(),
                    clipboard: Vec::new(),
                    clipboard_settings: ClipboardSettings::default(),
                    phrases: Vec::new(),
                    symbol_categories: builtin_symbol_categories(),
                });

            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                class_name,
                w!("ZIME 小工具"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(hinst.into()),
                None,
            )
            .map_err(|e| e.to_string())?;

            let inner = Box::new(Mutex::new(ToolboxInner {
                runtime,
                settings_port,
                data_dir_provider,
                renderer,
                visible: false,
                tab: ToolboxTab::Calc,
                target_hwnd: 0,
                anchor_x: 0,
                anchor_y: 0,
                dpi_scale: 1.0,
                calc_expr: String::new(),
                calc_result: "0".to_string(),
                calc_is_err: false,
                clip_settings_open: false,
                clip_search_query: String::new(),
                clip_clear_confirm_until: None,
                main_hwnd: hwnd,
                clip_overlay_hwnd: HWND::default(),
                clip_search_edit_hwnd: HWND::default(),
                clip_max_edit_hwnd: HWND::default(),
                sym_cat_idx: 0,
                sym_cats: builtin_symbol_categories(),
                scroll_y: 0.0,
                max_scroll: 0.0,
                hover_idx: None,
                hits: Vec::new(),
                snapshot,
                thumbs: HashMap::new(),
                phrase_editing: false,
                phrase_edit_id: None,
                phrase_sel_idx: 0,
                editor_overlay_hwnd: HWND::default(),
                title_edit_hwnd: HWND::default(),
                trigger_edit_hwnd: HWND::default(),
                content_edit_hwnd: HWND::default(),
                edit_bg_brush: HBRUSH::default(),
                edit_font: HFONT::default(),
                label_font: HFONT::default(),
                win_x: 0,
                win_y: 0,
                user_moved: false,
                pinned: false,
                dragging: false,
                drag_offset_x: 0,
                drag_offset_y: 0,
                opened_at: Instant::now(),
                suppress_next_char: false,
            }));

            let ptr = &*inner as *const Mutex<ToolboxInner> as isize;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr);

            Ok(Box::new(Self { hwnd, inner }))
        }
    }

    pub fn open(&self, tab: ToolboxTab, caret: [i32; 4], pinned: bool) {
        let fg = capture_external_foreground(self.hwnd);
        let mut cursor = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut cursor);
        }
        let (ax, ay) = if caret[0] != 0 || caret[1] != 0 {
            (caret[0], caret[1] + caret[3].max(18) + 8)
        } else {
            (cursor.x, cursor.y + 12)
        };

        hide_phrase_editors(&self.inner);
        hide_clip_overlay(&self.inner);
        let max_items_str = {
            let Ok(mut g) = self.inner.lock() else {
                return;
            };
            g.tab = tab;
            if fg != 0 {
                g.target_hwnd = fg;
            }
            g.anchor_x = ax;
            g.anchor_y = ay;
            g.user_moved = false;
            g.pinned = pinned;
            g.scroll_y = 0.0;
            g.hover_idx = None;
            g.clip_clear_confirm_until = None;
            g.clip_search_query.clear();
            g.phrase_editing = false;
            g.phrase_edit_id = None;
            g.phrase_sel_idx = 0;
            g.visible = true;
            g.opened_at = Instant::now();
            g.suppress_next_char = false;
            let rt_arc = g.runtime.clone();
            if let Ok(rt) = rt_arc.lock() {
                g.snapshot = rt.toolbox_snapshot();
            };
            g.snapshot.clipboard_settings.max_items.to_string()
        };
        render_toolbox_window(self.hwnd, &self.inner);
        if tab == ToolboxTab::Clipboard {
            ensure_clip_overlay(self.hwnd, &self.inner);
            let (s_hw, m_hw) = self
                .inner
                .lock()
                .map(|g| (g.clip_search_edit_hwnd, g.clip_max_edit_hwnd))
                .unwrap_or_default();
            set_edit_string(s_hw, "");
            set_edit_string(m_hw, &max_items_str);
        }
        force_foreground_focus(self.hwnd);
    }

    #[allow(dead_code)]
    pub fn hide(&self) {
        hide_phrase_editors(&self.inner);
        hide_clip_overlay(&self.inner);
        if let Ok(mut g) = self.inner.lock() {
            g.visible = false;
            g.phrase_editing = false;
            g.clip_clear_confirm_until = None;
        }
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }
}

/// Reliably acquire foreground & keyboard focus even when invoked from a background host process
/// or low-level keyboard hook (solves Windows foreground lock preventing calculator digit typing).
fn force_foreground_focus(hwnd: HWND) {
    unsafe {
        let fg = GetForegroundWindow();
        let cur_tid = GetCurrentThreadId();
        let fg_tid = if !fg.0.is_null() {
            GetWindowThreadProcessId(fg, None)
        } else {
            0
        };
        let attached = fg_tid != 0 && fg_tid != cur_tid
            && AttachThreadInput(cur_tid, fg_tid, true).as_bool();
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
        if attached {
            let _ = AttachThreadInput(cur_tid, fg_tid, false);
        }
    }
}

fn capture_external_foreground(self_hwnd: HWND) -> usize {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() || fg == self_hwnd {
            return 0;
        }
        let mut buf = [0u16; 256];
        let len = GetWindowTextW(fg, &mut buf);
        if len > 0 {
            let title = String::from_utf16_lossy(&buf[..len as usize]);
            if title.contains("ZIME 小工具") {
                return 0;
            }
        }
        fg.0 as usize
    }
}

fn fuzzy_match_clip(haystack: &str, query: &str) -> bool {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return true;
    }
    let h = haystack.to_lowercase();
    if h.contains(&q) {
        return true;
    }
    let terms: Vec<&str> = q.split_whitespace().collect();
    if terms.len() > 1 && terms.iter().all(|t| h.contains(t)) {
        return true;
    }
    let mut qi = q.chars().peekable();
    for ch in h.chars() {
        if qi.peek() == Some(&ch) {
            qi.next();
            if qi.peek().is_none() {
                return true;
            }
        }
    }
    qi.peek().is_none()
}

fn is_owned_toolbox_hwnd(
    main_hwnd: HWND,
    editor_overlay: HWND,
    clip_overlay: HWND,
    other: HWND,
) -> bool {
    if other.0.is_null() {
        return false;
    }
    if other == main_hwnd || other == editor_overlay || other == clip_overlay {
        return true;
    }
    if !editor_overlay.0.is_null() && unsafe { IsChild(editor_overlay, other).as_bool() } {
        return true;
    }
    if !clip_overlay.0.is_null() && unsafe { IsChild(clip_overlay, other).as_bool() } {
        return true;
    }
    false
}

const EM_SETCUEBANNER: u32 = 0x1501;
const EN_CHANGE: u16 = 0x0300;
const CLIP_SEARCH_BAR_H: f32 = 34.0;
const CLIP_MAX_ROW_H: f32 = 30.0;

fn set_edit_cue(hwnd: HWND, cue: &str) {
    if hwnd.0.is_null() {
        return;
    }
    let wide: Vec<u16> = cue.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let _ = SendMessageW(
            hwnd,
            EM_SETCUEBANNER,
            Some(WPARAM(1)),
            Some(LPARAM(wide.as_ptr() as isize)),
        );
    }
}

fn ensure_clip_overlay(hwnd: HWND, inner_mutex: &Mutex<ToolboxInner>) {
    let dark = system_is_dark_mode();
    let card_rgb = if dark { 0x0038_261Du32 } else { 0x00FD_FAF8u32 };

    let (scale, win_x, win_y, settings_open, mut overlay, mut search_ed, mut max_ed, edit_font) = {
        let Ok(mut g) = inner_mutex.lock() else {
            return;
        };
        let scale = g.dpi_scale;
        if g.edit_bg_brush.0.is_null() {
            g.edit_bg_brush =
                unsafe { CreateSolidBrush(windows::Win32::Foundation::COLORREF(card_rgb)) };
        }
        if g.edit_font.0.is_null() {
            g.edit_font = unsafe {
                CreateFontW(
                    -((12.5 * scale).round() as i32),
                    0,
                    0,
                    0,
                    FW_NORMAL.0 as i32,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    CLEARTYPE_QUALITY,
                    DEFAULT_PITCH.0 as u32,
                    w!("Microsoft YaHei UI"),
                )
            };
        }
        if g.label_font.0.is_null() {
            g.label_font = unsafe {
                CreateFontW(
                    -((11.0 * scale).round() as i32),
                    0,
                    0,
                    0,
                    FW_SEMIBOLD.0 as i32,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    CLEARTYPE_QUALITY,
                    DEFAULT_PITCH.0 as u32,
                    w!("Microsoft YaHei UI"),
                )
            };
        }
        (
            scale,
            g.win_x,
            g.win_y,
            g.clip_settings_open,
            g.clip_overlay_hwnd,
            g.clip_search_edit_hwnd,
            g.clip_max_edit_hwnd,
            g.edit_font,
        )
    };

    if overlay.0.is_null() {
        unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let cls = w!("ZimeClipOverlayClass");
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(clip_overlay_wnd_proc),
                hInstance: hinst.into(),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: cls,
                ..Default::default()
            };
            RegisterClassExW(&wc);
            let created_ov = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                cls,
                w!(""),
                WS_POPUP,
                0,
                0,
                10,
                10,
                Some(hwnd),
                None,
                Some(hinst.into()),
                None,
            )
            .unwrap_or_default();
            if !created_ov.0.is_null() {
                SetWindowLongPtrW(
                    created_ov,
                    GWLP_USERDATA,
                    inner_mutex as *const Mutex<ToolboxInner> as isize,
                );
                let created_search = CreateWindowExW(
                    Default::default(),
                    w!("EDIT"),
                    w!(""),
                    WS_CHILD
                        | WS_VISIBLE
                        | WS_TABSTOP
                        | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(
                            ES_AUTOHSCROLL as u32,
                        ),
                    0,
                    0,
                    10,
                    10,
                    Some(created_ov),
                    None,
                    Some(hinst.into()),
                    None,
                )
                .unwrap_or_default();
                let created_max = CreateWindowExW(
                    Default::default(),
                    w!("EDIT"),
                    w!(""),
                    WS_CHILD
                        | WS_TABSTOP
                        | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(
                            (ES_AUTOHSCROLL | ES_NUMBER) as u32,
                        ),
                    0,
                    0,
                    10,
                    10,
                    Some(created_ov),
                    None,
                    Some(hinst.into()),
                    None,
                )
                .unwrap_or_default();

                overlay = created_ov;
                search_ed = created_search;
                max_ed = created_max;
                if let Ok(mut g) = inner_mutex.lock() {
                    g.clip_overlay_hwnd = overlay;
                    g.clip_search_edit_hwnd = search_ed;
                    g.clip_max_edit_hwnd = max_ed;
                }
            }
        }
    }
    if overlay.0.is_null() {
        return;
    }

    let (body_w, _) = tab_size(ToolboxTab::Clipboard);
    let ov_x = win_x + ((SHADOW_PAD + 10.0) * scale).round() as i32;
    let ov_y = win_y + ((SHADOW_PAD + HDR_H) * scale).round() as i32;
    let ov_w = ((body_w - 20.0) * scale).round() as i32;
    let ov_h_logical = if settings_open {
        CLIP_SEARCH_BAR_H + CLIP_MAX_ROW_H
    } else {
        CLIP_SEARCH_BAR_H - 4.0
    };
    let ov_h = (ov_h_logical * scale).round() as i32;

    let s_pad = (9.0 * scale).round() as i32;
    let s_y = (6.0 * scale).round() as i32;
    let s_h = (18.0 * scale).round() as i32;
    let s_w = (ov_w - s_pad * 2).max(40);

    let m_x = (92.0 * scale).round() as i32;
    let m_y = ((CLIP_SEARCH_BAR_H + 5.0) * scale).round() as i32;
    let m_w = (54.0 * scale).round() as i32;
    let m_h = (19.0 * scale).round() as i32;

    unsafe {
        let _ = SendMessageW(search_ed, WM_SETFONT, Some(WPARAM(edit_font.0 as usize)), Some(LPARAM(1)));
        let _ = SendMessageW(max_ed, WM_SETFONT, Some(WPARAM(edit_font.0 as usize)), Some(LPARAM(1)));
        set_edit_cue(search_ed, "模糊搜索剪切板…");
        let _ = SetWindowPos(
            overlay,
            Some(windows::Win32::UI::WindowsAndMessaging::HWND_TOPMOST),
            ov_x,
            ov_y,
            ov_w,
            ov_h,
            SWP_NOACTIVATE,
        );
        let _ = SetWindowPos(search_ed, None, s_pad, s_y, s_w, s_h, SWP_NOZORDER | SWP_NOACTIVATE);
        let _ = SetWindowPos(max_ed, None, m_x, m_y, m_w, m_h, SWP_NOZORDER | SWP_NOACTIVATE);
        let _ = ShowWindow(overlay, SW_SHOW);
        let _ = ShowWindow(search_ed, SW_SHOW);
        let _ = ShowWindow(max_ed, if settings_open { SW_SHOW } else { SW_HIDE });
        let _ = InvalidateRect(Some(overlay), None, true);
    }
}

fn hide_clip_overlay(inner_mutex: &Mutex<ToolboxInner>) {
    let (overlay, search_ed, max_ed) = match inner_mutex.lock() {
        Ok(g) => (g.clip_overlay_hwnd, g.clip_search_edit_hwnd, g.clip_max_edit_hwnd),
        Err(_) => return,
    };
    unsafe {
        if !overlay.0.is_null() {
            let _ = ShowWindow(overlay, SW_HIDE);
        }
        if !search_ed.0.is_null() {
            let _ = ShowWindow(search_ed, SW_HIDE);
        }
        if !max_ed.0.is_null() {
            let _ = ShowWindow(max_ed, SW_HIDE);
        }
    }
}

unsafe extern "system" fn clip_overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Mutex<ToolboxInner>;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let mutex = &*ptr;

    match msg {
        WM_CTLCOLOREDIT => {
            let dark = system_is_dark_mode();
            let hdc = windows::Win32::Graphics::Gdi::HDC(wparam.0 as *mut core::ffi::c_void);
            SetTextColor(
                hdc,
                windows::Win32::Foundation::COLORREF(if dark { 0x00F9_F5F1 } else { 0x002A_170F }),
            );
            SetBkColor(
                hdc,
                windows::Win32::Foundation::COLORREF(if dark { 0x0038_261D } else { 0x00FD_FAF8 }),
            );
            if let Ok(g) = mutex.lock() {
                if !g.edit_bg_brush.0.is_null() {
                    return LRESULT(g.edit_bg_brush.0 as isize);
                }
            }
            return LRESULT(0);
        }
        WM_COMMAND => {
            let notif = ((wparam.0 >> 16) & 0xFFFF) as u16;
            if notif == EN_CHANGE {
                let ctrl = HWND(lparam.0 as *mut core::ffi::c_void);
                let (main_hwnd, search_ed, max_ed) = mutex
                    .lock()
                    .map(|g| (g.main_hwnd, g.clip_search_edit_hwnd, g.clip_max_edit_hwnd))
                    .unwrap_or_default();
                if ctrl == search_ed && !search_ed.0.is_null() {
                    let q = get_edit_string(search_ed);
                    if let Ok(mut g) = mutex.lock() {
                        g.clip_search_query = q;
                        g.scroll_y = 0.0;
                    }
                    if !main_hwnd.0.is_null() {
                        render_toolbox_window(main_hwnd, mutex);
                    }
                } else if ctrl == max_ed && !max_ed.0.is_null() {
                    let raw = get_edit_string(max_ed);
                    if let Ok(n) = raw.trim().parse::<usize>() {
                        if n >= 5 {
                            let clamped = n.min(500);
                            if let Ok(mut g) = mutex.lock() {
                                let rt_arc = g.runtime.clone();
                                if let Ok(mut rt) = rt_arc.lock() {
                                    let mut s = rt.toolbox_clipboard_settings();
                                    s.max_items = clamped;
                                    rt.toolbox_set_clipboard_settings(s);
                                    g.snapshot = rt.toolbox_snapshot();
                                };
                            }
                            if !main_hwnd.0.is_null() {
                                render_toolbox_window(main_hwnd, mutex);
                            }
                        }
                    }
                }
            }
            return LRESULT(0);
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc = windows::Win32::Foundation::RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let dark = system_is_dark_mode();
            let (scale, settings_open, lbl_font) = mutex
                .lock()
                .map(|g| (g.dpi_scale, g.clip_settings_open, g.label_font))
                .unwrap_or((1.0, false, HFONT::default()));

            let bg_col = if dark { 0x0027_1A14u32 } else { 0x00FF_FFFFu32 };
            let card_col = if dark { 0x0038_261Du32 } else { 0x00FD_FAF8u32 };
            let border_col = if dark { 0x0056_4334u32 } else { 0x00E4_DCE2u32 };
            let muted_col = if dark { 0x00B8_A394u32 } else { 0x008B_7464u32 };

            let bg_brush = CreateSolidBrush(windows::Win32::Foundation::COLORREF(bg_col));
            FillRect(hdc, &rc, bg_brush);
            let _ = DeleteObject(bg_brush.into());

            let card_brush = CreateSolidBrush(windows::Win32::Foundation::COLORREF(card_col));
            let pen = CreatePen(PS_SOLID, 1, windows::Win32::Foundation::COLORREF(border_col));
            let old_brush = SelectObject(hdc, card_brush.into());
            let old_pen = SelectObject(hdc, pen.into());
            let rad = (8.0 * scale).round() as i32;

            // Search box rounded frame
            let _ = RoundRect(hdc, 0, 0, rc.right, (28.0 * scale).round() as i32, rad, rad);

            if settings_open {
                let y0 = ((CLIP_SEARCH_BAR_H + 2.0) * scale).round() as i32;
                let y1 = ((CLIP_SEARCH_BAR_H + 27.0) * scale).round() as i32;
                let _ = RoundRect(
                    hdc,
                    (86.0 * scale).round() as i32,
                    y0,
                    (152.0 * scale).round() as i32,
                    y1,
                    rad,
                    rad,
                );
            }

            SelectObject(hdc, old_pen);
            SelectObject(hdc, old_brush);
            let _ = DeleteObject(pen.into());
            let _ = DeleteObject(card_brush.into());

            if settings_open {
                SetBkMode(hdc, TRANSPARENT);
                SetTextColor(hdc, windows::Win32::Foundation::COLORREF(muted_col));
                let old_font = if !lbl_font.0.is_null() {
                    Some(SelectObject(hdc, lbl_font.into()))
                } else {
                    None
                };
                let y0 = ((CLIP_SEARCH_BAR_H + 2.0) * scale).round() as i32;
                let y1 = ((CLIP_SEARCH_BAR_H + 27.0) * scale).round() as i32;
                let mut r_lbl = windows::Win32::Foundation::RECT {
                    left: (4.0 * scale).round() as i32,
                    top: y0,
                    right: (82.0 * scale).round() as i32,
                    bottom: y1,
                };
                let mut t_lbl: Vec<u16> = "最多保存(5-500):".encode_utf16().collect();
                DrawTextW(hdc, &mut t_lbl, &mut r_lbl, DT_LEFT | DT_VCENTER | DT_SINGLELINE);

                let mut r_unit = windows::Win32::Foundation::RECT {
                    left: (158.0 * scale).round() as i32,
                    top: y0,
                    right: rc.right,
                    bottom: y1,
                };
                let mut t_unit: Vec<u16> = "条（可直接输入）".encode_utf16().collect();
                DrawTextW(hdc, &mut t_unit, &mut r_unit, DT_LEFT | DT_VCENTER | DT_SINGLELINE);

                if let Some(of) = old_font {
                    SelectObject(hdc, of);
                }
            }

            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        WM_ACTIVATE => {
            if (wparam.0 & 0xFFFF) == WA_INACTIVE {
                let other = HWND(lparam.0 as *mut core::ffi::c_void);
                let (main_hwnd, ed_ov) = mutex
                    .lock()
                    .map(|g| (g.main_hwnd, g.editor_overlay_hwnd))
                    .unwrap_or_default();
                let stay_open = is_owned_toolbox_hwnd(main_hwnd, ed_ov, hwnd, other);
                if !stay_open {
                    let should_hide = mutex
                        .lock()
                        .map(|g| g.visible && !g.pinned && g.opened_at.elapsed() >= Duration::from_millis(200))
                        .unwrap_or(false);
                    if should_hide {
                        hide_phrase_editors(mutex);
                        hide_clip_overlay(mutex);
                        if let Ok(mut g) = mutex.lock() {
                            g.visible = false;
                            g.phrase_editing = false;
                            g.clip_clear_confirm_until = None;
                        }
                        if !main_hwnd.0.is_null() {
                            let _ = ShowWindow(main_hwnd, SW_HIDE);
                        }
                    }
                }
            }
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// Non-layered popup overlay owning the Win32 `EDIT` controls for adding/editing Quick Phrases.
/// Child `EDIT` controls on a `WS_EX_LAYERED` (`UpdateLayeredWindow`) parent are invisible on
/// Windows, so hosting them in a lightweight owned non-layered `WS_POPUP` makes text, caret,
/// selection, scrolling, and Chinese IME composition render crisply.
///
/// IMPORTANT: Never hold `inner_mutex` across Win32 calls that dispatch synchronous window
/// messages (`CreateWindowExW`, `SendMessageW`, `SetWindowPos`, `ShowWindow`, `SetFocus`,
/// `InvalidateRect`), otherwise `WM_ACTIVATE` / `WM_PAINT` / `WM_CTLCOLOREDIT` will self-deadlock!
fn ensure_phrase_editors(hwnd: HWND, inner_mutex: &Mutex<ToolboxInner>) {
    let dark = system_is_dark_mode();
    let card_rgb = if dark { 0x0038_261Du32 } else { 0x00FD_FAF8u32 };

    // Step 1: Snapshot geometry & existing HWNDs and update GDI brush/fonts under a brief lock.
    let (scale, win_x, win_y, mut overlay, mut title_ed, mut trigger_ed, mut content_ed, edit_font) = {
        let Ok(mut g) = inner_mutex.lock() else {
            return;
        };
        let scale = g.dpi_scale;

        if !g.edit_bg_brush.0.is_null() {
            unsafe {
                let _ = DeleteObject(g.edit_bg_brush.into());
            }
        }
        g.edit_bg_brush =
            unsafe { CreateSolidBrush(windows::Win32::Foundation::COLORREF(card_rgb)) };

        if !g.edit_font.0.is_null() {
            unsafe {
                let _ = DeleteObject(g.edit_font.into());
            }
        }
        if !g.label_font.0.is_null() {
            unsafe {
                let _ = DeleteObject(g.label_font.into());
            }
        }
        unsafe {
            g.edit_font = CreateFontW(
                -((13.0 * scale).round() as i32),
                0,
                0,
                0,
                FW_NORMAL.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                DEFAULT_PITCH.0 as u32,
                w!("Microsoft YaHei UI"),
            );
            g.label_font = CreateFontW(
                -((11.5 * scale).round() as i32),
                0,
                0,
                0,
                FW_SEMIBOLD.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                DEFAULT_PITCH.0 as u32,
                w!("Microsoft YaHei UI"),
            );
        }
        (
            scale,
            g.win_x,
            g.win_y,
            g.editor_overlay_hwnd,
            g.title_edit_hwnd,
            g.trigger_edit_hwnd,
            g.content_edit_hwnd,
            g.edit_font,
        )
    };

    // Step 2: Create overlay + child EDITs WITHOUT holding `inner_mutex`.
    if overlay.0.is_null() {
        unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let cls = w!("ZimePhraseEditorOverlayClass");
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(editor_overlay_wnd_proc),
                hInstance: hinst.into(),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: cls,
                ..Default::default()
            };
            RegisterClassExW(&wc);
            let created_overlay = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                cls,
                w!(""),
                WS_POPUP,
                0,
                0,
                10,
                10,
                Some(hwnd),
                None,
                Some(hinst.into()),
                None,
            )
            .unwrap_or_default();
            if !created_overlay.0.is_null() {
                SetWindowLongPtrW(
                    created_overlay,
                    GWLP_USERDATA,
                    inner_mutex as *const Mutex<ToolboxInner> as isize,
                );
                let created_title = CreateWindowExW(
                    Default::default(),
                    w!("EDIT"),
                    w!(""),
                    WS_CHILD
                        | WS_VISIBLE
                        | WS_TABSTOP
                        | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                    0,
                    0,
                    10,
                    10,
                    Some(created_overlay),
                    None,
                    Some(hinst.into()),
                    None,
                )
                .unwrap_or_default();
                let created_trigger = CreateWindowExW(
                    Default::default(),
                    w!("EDIT"),
                    w!(""),
                    WS_CHILD
                        | WS_VISIBLE
                        | WS_TABSTOP
                        | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                    0,
                    0,
                    10,
                    10,
                    Some(created_overlay),
                    None,
                    Some(hinst.into()),
                    None,
                )
                .unwrap_or_default();
                let created_content = CreateWindowExW(
                    Default::default(),
                    w!("EDIT"),
                    w!(""),
                    WS_CHILD
                        | WS_VISIBLE
                        | WS_TABSTOP
                        | WS_VSCROLL
                        | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(
                            (ES_MULTILINE | ES_WANTRETURN | ES_AUTOVSCROLL) as u32,
                        ),
                    0,
                    0,
                    10,
                    10,
                    Some(created_overlay),
                    None,
                    Some(hinst.into()),
                    None,
                )
                .unwrap_or_default();

                overlay = created_overlay;
                title_ed = created_title;
                trigger_ed = created_trigger;
                content_ed = created_content;
                if let Ok(mut g) = inner_mutex.lock() {
                    g.editor_overlay_hwnd = overlay;
                    g.title_edit_hwnd = title_ed;
                    g.trigger_edit_hwnd = trigger_ed;
                    g.content_edit_hwnd = content_ed;
                }
            }
        }
    }

    if overlay.0.is_null() {
        return;
    }

    // Step 3: Position, style, show, and focus WITHOUT holding `inner_mutex`.
    let ox = SHADOW_PAD;
    let oy = SHADOW_PAD;
    let (body_w, body_h) = tab_size(ToolboxTab::Phrases);
    let ov_x = win_x + ((ox + 12.0) * scale).round() as i32;
    let ov_y = win_y + ((oy + 42.0) * scale).round() as i32;
    let ov_w = ((body_w - 24.0) * scale).round() as i32;
    let ov_h = ((body_h - 98.0) * scale).round() as i32; // stops cleanly above footer buttons

    let pad = (10.0 * scale).round() as i32;
    let ed_w = (ov_w - pad * 2).max(20);
    let t_y = (26.0 * scale).round() as i32;
    let t_h = (20.0 * scale).round() as i32;
    let tr_y = (80.0 * scale).round() as i32;
    let tr_h = (20.0 * scale).round() as i32;
    let c_y = (134.0 * scale).round() as i32;
    let c_h = (ov_h - c_y - (12.0 * scale).round() as i32).max(40);

    unsafe {
        let _ = SendMessageW(
            title_ed,
            WM_SETFONT,
            Some(WPARAM(edit_font.0 as usize)),
            Some(LPARAM(1)),
        );
        let _ = SendMessageW(
            trigger_ed,
            WM_SETFONT,
            Some(WPARAM(edit_font.0 as usize)),
            Some(LPARAM(1)),
        );
        let _ = SendMessageW(
            content_ed,
            WM_SETFONT,
            Some(WPARAM(edit_font.0 as usize)),
            Some(LPARAM(1)),
        );
        let _ = SetWindowPos(
            overlay,
            Some(windows::Win32::UI::WindowsAndMessaging::HWND_TOPMOST),
            ov_x,
            ov_y,
            ov_w,
            ov_h,
            SWP_NOACTIVATE,
        );
        let _ = SetWindowPos(title_ed, None, pad, t_y, ed_w, t_h, SWP_NOZORDER | SWP_NOACTIVATE);
        let _ = SetWindowPos(trigger_ed, None, pad, tr_y, ed_w, tr_h, SWP_NOZORDER | SWP_NOACTIVATE);
        let _ = SetWindowPos(content_ed, None, pad, c_y, ed_w, c_h, SWP_NOZORDER | SWP_NOACTIVATE);
        let _ = ShowWindow(overlay, SW_SHOW);
        let _ = ShowWindow(title_ed, SW_SHOW);
        let _ = ShowWindow(trigger_ed, SW_SHOW);
        let _ = ShowWindow(content_ed, SW_SHOW);
        let _ = InvalidateRect(Some(overlay), None, true);
        let _ = SetFocus(Some(content_ed));
    }
}

fn hide_phrase_editors(inner_mutex: &Mutex<ToolboxInner>) {
    let (overlay, title_ed, trigger_ed, content_ed) = match inner_mutex.lock() {
        Ok(g) => (
            g.editor_overlay_hwnd,
            g.title_edit_hwnd,
            g.trigger_edit_hwnd,
            g.content_edit_hwnd,
        ),
        Err(_) => return,
    };
    unsafe {
        if !overlay.0.is_null() {
            let _ = ShowWindow(overlay, SW_HIDE);
        }
        if !title_ed.0.is_null() {
            let _ = ShowWindow(title_ed, SW_HIDE);
        }
        if !trigger_ed.0.is_null() {
            let _ = ShowWindow(trigger_ed, SW_HIDE);
        }
        if !content_ed.0.is_null() {
            let _ = ShowWindow(content_ed, SW_HIDE);
        }
    }
}

unsafe extern "system" fn editor_overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Mutex<ToolboxInner>;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let mutex = &*ptr;

    match msg {
        WM_CTLCOLOREDIT => {
            let dark = system_is_dark_mode();
            let hdc = windows::Win32::Graphics::Gdi::HDC(wparam.0 as *mut core::ffi::c_void);
            SetTextColor(
                hdc,
                windows::Win32::Foundation::COLORREF(if dark { 0x00F9_F5F1 } else { 0x002A_170F }),
            );
            SetBkColor(
                hdc,
                windows::Win32::Foundation::COLORREF(if dark { 0x0038_261D } else { 0x00FD_FAF8 }),
            );
            if let Ok(g) = mutex.lock() {
                if !g.edit_bg_brush.0.is_null() {
                    return LRESULT(g.edit_bg_brush.0 as isize);
                }
            }
            return LRESULT(0);
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc = windows::Win32::Foundation::RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let dark = system_is_dark_mode();
            let scale = mutex.lock().map(|g| g.dpi_scale).unwrap_or(1.0);
            let lbl_font = mutex.lock().map(|g| g.label_font).unwrap_or_default();

            // Match Palette::bg and Palette::card / border in BGR COLORREF.
            let bg_col = if dark { 0x0027_1A14u32 } else { 0x00FF_FFFFu32 };
            let card_col = if dark { 0x0038_261Du32 } else { 0x00FD_FAF8u32 };
            let border_col = if dark { 0x0056_4334u32 } else { 0x00E4_DCE2u32 };
            let muted_col = if dark { 0x00B8_A394u32 } else { 0x008B_7464u32 };

            let bg_brush = CreateSolidBrush(windows::Win32::Foundation::COLORREF(bg_col));
            FillRect(hdc, &rc, bg_brush);
            let _ = DeleteObject(bg_brush.into());

            // Draw rounded input frames around title, trigger, and content EDIT controls.
            let card_brush = CreateSolidBrush(windows::Win32::Foundation::COLORREF(card_col));
            let pen = CreatePen(PS_SOLID, 1, windows::Win32::Foundation::COLORREF(border_col));
            let old_brush = SelectObject(hdc, card_brush.into());
            let old_pen = SelectObject(hdc, pen.into());
            let rad = (10.0 * scale).round() as i32;

            let _ = RoundRect(
                hdc,
                0,
                (20.0 * scale).round() as i32,
                rc.right,
                (50.0 * scale).round() as i32,
                rad,
                rad,
            );
            let _ = RoundRect(
                hdc,
                0,
                (74.0 * scale).round() as i32,
                rc.right,
                (104.0 * scale).round() as i32,
                rad,
                rad,
            );
            let _ = RoundRect(
                hdc,
                0,
                (128.0 * scale).round() as i32,
                rc.right,
                rc.bottom - (4.0 * scale).round() as i32,
                rad,
                rad,
            );

            SelectObject(hdc, old_pen);
            SelectObject(hdc, old_brush);
            let _ = DeleteObject(pen.into());
            let _ = DeleteObject(card_brush.into());

            // Draw field labels with ClearType Microsoft YaHei UI.
            SetBkMode(hdc, TRANSPARENT);
            SetTextColor(hdc, windows::Win32::Foundation::COLORREF(muted_col));
            let old_font = if !lbl_font.0.is_null() {
                Some(SelectObject(hdc, lbl_font.into()))
            } else {
                None
            };
            let mut r1 = windows::Win32::Foundation::RECT {
                left: (2.0 * scale).round() as i32,
                top: 0,
                right: rc.right,
                bottom: (18.0 * scale).round() as i32,
            };
            let mut t1: Vec<u16> = "标题（可选）".encode_utf16().collect();
            DrawTextW(hdc, &mut t1, &mut r1, DT_LEFT | DT_VCENTER | DT_SINGLELINE);

            let mut r_tr = windows::Win32::Foundation::RECT {
                left: (2.0 * scale).round() as i32,
                top: (54.0 * scale).round() as i32,
                right: rc.right,
                bottom: (72.0 * scale).round() as i32,
            };
            let mut t_tr: Vec<u16> = "触发条件（可选，如 z 或 地址）".encode_utf16().collect();
            DrawTextW(hdc, &mut t_tr, &mut r_tr, DT_LEFT | DT_VCENTER | DT_SINGLELINE);

            let mut r2 = windows::Win32::Foundation::RECT {
                left: (2.0 * scale).round() as i32,
                top: (108.0 * scale).round() as i32,
                right: rc.right,
                bottom: (126.0 * scale).round() as i32,
            };
            let mut t2: Vec<u16> = "内容（支持中文输入法）".encode_utf16().collect();
            DrawTextW(hdc, &mut t2, &mut r2, DT_LEFT | DT_VCENTER | DT_SINGLELINE);

            if let Some(of) = old_font {
                SelectObject(hdc, of);
            }
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        WM_ACTIVATE => {
            if (wparam.0 & 0xFFFF) == WA_INACTIVE {
                let other = HWND(lparam.0 as *mut core::ffi::c_void);
                let owner = windows::Win32::UI::WindowsAndMessaging::GetWindow(
                    hwnd,
                    windows::Win32::UI::WindowsAndMessaging::GW_OWNER,
                )
                .unwrap_or_default();
                let clip_ov = mutex.lock().map(|g| g.clip_overlay_hwnd).unwrap_or_default();
                let stay_open = is_owned_toolbox_hwnd(owner, hwnd, clip_ov, other);
                if !stay_open {
                    let should_hide = mutex
                        .lock()
                        .map(|g| g.visible && !g.pinned && g.opened_at.elapsed() >= Duration::from_millis(200))
                        .unwrap_or(false);
                    if should_hide {
                        hide_phrase_editors(mutex);
                        hide_clip_overlay(mutex);
                        if let Ok(mut g) = mutex.lock() {
                            g.visible = false;
                            g.phrase_editing = false;
                            g.clip_clear_confirm_until = None;
                        }
                        if !owner.0.is_null() {
                            let _ = ShowWindow(owner, SW_HIDE);
                        }
                    }
                }
            }
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn get_edit_string(hwnd: HWND) -> String {
    if hwnd.0.is_null() {
        return String::new();
    }
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; len as usize + 1];
        let copied = GetWindowTextW(hwnd, &mut buf);
        String::from_utf16_lossy(&buf[..copied.max(0) as usize])
    }
}

fn set_edit_string(hwnd: HWND, text: &str) {
    if hwnd.0.is_null() {
        return;
    }
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let _ = SetWindowTextW(hwnd, windows::core::PCWSTR(wide.as_ptr()));
    }
}

fn commit_and_hide(
    hwnd: HWND,
    inner_mutex: &Mutex<ToolboxInner>,
    text: String,
    clear_calc: bool,
) {
    let (target, pinned) = if let Ok(mut g) = inner_mutex.lock() {
        let pinned = g.pinned;
        if !pinned {
            g.visible = false;
            g.phrase_editing = false;
        }
        if clear_calc {
            g.calc_expr.clear();
            g.calc_result = "0".to_string();
            g.calc_is_err = false;
        }
        (g.target_hwnd, pinned)
    } else {
        (0, false)
    };
    if !pinned {
        hide_phrase_editors(inner_mutex);
        hide_clip_overlay(inner_mutex);
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    } else if clear_calc {
        render_toolbox_window(hwnd, inner_mutex);
    }
    if text.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        if target != 0 {
            let th = HWND(target as *mut core::ffi::c_void);
            if unsafe { IsWindow(Some(th)).as_bool() } {
                unsafe {
                    if IsIconic(th).as_bool() {
                        let _ = ShowWindow(th, SW_RESTORE);
                    }
                    let _ = SetForegroundWindow(th);
                }
                std::thread::sleep(Duration::from_millis(55));
                crate::input_inject::send_unicode_text(&text);
                return;
            }
        }
        let _ = crate::clipboard_watch::set_clipboard_text(&text);
    });
}

fn paste_image_and_hide(hwnd: HWND, inner_mutex: &Mutex<ToolboxInner>, png_path: PathBuf) {
    let (target, pinned) = if let Ok(mut g) = inner_mutex.lock() {
        let pinned = g.pinned;
        if !pinned {
            g.visible = false;
        }
        (g.target_hwnd, pinned)
    } else {
        (0, false)
    };
    if !pinned {
        hide_phrase_editors(inner_mutex);
        hide_clip_overlay(inner_mutex);
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
    std::thread::spawn(move || {
        if crate::clipboard_watch::set_clipboard_image_from_png(&png_path).is_err() {
            return;
        }
        if target != 0 {
            let th = HWND(target as *mut core::ffi::c_void);
            if unsafe { IsWindow(Some(th)).as_bool() } {
                unsafe {
                    if IsIconic(th).as_bool() {
                        let _ = ShowWindow(th, SW_RESTORE);
                    }
                    let _ = SetForegroundWindow(th);
                }
                std::thread::sleep(Duration::from_millis(75));
                crate::input_inject::send_ctrl_v();
            }
        }
    });
}

fn ensure_phrase_visible(g: &mut ToolboxInner) {
    let len = g.snapshot.phrases.len();
    if len == 0 {
        g.phrase_sel_idx = 0;
        g.scroll_y = 0.0;
        return;
    }
    if g.phrase_sel_idx >= len {
        g.phrase_sel_idx = len - 1;
    }
    let (_, body_h) = tab_size(ToolboxTab::Phrases);
    let list_h = body_h - HDR_H - PHRASE_FOOTER_H;
    let content_h = len as f32 * (PHRASE_ROW_H + PHRASE_ROW_GAP) - PHRASE_ROW_GAP;
    let max_scroll = (content_h - list_h).max(0.0);
    let item_top = g.phrase_sel_idx as f32 * (PHRASE_ROW_H + PHRASE_ROW_GAP);
    let item_bottom = item_top + PHRASE_ROW_H;
    if item_top < g.scroll_y {
        g.scroll_y = item_top;
    } else if item_bottom > g.scroll_y + list_h {
        g.scroll_y = item_bottom - list_h;
    }
    g.scroll_y = g.scroll_y.clamp(0.0, max_scroll);
}

fn recalc(g: &mut ToolboxInner) {
    let expr = g.calc_expr.trim();
    if expr.is_empty() {
        g.calc_result = "0".to_string();
        g.calc_is_err = false;
        return;
    }
    match zime_runtime::toolbox::eval_math_expr(expr) {
        Ok(v) => {
            g.calc_result = zime_runtime::toolbox::format_calc_result(v);
            g.calc_is_err = false;
        }
        Err(e) => {
            g.calc_result = e;
            g.calc_is_err = true;
        }
    }
}

fn load_thumb_cached<'a>(
    thumbs: &'a mut HashMap<String, CachedThumb>,
    file_name: &str,
    path: &std::path::Path,
) -> Option<&'a CachedThumb> {
    if !thumbs.contains_key(file_name) {
        let img = image::open(path).ok()?;
        let resized = img.thumbnail(THUMB_W, THUMB_H).to_rgba8();
        let w = resized.width();
        let h = resized.height();
        let raw = resized.as_raw();
        let mut bgra = Vec::with_capacity(raw.len());
        for px in raw.chunks_exact(4) {
            let a = px[3] as f32 / 255.0;
            bgra.push((px[2] as f32 * a) as u8);
            bgra.push((px[1] as f32 * a) as u8);
            bgra.push((px[0] as f32 * a) as u8);
            bgra.push(px[3]);
        }
        thumbs.insert(file_name.to_string(), CachedThumb { w, h, bgra });
    }
    thumbs.get(file_name)
}

fn make_fmt(
    dw: &IDWriteFactory,
    size: f32,
    bold: bool,
    semi: bool,
    align: windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_ALIGNMENT,
    mono: bool,
) -> Option<IDWriteTextFormat> {
    let weight = if bold {
        DWRITE_FONT_WEIGHT_BOLD
    } else if semi {
        DWRITE_FONT_WEIGHT_SEMI_BOLD
    } else {
        DWRITE_FONT_WEIGHT_NORMAL
    };
    let family = if mono {
        w!("Cascadia Code")
    } else {
        w!("Microsoft YaHei UI")
    };
    let fmt = unsafe {
        dw.CreateTextFormat(
            family,
            None,
            weight,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size,
            w!("zh-CN"),
        )
        .ok()?
    };
    unsafe {
        let _ = fmt.SetTextAlignment(align);
        let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
    }
    Some(fmt)
}

fn fill_rrect(ctx: &ID2D1DeviceContext, x: f32, y: f32, w: f32, h: f32, r: f32, color: D2D1_COLOR_F) {
    unsafe {
        let Ok(brush) = ctx.CreateSolidColorBrush(&color, None) else {
            return;
        };
        let rr = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: x,
                top: y,
                right: x + w,
                bottom: y + h,
            },
            radiusX: r,
            radiusY: r,
        };
        ctx.FillRoundedRectangle(&rr, &brush);
    }
}

fn stroke_rrect(
    ctx: &ID2D1DeviceContext,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    color: D2D1_COLOR_F,
    width: f32,
) {
    unsafe {
        let Ok(brush) = ctx.CreateSolidColorBrush(&color, None) else {
            return;
        };
        let rr = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: x,
                top: y,
                right: x + w,
                bottom: y + h,
            },
            radiusX: r,
            radiusY: r,
        };
        ctx.DrawRoundedRectangle(&rr, &brush, width, None);
    }
}

fn draw_txt(
    ctx: &ID2D1DeviceContext,
    fmt: &IDWriteTextFormat,
    text: &str,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    color: D2D1_COLOR_F,
) {
    if text.is_empty() {
        return;
    }
    let wide: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        let Ok(brush) = ctx.CreateSolidColorBrush(&color, None) else {
            return;
        };
        let rect = D2D_RECT_F {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        };
        ctx.DrawText(
            &wide,
            fmt,
            &rect,
            &brush,
            windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS_CLIP
                | windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
            windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
        );
    }
}

fn truncate_line(s: &str, max_chars: usize) -> String {
    let flat: String = s
        .chars()
        .map(|c| if c == '\n' || c == '\r' || c == '\t' { ' ' } else { c })
        .collect();
    let trimmed = flat.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn render_toolbox_window(hwnd: HWND, inner_mutex: &Mutex<ToolboxInner>) {
    let is_visible = inner_mutex.lock().map(|g| g.visible).unwrap_or(false);
    if !is_visible {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        return;
    }
    let Ok(mut g) = inner_mutex.lock() else {
        return;
    };

    let (body_w, body_h) = tab_size(g.tab);
    let total_w = body_w + SHADOW_PAD * 2.0;
    let total_h = body_h + SHADOW_PAD * 2.0;

    let probe_pt = if g.user_moved {
        let est_w = (total_w * g.dpi_scale).ceil() as i32;
        let est_h = (total_h * g.dpi_scale).ceil() as i32;
        POINT {
            x: g.win_x + est_w / 2,
            y: g.win_y + est_h / 2,
        }
    } else {
        POINT {
            x: g.anchor_x,
            y: g.anchor_y,
        }
    };
    let (work, scale) = unsafe {
        let hmon = MonitorFromPoint(probe_pt, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(hmon, &mut mi);
        let mut dx = 96u32;
        let mut dy = 96u32;
        let s = if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_ok() {
            (dx as f32 / 96.0).clamp(1.0, 3.0)
        } else {
            1.0
        };
        (mi.rcWork, s)
    };
    g.dpi_scale = scale;

    let px_w = (total_w * scale).ceil() as i32;
    let px_h = (total_h * scale).ceil() as i32;
    let pad_px = (SHADOW_PAD * scale) as i32;
    let (mut win_x, mut win_y) = if g.user_moved {
        (g.win_x, g.win_y)
    } else {
        (g.anchor_x - pad_px, g.anchor_y - pad_px)
    };
    if win_x + px_w > work.right {
        win_x = work.right - px_w;
    }
    if win_x < work.left {
        win_x = work.left;
    }
    if win_y + px_h > work.bottom {
        win_y = if g.user_moved {
            (work.bottom - px_h).max(work.top)
        } else {
            (g.anchor_y - px_h).min(work.bottom - px_h).max(work.top)
        };
    }
    if win_y < work.top {
        win_y = work.top;
    }
    g.win_x = win_x;
    g.win_y = win_y;
    g.anchor_x = win_x + pad_px;
    g.anchor_y = win_y + pad_px;

    // Preload clipboard image thumbnails before entering D2D closure.
    let img_dir = {
        let rt_arc = g.runtime.clone();
        rt_arc
            .lock()
            .ok()
            .map(|r| r.clipboard_image_path(""))
            .unwrap_or_default()
    };
    if g.tab == ToolboxTab::Clipboard {
        let files: Vec<String> = g
            .snapshot
            .clipboard
            .iter()
            .filter_map(|it| {
                if it.kind == ClipboardKind::Image {
                    it.image_file.clone()
                } else {
                    None
                }
            })
            .collect();
        for f in files {
            let p = img_dir.join(&f);
            let _ = load_thumb_cached(&mut g.thumbs, &f, &p);
        }
    }

    let dark = system_is_dark_mode();
    let pal = Palette::for_theme(dark);
    let ox = SHADOW_PAD;
    let oy = SHADOW_PAD;

    let mut new_hits: Vec<TbHit> = Vec::new();
    let mut new_max_scroll: f32 = 0.0;

    let tab = g.tab;
    let calc_expr = g.calc_expr.clone();
    let calc_result = g.calc_result.clone();
    let calc_is_err = g.calc_is_err;
    let hover_idx = g.hover_idx;
    let pinned = g.pinned;
    let scroll_y = g.scroll_y;
    let sym_cat_idx = g.sym_cat_idx;
    let sym_cats = g.sym_cats.clone();
    let clipboard_all = g.snapshot.clipboard.clone();
    let clip_search_query = g.clip_search_query.clone();
    let clip_clear_confirm = g
        .clip_clear_confirm_until
        .map(|t| t > Instant::now())
        .unwrap_or(false);
    let clipboard: Vec<_> = if clip_search_query.trim().is_empty() {
        clipboard_all
    } else {
        clipboard_all
            .into_iter()
            .filter(|it| fuzzy_match_clip(&it.text, &clip_search_query))
            .collect()
    };
    let clip_settings = g.snapshot.clipboard_settings.clone();
    let clip_settings_open = g.clip_settings_open;
    let phrases = g.snapshot.phrases.clone();
    let phrase_editing = g.phrase_editing;
    let phrase_edit_id = g.phrase_edit_id;
    let phrase_sel_idx = if phrases.is_empty() {
        0
    } else {
        g.phrase_sel_idx.min(phrases.len() - 1)
    };
    let thumb_refs = &g.thumbs;

    g.renderer
        .render_to_layered_window(hwnd, win_x, win_y, px_w, px_h, scale, |ctx, dw| {
            // Soft outer shadow
            for i in (1..=4).rev() {
                let d = i as f32 * 2.2;
                let a = pal.shadow.a * (0.28 / i as f32);
                fill_rrect(
                    ctx,
                    ox - d * 0.5,
                    oy + d * 0.35,
                    body_w + d,
                    body_h + d,
                    15.0 + d * 0.4,
                    D2D1_COLOR_F { a, ..pal.shadow },
                );
            }
            fill_rrect(ctx, ox, oy, body_w, body_h, 14.0, pal.bg);
            stroke_rrect(ctx, ox, oy, body_w, body_h, 14.0, pal.border, 1.0);

            let hdr_h = 38.0;
            let title_fmt = make_fmt(dw, 13.0, true, false, DWRITE_TEXT_ALIGNMENT_LEADING, false);
            let close_fmt = make_fmt(dw, 14.0, false, false, DWRITE_TEXT_ALIGNMENT_CENTER, false);
            let small_fmt = make_fmt(dw, 11.0, false, true, DWRITE_TEXT_ALIGNMENT_CENTER, false);
            let hint_fmt = make_fmt(dw, 10.0, false, false, DWRITE_TEXT_ALIGNMENT_CENTER, false);

            let title_txt = match tab {
                ToolboxTab::Calc => "计算器",
                ToolboxTab::Clipboard => "剪切板",
                ToolboxTab::Phrases => if phrase_editing {
                    if phrase_edit_id.is_some() { "编辑常用语" } else { "新增常用语" }
                } else {
                    "常用语"
                },
                ToolboxTab::Symbols => "符号",
            };
            if let Some(f) = &title_fmt {
                draw_txt(ctx, f, title_txt, ox + 14.0, oy, 120.0, hdr_h, pal.text);
            }

            // Close button
            let cx = ox + body_w - 30.0;
            let cy = oy + 8.0;
            let close_idx = new_hits.len();
            new_hits.push(TbHit {
                x: cx,
                y: cy,
                w: 22.0,
                h: 22.0,
                kind: TbHitKind::Close,
            });
            if hover_idx == Some(close_idx) {
                fill_rrect(ctx, cx, cy, 22.0, 22.0, 6.0, pal.hover);
            }
            if let Some(f) = &close_fmt {
                draw_txt(ctx, f, "×", cx, cy, 22.0, 22.0, pal.muted);
            }

            // Pin button (keeps toolbox open across blur & commits; auto-enabled when opened from Settings)
            let pin_x = cx - 26.0;
            let pin_idx = new_hits.len();
            new_hits.push(TbHit {
                x: pin_x,
                y: cy,
                w: 22.0,
                h: 22.0,
                kind: TbHitKind::TogglePin,
            });
            if pinned {
                fill_rrect(ctx, pin_x, cy, 22.0, 22.0, 6.0, pal.accent_soft);
                stroke_rrect(ctx, pin_x, cy, 22.0, 22.0, 6.0, pal.accent, 0.9);
            } else if hover_idx == Some(pin_idx) {
                fill_rrect(ctx, pin_x, cy, 22.0, 22.0, 6.0, pal.hover);
            }
            if let Some(f) = &small_fmt {
                draw_txt(
                    ctx,
                    f,
                    "📌",
                    pin_x,
                    cy,
                    22.0,
                    22.0,
                    if pinned { pal.accent } else { pal.muted },
                );
            }

            match tab {
                ToolboxTab::Calc => {
                    let disp_x = ox + 12.0;
                    let disp_y = oy + hdr_h + 2.0;
                    let disp_w = body_w - 24.0;
                    let disp_h = 74.0;
                    fill_rrect(ctx, disp_x, disp_y, disp_w, disp_h, 11.0, pal.card);
                    stroke_rrect(ctx, disp_x, disp_y, disp_w, disp_h, 11.0, pal.border, 1.0);

                    if let Some(f) = make_fmt(dw, 12.5, false, false, DWRITE_TEXT_ALIGNMENT_TRAILING, true) {
                        let shown_expr = if calc_expr.is_empty() { "直接输入数字或算式…" } else { &calc_expr };
                        draw_txt(ctx, &f, shown_expr, disp_x + 10.0, disp_y + 6.0, disp_w - 20.0, 22.0, pal.muted);
                    }
                    if let Some(f) = make_fmt(
                        dw,
                        if calc_is_err { 13.0 } else { 25.0 },
                        true,
                        false,
                        DWRITE_TEXT_ALIGNMENT_TRAILING,
                        !calc_is_err,
                    ) {
                        let col = if calc_is_err { pal.danger } else { pal.accent };
                        draw_txt(ctx, &f, &calc_result, disp_x + 10.0, disp_y + 28.0, disp_w - 20.0, 38.0, col);
                    }

                    let copy_x = disp_x + 8.0;
                    let pill_y = disp_y + disp_h - 24.0;
                    let copy_idx = new_hits.len();
                    new_hits.push(TbHit {
                        x: copy_x,
                        y: pill_y,
                        w: 38.0,
                        h: 19.0,
                        kind: TbHitKind::CalcCopy,
                    });
                    fill_rrect(
                        ctx,
                        copy_x,
                        pill_y,
                        38.0,
                        19.0,
                        6.0,
                        if hover_idx == Some(copy_idx) { pal.hover } else { pal.subtle },
                    );
                    if let Some(f) = &small_fmt {
                        draw_txt(ctx, f, "复制", copy_x, pill_y, 38.0, 19.0, pal.muted);
                    }

                    let com_x = copy_x + 42.0;
                    let com_idx = new_hits.len();
                    new_hits.push(TbHit {
                        x: com_x,
                        y: pill_y,
                        w: 38.0,
                        h: 19.0,
                        kind: TbHitKind::CalcCommit,
                    });
                    fill_rrect(
                        ctx,
                        com_x,
                        pill_y,
                        38.0,
                        19.0,
                        6.0,
                        if hover_idx == Some(com_idx) { pal.accent } else { pal.accent_soft },
                    );
                    if let Some(f) = &small_fmt {
                        draw_txt(
                            ctx,
                            f,
                            "上屏",
                            com_x,
                            pill_y,
                            38.0,
                            19.0,
                            if hover_idx == Some(com_idx) { pal.white } else { pal.accent },
                        );
                    }

                    let keys: [[(&str, &str); 4]; 5] = [
                        [("C", "C"), ("(", "("), (")", ")"), ("⌫", "BS")],
                        [("7", "7"), ("8", "8"), ("9", "9"), ("÷", "/")],
                        [("4", "4"), ("5", "5"), ("6", "6"), ("×", "*")],
                        [("1", "1"), ("2", "2"), ("3", "3"), ("−", "-")],
                        [("0", "0"), (".", "."), ("=", "="), ("+", "+")],
                    ];
                    let pad_x = ox + 12.0;
                    let pad_y = disp_y + disp_h + 10.0;
                    let gap = 7.0;
                    let kw = (disp_w - gap * 3.0) / 4.0;
                    let kh = 38.0;
                    let k_fmt = make_fmt(dw, 15.5, false, true, DWRITE_TEXT_ALIGNMENT_CENTER, false);

                    for (r, row) in keys.iter().enumerate() {
                        for (col_i, (label, val)) in row.iter().enumerate() {
                            let kx = pad_x + col_i as f32 * (kw + gap);
                            let ky = pad_y + r as f32 * (kh + gap);
                            let h_idx = new_hits.len();
                            new_hits.push(TbHit {
                                x: kx,
                                y: ky,
                                w: kw,
                                h: kh,
                                kind: TbHitKind::CalcKey(val),
                            });
                            let is_hover = hover_idx == Some(h_idx);
                            let is_eq = *val == "=";
                            let is_op = matches!(*val, "+" | "-" | "*" | "/" | "(" | ")" | "BS");
                            let is_clr = *val == "C";
                            let bg = if is_eq {
                                pal.accent
                            } else if is_hover {
                                pal.hover
                            } else if is_op {
                                pal.accent_soft
                            } else {
                                pal.subtle
                            };
                            let fg = if is_eq {
                                pal.white
                            } else if is_clr {
                                pal.danger
                            } else if is_op {
                                pal.accent
                            } else {
                                pal.text
                            };
                            fill_rrect(ctx, kx, ky, kw, kh, 9.0, bg);
                            if let Some(f) = &k_fmt {
                                draw_txt(ctx, f, label, kx, ky, kw, kh, fg);
                            }
                        }
                    }

                    if let Some(f) = &hint_fmt {
                        draw_txt(
                            ctx,
                            f,
                            "Enter 上屏结果 · Ctrl+Enter 上屏式子 · Esc 关闭",
                            ox + 8.0,
                            oy + body_h - 22.0,
                            body_w - 16.0,
                            18.0,
                            pal.muted,
                        );
                    }
                }
                ToolboxTab::Clipboard => {
                    let clr_w = if clip_clear_confirm { 48.0 } else { 38.0 };
                    let clr_x = pin_x - clr_w - 6.0;
                    let clr_idx = new_hits.len();
                    new_hits.push(TbHit {
                        x: clr_x,
                        y: cy,
                        w: clr_w,
                        h: 22.0,
                        kind: TbHitKind::ClipClear,
                    });
                    if clip_clear_confirm {
                        fill_rrect(ctx, clr_x, cy, clr_w, 22.0, 6.0, pal.danger_soft);
                        stroke_rrect(ctx, clr_x, cy, clr_w, 22.0, 6.0, pal.danger, 0.9);
                    } else if hover_idx == Some(clr_idx) {
                        fill_rrect(ctx, clr_x, cy, clr_w, 22.0, 6.0, pal.hover);
                    }
                    if let Some(f) = &small_fmt {
                        draw_txt(
                            ctx,
                            f,
                            if clip_clear_confirm { "确认?" } else { "清空" },
                            clr_x,
                            cy,
                            clr_w,
                            22.0,
                            if clip_clear_confirm { pal.danger } else { pal.muted },
                        );
                    }

                    let set_x = clr_x - 28.0;
                    let set_idx = new_hits.len();
                    new_hits.push(TbHit {
                        x: set_x,
                        y: cy,
                        w: 24.0,
                        h: 22.0,
                        kind: TbHitKind::ClipToggleSettings,
                    });
                    if clip_settings_open || hover_idx == Some(set_idx) {
                        fill_rrect(
                            ctx,
                            set_x,
                            cy,
                            24.0,
                            22.0,
                            6.0,
                            if clip_settings_open { pal.accent_soft } else { pal.hover },
                        );
                    }
                    if let Some(f) = &small_fmt {
                        draw_txt(
                            ctx,
                            f,
                            "⚙",
                            set_x,
                            cy,
                            24.0,
                            22.0,
                            if clip_settings_open { pal.accent } else { pal.muted },
                        );
                    }

                    let list_x = ox + 10.0;
                    let list_w = body_w - 20.0;
                    // Reserve top strip for the non-layered `clip_overlay_hwnd` (search box + optional max_items row).
                    let mut list_y = oy + hdr_h + CLIP_SEARCH_BAR_H;

                    if clip_settings_open {
                        list_y += CLIP_MAX_ROW_H;
                        let bar_h = 32.0;
                        fill_rrect(ctx, list_x, list_y, list_w, bar_h, 9.0, pal.card);
                        stroke_rrect(ctx, list_x, list_y, list_w, bar_h, 9.0, pal.border, 0.8);

                        if let Some(f) = make_fmt(dw, 11.0, false, false, DWRITE_TEXT_ALIGNMENT_LEADING, false) {
                            draw_txt(ctx, &f, "排序方式:", list_x + 10.0, list_y + 5.0, 56.0, 22.0, pal.muted);
                        }
                        let modes = [
                            ClipboardSortMode::Time,
                            ClipboardSortMode::Frequency,
                            ClipboardSortMode::Auto,
                        ];
                        for (mi, m) in modes.iter().enumerate() {
                            let mx_b = list_x + 70.0 + mi as f32 * 56.0;
                            let my_b = list_y + 5.0;
                            let m_idx = new_hits.len();
                            new_hits.push(TbHit {
                                x: mx_b,
                                y: my_b,
                                w: 50.0,
                                h: 22.0,
                                kind: TbHitKind::ClipSortMode(*m),
                            });
                            let active = clip_settings.sort_mode == *m;
                            fill_rrect(
                                ctx,
                                mx_b,
                                my_b,
                                50.0,
                                22.0,
                                6.0,
                                if active { pal.accent } else if hover_idx == Some(m_idx) { pal.hover } else { pal.subtle },
                            );
                            if let Some(f) = &small_fmt {
                                draw_txt(ctx, f, m.label(), mx_b, my_b, 50.0, 22.0, if active { pal.white } else { pal.muted });
                            }
                        }
                        list_y += bar_h + 8.0;
                    }

                    let list_h = body_h - (list_y - oy) - 10.0;

                    if clipboard.is_empty() {
                        if let Some(f) = make_fmt(dw, 12.5, false, false, DWRITE_TEXT_ALIGNMENT_CENTER, false) {
                            draw_txt(
                                ctx,
                                &f,
                                "暂无剪切板记录\n复制文本或截图会自动保存",
                                list_x,
                                list_y + 40.0,
                                list_w,
                                80.0,
                                pal.muted,
                            );
                        }
                    } else {
                        let row_h = 52.0;
                        let row_gap = 6.0;
                        let content_h = clipboard.len() as f32 * (row_h + row_gap) - row_gap;
                        new_max_scroll = (content_h - list_h).max(0.0);
                        let eff_scroll = scroll_y.clamp(0.0, new_max_scroll);

                        unsafe {
                            ctx.PushAxisAlignedClip(
                                &D2D_RECT_F {
                                    left: list_x,
                                    top: list_y,
                                    right: list_x + list_w,
                                    bottom: list_y + list_h,
                                },
                                windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                            );
                        }
                        let txt_fmt = make_fmt(dw, 12.5, false, false, DWRITE_TEXT_ALIGNMENT_LEADING, false);
                        let meta_fmt = make_fmt(dw, 10.5, false, false, DWRITE_TEXT_ALIGNMENT_LEADING, false);

                        for (i, item) in clipboard.iter().enumerate() {
                            let ry = list_y + i as f32 * (row_h + row_gap) - eff_scroll;
                            if ry + row_h < list_y || ry > list_y + list_h {
                                continue;
                            }
                            let is_img = item.kind == ClipboardKind::Image;
                            let h_idx = new_hits.len();
                            let mut thumb_hit_idx: Option<usize> = None;
                            if is_img {
                                let p = item
                                    .image_file
                                    .as_deref()
                                    .map(|f| img_dir.join(f))
                                    .unwrap_or_default();
                                let tx = list_x + 8.0;
                                let ty = ry + 9.0;
                                // Clicking the text area pastes the image.
                                new_hits.push(TbHit {
                                    x: list_x,
                                    y: ry,
                                    w: list_w - 54.0,
                                    h: row_h,
                                    kind: TbHitKind::ClipCommitImage(item.id, p),
                                });
                                // Clicking the thumbnail opens the standalone preview & editor page.
                                let t_idx = new_hits.len();
                                new_hits.push(TbHit {
                                    x: tx,
                                    y: ty,
                                    w: THUMB_W as f32,
                                    h: THUMB_H as f32,
                                    kind: TbHitKind::ClipPreviewImage(item.id),
                                });
                                thumb_hit_idx = Some(t_idx);
                            } else {
                                new_hits.push(TbHit {
                                    x: list_x,
                                    y: ry,
                                    w: list_w - 54.0,
                                    h: row_h,
                                    kind: TbHitKind::ClipCommitText(item.id, item.text.clone()),
                                });
                            }
                            let pin_x = list_x + list_w - 50.0;
                            let pin_idx = new_hits.len();
                            new_hits.push(TbHit {
                                x: pin_x,
                                y: ry + 13.0,
                                w: 22.0,
                                h: 26.0,
                                kind: TbHitKind::ClipPin(item.id),
                            });
                            let del_x = list_x + list_w - 26.0;
                            let del_idx = new_hits.len();
                            new_hits.push(TbHit {
                                x: del_x,
                                y: ry + 13.0,
                                w: 22.0,
                                h: 26.0,
                                kind: TbHitKind::ClipDelete(item.id),
                            });

                            let bg = if hover_idx == Some(h_idx) {
                                pal.hover
                            } else if item.pinned {
                                pal.amber_soft
                            } else {
                                pal.card
                            };
                            fill_rrect(ctx, list_x, ry, list_w, row_h, 9.0, bg);
                            stroke_rrect(ctx, list_x, ry, list_w, row_h, 9.0, pal.border, 0.8);

                            let mut text_x = list_x + 10.0;
                            let mut text_max_w = list_w - 64.0;
                            if is_img {
                                let tx = list_x + 8.0;
                                let ty = ry + 9.0;
                                fill_rrect(ctx, tx, ty, THUMB_W as f32, THUMB_H as f32, 6.0, pal.subtle);
                                if hover_idx == thumb_hit_idx {
                                    stroke_rrect(ctx, tx - 1.0, ty - 1.0, THUMB_W as f32 + 2.0, THUMB_H as f32 + 2.0, 6.5, pal.accent, 1.5);
                                }
                                if let Some(fname) = item.image_file.as_deref() {
                                    if let Some(th) = thumb_refs.get(fname) {
                                        let props = D2D1_BITMAP_PROPERTIES1 {
                                            pixelFormat: D2D1_PIXEL_FORMAT {
                                                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                                                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                                            },
                                            dpiX: 96.0,
                                            dpiY: 96.0,
                                            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
                                            colorContext: std::mem::ManuallyDrop::new(None),
                                        };
                                        unsafe {
                                            if let Ok(bmp) = ctx.CreateBitmap(
                                                windows::Win32::Graphics::Direct2D::Common::D2D_SIZE_U {
                                                    width: th.w,
                                                    height: th.h,
                                                },
                                                Some(th.bgra.as_ptr() as *const core::ffi::c_void),
                                                th.w * 4,
                                                &props,
                                            ) {
                                                let dst_scale = (THUMB_W as f32 / th.w as f32)
                                                    .min(THUMB_H as f32 / th.h as f32);
                                                let dw_px = th.w as f32 * dst_scale;
                                                let dh_px = th.h as f32 * dst_scale;
                                                let ox_i = tx + (THUMB_W as f32 - dw_px) * 0.5;
                                                let oy_i = ty + (THUMB_H as f32 - dh_px) * 0.5;
                                                let dst = D2D_RECT_F {
                                                    left: ox_i,
                                                    top: oy_i,
                                                    right: ox_i + dw_px,
                                                    bottom: oy_i + dh_px,
                                                };
                                                ctx.DrawBitmap(
                                                    &bmp,
                                                    Some(&dst),
                                                    1.0,
                                                    D2D1_INTERPOLATION_MODE_LINEAR,
                                                    None,
                                                    None,
                                                );
                                            }
                                        }
                                    }
                                }
                                text_x = tx + THUMB_W as f32 + 10.0;
                                text_max_w = list_w - 64.0 - THUMB_W as f32 - 8.0;
                            }

                            if let Some(f) = &txt_fmt {
                                let label = if is_img {
                                    format!(
                                        "图片 {}×{}",
                                        item.image_w.unwrap_or(0),
                                        item.image_h.unwrap_or(0)
                                    )
                                } else {
                                    truncate_line(&item.text, 22)
                                };
                                draw_txt(ctx, f, &label, text_x, ry + 7.0, text_max_w, 20.0, pal.text);
                            }
                            if let Some(f) = &meta_fmt {
                                let meta = if item.pinned {
                                    if is_img {
                                        "已置顶 · 点图预览".to_string()
                                    } else {
                                        format!("已置顶 · {} 字", item.text.chars().count())
                                    }
                                } else if is_img {
                                    if item.use_count > 0 {
                                        format!("点图预览 · 已用{}次", item.use_count)
                                    } else {
                                        "点图预览/编辑 · 点字粘贴".to_string()
                                    }
                                } else if item.use_count > 0 {
                                    format!("{} 字 · 已用{}次", item.text.chars().count(), item.use_count)
                                } else {
                                    format!("{} 字 · 点击上屏", item.text.chars().count())
                                };
                                draw_txt(
                                    ctx,
                                    f,
                                    &meta,
                                    text_x,
                                    ry + 28.0,
                                    text_max_w,
                                    16.0,
                                    if item.pinned { pal.amber } else { pal.muted },
                                );
                            }
                            if hover_idx == Some(pin_idx) {
                                fill_rrect(ctx, pin_x, ry + 13.0, 22.0, 26.0, 6.0, pal.hover);
                            }
                            if let Some(f) = &small_fmt {
                                draw_txt(
                                    ctx,
                                    f,
                                    if item.pinned { "★" } else { "☆" },
                                    pin_x,
                                    ry + 13.0,
                                    22.0,
                                    26.0,
                                    if item.pinned { pal.amber } else { pal.muted },
                                );
                            }
                            if hover_idx == Some(del_idx) {
                                fill_rrect(ctx, del_x, ry + 13.0, 22.0, 26.0, 6.0, pal.danger_soft);
                            }
                            if let Some(f) = &small_fmt {
                                draw_txt(
                                    ctx,
                                    f,
                                    "×",
                                    del_x,
                                    ry + 13.0,
                                    22.0,
                                    26.0,
                                    if hover_idx == Some(del_idx) { pal.danger } else { pal.muted },
                                );
                            }
                        }
                        unsafe {
                            ctx.PopAxisAlignedClip();
                        }
                    }
                }
                ToolboxTab::Phrases => {
                    if phrase_editing {
                        // Labels and rounded EDIT controls are rendered by the non-layered
                        // `editor_overlay_hwnd` so text, caret, and Chinese IME remain crisp.
                        let btn_y = oy + body_h - 46.0;
                        let cancel_x = ox + body_w - 134.0;
                        let save_x = ox + body_w - 72.0;

                        let can_idx = new_hits.len();
                        new_hits.push(TbHit {
                            x: cancel_x,
                            y: btn_y,
                            w: 56.0,
                            h: 30.0,
                            kind: TbHitKind::PhraseCancel,
                        });
                        fill_rrect(
                            ctx,
                            cancel_x,
                            btn_y,
                            56.0,
                            30.0,
                            8.0,
                            if hover_idx == Some(can_idx) { pal.hover } else { pal.subtle },
                        );
                        if let Some(f) = &small_fmt {
                            draw_txt(ctx, f, "取消", cancel_x, btn_y, 56.0, 30.0, pal.text);
                        }

                        let sav_idx = new_hits.len();
                        new_hits.push(TbHit {
                            x: save_x,
                            y: btn_y,
                            w: 58.0,
                            h: 30.0,
                            kind: TbHitKind::PhraseSave,
                        });
                        fill_rrect(
                            ctx,
                            save_x,
                            btn_y,
                            58.0,
                            30.0,
                            8.0,
                            if hover_idx == Some(sav_idx) { pal.accent } else { pal.accent },
                        );
                        if let Some(f) = &small_fmt {
                            draw_txt(ctx, f, "保存", save_x, btn_y, 58.0, 30.0, pal.white);
                        }
                    } else {
                        // Add button in header
                        let add_x = pin_x - 50.0;
                        let add_idx = new_hits.len();
                        new_hits.push(TbHit {
                            x: add_x,
                            y: cy,
                            w: 44.0,
                            h: 22.0,
                            kind: TbHitKind::PhraseAdd,
                        });
                        fill_rrect(
                            ctx,
                            add_x,
                            cy,
                            44.0,
                            22.0,
                            6.0,
                            if hover_idx == Some(add_idx) { pal.accent } else { pal.accent_soft },
                        );
                        if let Some(f) = &small_fmt {
                            draw_txt(
                                ctx,
                                f,
                                "+ 新增",
                                add_x,
                                cy,
                                44.0,
                                22.0,
                                if hover_idx == Some(add_idx) { pal.white } else { pal.accent },
                            );
                        }

                        let list_x = ox + 10.0;
                        let list_y = oy + HDR_H;
                        let list_w = body_w - 20.0;
                        let list_h = body_h - HDR_H - PHRASE_FOOTER_H;
                        if phrases.is_empty() {
                            if let Some(f) = make_fmt(dw, 12.5, false, false, DWRITE_TEXT_ALIGNMENT_CENTER, false) {
                                draw_txt(ctx, &f, "暂无常用语\n点击右上角「+ 新增」添加", list_x, list_y + 40.0, list_w, 80.0, pal.muted);
                            }
                        } else {
                            let content_h = phrases.len() as f32 * (PHRASE_ROW_H + PHRASE_ROW_GAP) - PHRASE_ROW_GAP;
                            new_max_scroll = (content_h - list_h).max(0.0);
                            let eff_scroll = scroll_y.clamp(0.0, new_max_scroll);

                            unsafe {
                                ctx.PushAxisAlignedClip(
                                    &D2D_RECT_F {
                                        left: list_x,
                                        top: list_y,
                                        right: list_x + list_w,
                                        bottom: list_y + list_h,
                                    },
                                    windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                                );
                            }
                            let t_fmt = make_fmt(dw, 12.5, false, true, DWRITE_TEXT_ALIGNMENT_LEADING, false);
                            let c_fmt = make_fmt(dw, 11.5, false, false, DWRITE_TEXT_ALIGNMENT_LEADING, false);
                            for (i, p) in phrases.iter().enumerate() {
                                let ry = list_y + i as f32 * (PHRASE_ROW_H + PHRASE_ROW_GAP) - eff_scroll;
                                if ry + PHRASE_ROW_H < list_y || ry > list_y + list_h {
                                    continue;
                                }
                                let is_sel = i == phrase_sel_idx;
                                let h_idx = new_hits.len();
                                new_hits.push(TbHit {
                                    x: list_x,
                                    y: ry,
                                    w: list_w - 54.0,
                                    h: PHRASE_ROW_H,
                                    kind: TbHitKind::PhraseCommit(p.content.clone()),
                                });
                                let ed_x = list_x + list_w - 50.0;
                                let ed_idx = new_hits.len();
                                new_hits.push(TbHit {
                                    x: ed_x,
                                    y: ry + 13.0,
                                    w: 22.0,
                                    h: 26.0,
                                    kind: TbHitKind::PhraseEdit(p.id),
                                });
                                let del_x = list_x + list_w - 26.0;
                                let del_idx = new_hits.len();
                                new_hits.push(TbHit {
                                    x: del_x,
                                    y: ry + 13.0,
                                    w: 22.0,
                                    h: 26.0,
                                    kind: TbHitKind::PhraseDelete(p.id),
                                });

                                fill_rrect(
                                    ctx,
                                    list_x,
                                    ry,
                                    list_w,
                                    PHRASE_ROW_H,
                                    9.0,
                                    if hover_idx == Some(h_idx) {
                                        pal.hover
                                    } else if is_sel {
                                        pal.accent_soft
                                    } else {
                                        pal.card
                                    },
                                );
                                stroke_rrect(
                                    ctx,
                                    list_x,
                                    ry,
                                    list_w,
                                    PHRASE_ROW_H,
                                    9.0,
                                    if is_sel { pal.accent } else { pal.border },
                                    if is_sel { 1.4 } else { 0.8 },
                                );
                                if let Some(f) = &t_fmt {
                                    let title_disp = if p.trigger.trim().is_empty() {
                                        truncate_line(&p.title, 16)
                                    } else {
                                        format!("{}  [{}]", truncate_line(&p.title, 11), p.trigger.trim())
                                    };
                                    draw_txt(
                                        ctx,
                                        f,
                                        &title_disp,
                                        list_x + 10.0,
                                        ry + 5.0,
                                        list_w - 64.0,
                                        20.0,
                                        if is_sel { pal.accent } else { pal.text },
                                    );
                                }
                                if let Some(f) = &c_fmt {
                                    draw_txt(ctx, f, &truncate_line(&p.content, 20), list_x + 10.0, ry + 27.0, list_w - 64.0, 18.0, pal.muted);
                                }
                                if hover_idx == Some(ed_idx) {
                                    fill_rrect(ctx, ed_x, ry + 13.0, 22.0, 26.0, 6.0, pal.hover);
                                }
                                if let Some(f) = &small_fmt {
                                    draw_txt(ctx, f, "✎", ed_x, ry + 13.0, 22.0, 26.0, pal.muted);
                                }
                                if hover_idx == Some(del_idx) {
                                    fill_rrect(ctx, del_x, ry + 13.0, 22.0, 26.0, 6.0, pal.danger_soft);
                                }
                                if let Some(f) = &small_fmt {
                                    draw_txt(
                                        ctx,
                                        f,
                                        "×",
                                        del_x,
                                        ry + 13.0,
                                        22.0,
                                        26.0,
                                        if hover_idx == Some(del_idx) { pal.danger } else { pal.muted },
                                    );
                                }
                            }
                            unsafe {
                                ctx.PopAxisAlignedClip();
                            }
                        }
                        if let Some(f) = &hint_fmt {
                            draw_txt(
                                ctx,
                                f,
                                "↑↓ / Tab 选择 · Enter 上屏 · Esc 关闭",
                                ox + 8.0,
                                oy + body_h - 21.0,
                                body_w - 16.0,
                                18.0,
                                pal.muted,
                            );
                        }
                    }
                }
                ToolboxTab::Symbols => {
                    // Two compact rows of category pills so all 9 categories (including Pinyin!) fit cleanly.
                    let cat_x = ox + 10.0;
                    let cat_y0 = oy + hdr_h;
                    let cols_cat = 5usize;
                    let cgap = 5.0;
                    let cw = (body_w - 20.0 - cgap * (cols_cat as f32 - 1.0)) / cols_cat as f32;
                    let ch_pill = 23.0;
                    for (i, cat) in sym_cats.iter().enumerate() {
                        let r = i / cols_cat;
                        let ci = i % cols_cat;
                        let bx = cat_x + ci as f32 * (cw + cgap);
                        let by = cat_y0 + r as f32 * (ch_pill + 4.0);
                        let h_idx = new_hits.len();
                        new_hits.push(TbHit {
                            x: bx,
                            y: by,
                            w: cw,
                            h: ch_pill,
                            kind: TbHitKind::SymbolCat(i),
                        });
                        let active = i == sym_cat_idx;
                        fill_rrect(
                            ctx,
                            bx,
                            by,
                            cw,
                            ch_pill,
                            7.0,
                            if active {
                                pal.accent
                            } else if hover_idx == Some(h_idx) {
                                pal.hover
                            } else {
                                pal.subtle
                            },
                        );
                        if let Some(f) = &small_fmt {
                            draw_txt(
                                ctx,
                                f,
                                cat.name,
                                bx,
                                by,
                                cw,
                                ch_pill,
                                if active { pal.white } else { pal.muted },
                            );
                        }
                    }

                    let cat_rows = (sym_cats.len() + cols_cat - 1) / cols_cat;
                    let grid_x = ox + 10.0;
                    let grid_y = cat_y0 + cat_rows as f32 * (ch_pill + 4.0) + 6.0;
                    let grid_w = body_w - 20.0;
                    let grid_h = body_h - (grid_y - oy) - 10.0;
                    let cur_cat = &sym_cats[sym_cat_idx.min(sym_cats.len().saturating_sub(1))];
                    let is_kaomoji = cur_cat.id == "kaomoji";
                    let cols = if is_kaomoji { 2usize } else { 7usize };
                    let gap = 5.0;
                    let bw = (grid_w - gap * (cols as f32 - 1.0)) / cols as f32;
                    let bh = if is_kaomoji { 34.0 } else { 34.0 };
                    let rows = (cur_cat.items.len() + cols - 1) / cols;
                    let content_h = rows as f32 * (bh + gap) - gap;
                    new_max_scroll = (content_h - grid_h).max(0.0);
                    let eff_scroll = scroll_y.clamp(0.0, new_max_scroll);

                    unsafe {
                        ctx.PushAxisAlignedClip(
                            &D2D_RECT_F {
                                left: grid_x,
                                top: grid_y,
                                right: grid_x + grid_w,
                                bottom: grid_y + grid_h,
                            },
                            windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                        );
                    }
                    let s_fmt = make_fmt(
                        dw,
                        if is_kaomoji { 11.5 } else { 15.5 },
                        false,
                        false,
                        DWRITE_TEXT_ALIGNMENT_CENTER,
                        false,
                    );
                    for (i, &sym) in cur_cat.items.iter().enumerate() {
                        let r = i / cols;
                        let col_i = i % cols;
                        let bx = grid_x + col_i as f32 * (bw + gap);
                        let by = grid_y + r as f32 * (bh + gap) - eff_scroll;
                        if by + bh < grid_y || by > grid_y + grid_h {
                            continue;
                        }
                        let h_idx = new_hits.len();
                        new_hits.push(TbHit {
                            x: bx,
                            y: by,
                            w: bw,
                            h: bh,
                            kind: TbHitKind::SymbolCommit(sym.to_string()),
                        });
                        fill_rrect(
                            ctx,
                            bx,
                            by,
                            bw,
                            bh,
                            8.0,
                            if hover_idx == Some(h_idx) { pal.accent_soft } else { pal.card },
                        );
                        stroke_rrect(ctx, bx, by, bw, bh, 8.0, pal.border, 0.7);
                        if let Some(f) = &s_fmt {
                            draw_txt(ctx, f, sym, bx + 1.0, by, bw - 2.0, bh, pal.text);
                        }
                    }
                    unsafe {
                        ctx.PopAxisAlignedClip();
                    }
                }
            }
        });

    g.hits = new_hits;
    g.max_scroll = new_max_scroll;

    // Keep child overlay windows (clipboard search box / phrase editor) locked to `(win_x, win_y)`
    // whenever `render_toolbox_window` adjusts or clamps the card position.
    let clip_ov = if g.tab == ToolboxTab::Clipboard {
        g.clip_overlay_hwnd
    } else {
        HWND::default()
    };
    let ed_ov = if g.phrase_editing {
        g.editor_overlay_hwnd
    } else {
        HWND::default()
    };
    unsafe {
        if !clip_ov.0.is_null() {
            let cv_x = win_x + ((SHADOW_PAD + 10.0) * scale).round() as i32;
            let cv_y = win_y + ((SHADOW_PAD + HDR_H) * scale).round() as i32;
            let _ = SetWindowPos(
                clip_ov,
                None,
                cv_x,
                cv_y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        if !ed_ov.0.is_null() {
            let ov_x = win_x + ((SHADOW_PAD + 12.0) * scale).round() as i32;
            let ov_y = win_y + ((SHADOW_PAD + 42.0) * scale).round() as i32;
            let _ = SetWindowPos(
                ed_ov,
                None,
                ov_x,
                ov_y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

fn vk_to_calc_token(vk: u16, shift: bool) -> Option<&'static str> {
    match vk {
        0x30..=0x39 if !shift => {
            const D: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
            Some(D[(vk - 0x30) as usize])
        }
        0x60..=0x69 => {
            const N: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
            Some(N[(vk - 0x60) as usize])
        }
        0x35 if shift => Some("%"),
        0x36 if shift => Some("^"),
        0x38 if shift => Some("*"),
        0x39 if shift => Some("("),
        0x30 if shift => Some(")"),
        0x6A => Some("*"),
        0x6B => Some("+"),
        0x6D | 0xBD => Some("-"),
        0x6E | 0xBE => Some("."),
        0x6F | 0xBF => Some("/"),
        0xBB => Some(if shift { "+" } else { "=" }),
        _ => None,
    }
}

unsafe extern "system" fn toolbox_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Mutex<ToolboxInner>;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let mutex = &*ptr;

    match msg {
        WM_CTLCOLOREDIT => {
            let dark = system_is_dark_mode();
            let hdc = windows::Win32::Graphics::Gdi::HDC(wparam.0 as *mut core::ffi::c_void);
            windows::Win32::Graphics::Gdi::SetTextColor(
                hdc,
                windows::Win32::Foundation::COLORREF(if dark { 0x00F9_F5F1 } else { 0x002A_170F }),
            );
            windows::Win32::Graphics::Gdi::SetBkColor(
                hdc,
                windows::Win32::Foundation::COLORREF(if dark { 0x0038_261D } else { 0x00FD_FAF8 }),
            );
            if let Ok(g) = mutex.lock() {
                if !g.edit_bg_brush.0.is_null() {
                    return LRESULT(g.edit_bg_brush.0 as isize);
                }
            }
            return LRESULT(0);
        }
        WM_ACTIVATE => {
            if (wparam.0 & 0xFFFF) != WA_INACTIVE {
                let prev = lparam.0;
                if prev != 0 {
                    if let Ok(mut g) = mutex.lock() {
                        let prev_hw = HWND(prev as *mut core::ffi::c_void);
                        if prev_hw != hwnd
                            && prev_hw != g.clip_overlay_hwnd
                            && prev_hw != g.editor_overlay_hwnd
                        {
                            g.target_hwnd = prev as usize;
                        }
                    }
                }
                return LRESULT(0);
            }
            if (wparam.0 & 0xFFFF) == WA_INACTIVE {
                let other = HWND(lparam.0 as *mut core::ffi::c_void);
                let stay_open = mutex
                    .lock()
                    .map(|g| {
                        is_owned_toolbox_hwnd(
                            hwnd,
                            g.editor_overlay_hwnd,
                            g.clip_overlay_hwnd,
                            other,
                        )
                    })
                    .unwrap_or(false);
                if !stay_open {
                    let should_hide = mutex
                        .lock()
                        .map(|g| g.visible && !g.pinned && g.opened_at.elapsed() >= Duration::from_millis(200))
                        .unwrap_or(false);
                    if should_hide {
                        hide_phrase_editors(mutex);
                        hide_clip_overlay(mutex);
                        if let Ok(mut g) = mutex.lock() {
                            g.visible = false;
                            g.phrase_editing = false;
                            g.clip_clear_confirm_until = None;
                        }
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                }
            }
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            let drag_move = mutex.lock().ok().and_then(|mut g| {
                if g.dragging {
                    let mut pt = POINT::default();
                    let _ = GetCursorPos(&mut pt);
                    let nx = pt.x - g.drag_offset_x;
                    let ny = pt.y - g.drag_offset_y;
                    let scale = g.dpi_scale;
                    let pad_px = (SHADOW_PAD * scale) as i32;
                    g.win_x = nx;
                    g.win_y = ny;
                    g.user_moved = true;
                    g.anchor_x = nx + pad_px;
                    g.anchor_y = ny + pad_px;
                    let ov = if g.phrase_editing { g.editor_overlay_hwnd } else { HWND::default() };
                    let clip_ov = if g.tab == ToolboxTab::Clipboard { g.clip_overlay_hwnd } else { HWND::default() };
                    Some((nx, ny, ov, clip_ov, scale))
                } else {
                    None
                }
            });
            if let Some((nx, ny, ov, clip_ov, scale)) = drag_move {
                let _ = SetWindowPos(hwnd, None, nx, ny, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
                if !ov.0.is_null() {
                    let ov_x = nx + ((SHADOW_PAD + 12.0) * scale).round() as i32;
                    let ov_y = ny + ((SHADOW_PAD + 42.0) * scale).round() as i32;
                    let _ = SetWindowPos(ov, None, ov_x, ov_y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
                }
                if !clip_ov.0.is_null() {
                    let cv_x = nx + ((SHADOW_PAD + 10.0) * scale).round() as i32;
                    let cv_y = ny + ((SHADOW_PAD + HDR_H) * scale).round() as i32;
                    let _ = SetWindowPos(clip_ov, None, cv_x, cv_y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
                }
                return LRESULT(0);
            }
            let mx = (lparam.0 & 0xFFFF) as i16 as f32;
            let my = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let mut changed = false;
            if let Ok(mut g) = mutex.lock() {
                let dx = mx / g.dpi_scale;
                let dy = my / g.dpi_scale;
                let found = g.hits.iter().rposition(|h| h.contains(dx, dy));
                if found != g.hover_idx {
                    g.hover_idx = found;
                    changed = true;
                }
            }
            if changed {
                render_toolbox_window(hwnd, mutex);
            }
            return LRESULT(0);
        }
        WM_LBUTTONUP | WM_CAPTURECHANGED => {
            let was_dragging = mutex
                .lock()
                .map(|mut g| {
                    let d = g.dragging;
                    g.dragging = false;
                    d
                })
                .unwrap_or(false);
            if was_dragging && msg == WM_LBUTTONUP {
                let _ = ReleaseCapture();
            }
            return LRESULT(0);
        }
        WM_MOUSELEAVE_MSG => {
            if let Ok(mut g) = mutex.lock() {
                g.hover_idx = None;
            }
            render_toolbox_window(hwnd, mutex);
            return LRESULT(0);
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as f32 / 120.0;
            let mut changed = false;
            if let Ok(mut g) = mutex.lock() {
                if g.max_scroll > 0.0 && !g.phrase_editing {
                    let next = (g.scroll_y - delta * 36.0).clamp(0.0, g.max_scroll);
                    if (next - g.scroll_y).abs() > 0.5 {
                        g.scroll_y = next;
                        changed = true;
                    }
                }
            }
            if changed {
                render_toolbox_window(hwnd, mutex);
            }
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let mx = (lparam.0 & 0xFFFF) as i16 as f32;
            let my = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let hit = mutex.lock().ok().and_then(|g| {
                let dx = mx / g.dpi_scale;
                let dy = my / g.dpi_scale;
                g.hits.iter().rev().find(|h| h.contains(dx, dy)).cloned()
            });
            let Some(hit) = hit else {
                // Clicking any non-button area (header title bar / card background) starts dragging.
                if let Ok(mut g) = mutex.lock() {
                    let mut pt = POINT::default();
                    let _ = GetCursorPos(&mut pt);
                    g.dragging = true;
                    g.drag_offset_x = pt.x - g.win_x;
                    g.drag_offset_y = pt.y - g.win_y;
                }
                let _ = SetCapture(hwnd);
                return LRESULT(0);
            };
            match hit.kind {
                TbHitKind::Close => {
                    hide_phrase_editors(mutex);
                    hide_clip_overlay(mutex);
                    if let Ok(mut g) = mutex.lock() {
                        g.visible = false;
                        g.phrase_editing = false;
                        g.clip_clear_confirm_until = None;
                    }
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
                TbHitKind::TogglePin => {
                    if let Ok(mut g) = mutex.lock() {
                        g.pinned = !g.pinned;
                    }
                    render_toolbox_window(hwnd, mutex);
                }
                TbHitKind::CalcKey(val) => {
                    if let Ok(mut g) = mutex.lock() {
                        match val {
                            "C" => g.calc_expr.clear(),
                            "BS" => {
                                g.calc_expr.pop();
                            }
                            "=" => {
                                if !g.calc_expr.trim().is_empty() {
                                    let expr = g.calc_expr.clone();
                                    let rt_arc = g.runtime.clone();
                                    if let Ok(mut rt) = rt_arc.lock() {
                                        if let Ok(item) = rt.toolbox_eval_calc(&expr, true) {
                                            g.calc_result = item.result;
                                            g.calc_is_err = false;
                                        }
                                    };
                                }
                            }
                            s => g.calc_expr.push_str(s),
                        }
                        if val != "=" {
                            recalc(&mut g);
                        }
                    }
                    render_toolbox_window(hwnd, mutex);
                }
                TbHitKind::CalcCopy => {
                    let txt = mutex
                        .lock()
                        .ok()
                        .filter(|g| !g.calc_is_err && !g.calc_expr.trim().is_empty())
                        .map(|g| g.calc_result.clone())
                        .unwrap_or_default();
                    if !txt.is_empty() {
                        let _ = crate::clipboard_watch::set_clipboard_text(&txt);
                    }
                }
                TbHitKind::CalcCommit => {
                    let txt = mutex
                        .lock()
                        .ok()
                        .filter(|g| !g.calc_is_err && !g.calc_expr.trim().is_empty())
                        .map(|g| g.calc_result.clone())
                        .unwrap_or_default();
                    if !txt.is_empty() {
                        commit_and_hide(hwnd, mutex, txt, true);
                    }
                }
                TbHitKind::ClipCommitText(id, txt) => {
                    if let Ok(g) = mutex.lock() {
                        let rt_arc = g.runtime.clone();
                        if let Ok(mut rt) = rt_arc.lock() {
                            rt.toolbox_record_clipboard_use(id);
                        };
                    }
                    commit_and_hide(hwnd, mutex, txt, false);
                }
                TbHitKind::PhraseCommit(txt) | TbHitKind::SymbolCommit(txt) => {
                    commit_and_hide(hwnd, mutex, txt, false);
                }
                TbHitKind::ClipCommitImage(id, png_path) => {
                    if let Ok(g) = mutex.lock() {
                        let rt_arc = g.runtime.clone();
                        if let Ok(mut rt) = rt_arc.lock() {
                            rt.toolbox_record_clipboard_use(id);
                        };
                    }
                    paste_image_and_hide(hwnd, mutex, png_path);
                }
                TbHitKind::ClipPreviewImage(id) => {
                    let info = mutex.lock().ok().map(|g| {
                        (g.settings_port.load(Ordering::Relaxed), (g.data_dir_provider)())
                    });
                    if let Some((port, data_dir)) = info {
                        if port != 0 {
                            let url = format!("http://127.0.0.1:{}/toolbox/image?id={}", port, id);
                            crate::win_settings::open_url_app_window(&url, 1080, 740, &data_dir);
                        }
                    }
                }
                TbHitKind::ClipToggleSettings => {
                    let (open, max_str) = if let Ok(mut g) = mutex.lock() {
                        g.clip_settings_open = !g.clip_settings_open;
                        g.clip_clear_confirm_until = None;
                        g.hover_idx = None;
                        (
                            g.clip_settings_open,
                            g.snapshot.clipboard_settings.max_items.to_string(),
                        )
                    } else {
                        (false, "50".to_string())
                    };
                    render_toolbox_window(hwnd, mutex);
                    ensure_clip_overlay(hwnd, mutex);
                    if open {
                        let m_hw = mutex
                            .lock()
                            .map(|g| g.clip_max_edit_hwnd)
                            .unwrap_or_default();
                        set_edit_string(m_hw, &max_str);
                    }
                }
                TbHitKind::ClipSortMode(mode) => {
                    if let Ok(mut g) = mutex.lock() {
                        let rt_arc = g.runtime.clone();
                        if let Ok(mut rt) = rt_arc.lock() {
                            let mut s = rt.toolbox_clipboard_settings();
                            s.sort_mode = mode;
                            rt.toolbox_set_clipboard_settings(s);
                            g.snapshot = rt.toolbox_snapshot();
                        };
                    }
                    render_toolbox_window(hwnd, mutex);
                }
                TbHitKind::ClipPin(id) => {
                    if let Ok(mut g) = mutex.lock() {
                        let rt_arc = g.runtime.clone();
                        if let Ok(mut rt) = rt_arc.lock() {
                            rt.toolbox_toggle_clipboard_pin(id);
                            g.snapshot = rt.toolbox_snapshot();
                        };
                    }
                    render_toolbox_window(hwnd, mutex);
                }
                TbHitKind::ClipDelete(id) => {
                    if let Ok(mut g) = mutex.lock() {
                        let rt_arc = g.runtime.clone();
                        if let Ok(mut rt) = rt_arc.lock() {
                            rt.toolbox_delete_clipboard_item(id);
                            g.snapshot = rt.toolbox_snapshot();
                        };
                    }
                    render_toolbox_window(hwnd, mutex);
                }
                TbHitKind::ClipClear => {
                    if let Ok(mut g) = mutex.lock() {
                        let confirmed = g
                            .clip_clear_confirm_until
                            .map(|t| t > Instant::now())
                            .unwrap_or(false);
                        if confirmed {
                            let rt_arc = g.runtime.clone();
                            if let Ok(mut rt) = rt_arc.lock() {
                                rt.toolbox_clear_clipboard(false);
                                g.snapshot = rt.toolbox_snapshot();
                            };
                            g.scroll_y = 0.0;
                            g.clip_clear_confirm_until = None;
                        } else {
                            g.clip_clear_confirm_until =
                                Some(Instant::now() + Duration::from_secs(3));
                        }
                    }
                    render_toolbox_window(hwnd, mutex);
                }
                TbHitKind::PhraseAdd => {
                    if let Ok(mut g) = mutex.lock() {
                        g.phrase_editing = true;
                        g.phrase_edit_id = None;
                        g.hover_idx = None;
                    }
                    render_toolbox_window(hwnd, mutex);
                    ensure_phrase_editors(hwnd, mutex);
                    let (t_hw, tr_hw, c_hw) = mutex
                        .lock()
                        .map(|g| (g.title_edit_hwnd, g.trigger_edit_hwnd, g.content_edit_hwnd))
                        .unwrap_or_default();
                    set_edit_string(t_hw, "");
                    set_edit_string(tr_hw, "");
                    set_edit_string(c_hw, "");
                }
                TbHitKind::PhraseEdit(id) => {
                    let found = mutex.lock().ok().and_then(|g| {
                        g.snapshot
                            .phrases
                            .iter()
                            .find(|p| p.id == id)
                            .map(|p| (p.title.clone(), p.trigger.clone(), p.content.clone()))
                    });
                    if let Some((t, tr, c)) = found {
                        if let Ok(mut g) = mutex.lock() {
                            g.phrase_editing = true;
                            g.phrase_edit_id = Some(id);
                            g.hover_idx = None;
                        }
                        render_toolbox_window(hwnd, mutex);
                        ensure_phrase_editors(hwnd, mutex);
                        let (t_hw, tr_hw, c_hw) = mutex
                            .lock()
                            .map(|g| (g.title_edit_hwnd, g.trigger_edit_hwnd, g.content_edit_hwnd))
                            .unwrap_or_default();
                        set_edit_string(t_hw, &t);
                        set_edit_string(tr_hw, &tr);
                        set_edit_string(c_hw, &c);
                    }
                }
                TbHitKind::PhraseCancel => {
                    hide_phrase_editors(mutex);
                    if let Ok(mut g) = mutex.lock() {
                        g.phrase_editing = false;
                        g.phrase_edit_id = None;
                        g.hover_idx = None;
                    }
                    render_toolbox_window(hwnd, mutex);
                    force_foreground_focus(hwnd);
                }
                TbHitKind::PhraseSave => {
                    let (id, t_hw, tr_hw, c_hw, rt_arc) = if let Ok(g) = mutex.lock() {
                        (
                            g.phrase_edit_id,
                            g.title_edit_hwnd,
                            g.trigger_edit_hwnd,
                            g.content_edit_hwnd,
                            g.runtime.clone(),
                        )
                    } else {
                        return LRESULT(0);
                    };
                    let title = get_edit_string(t_hw);
                    let trigger = get_edit_string(tr_hw);
                    let content = get_edit_string(c_hw);
                    if !content.trim().is_empty() {
                        let snap = if let Ok(mut rt) = rt_arc.lock() {
                            let _ = rt.toolbox_upsert_phrase(id, &title, &content, "", &trigger);
                            Some(rt.toolbox_snapshot())
                        } else {
                            None
                        };
                        hide_phrase_editors(mutex);
                        if let Ok(mut g) = mutex.lock() {
                            if let Some(s) = snap {
                                g.snapshot = s;
                            }
                            g.phrase_editing = false;
                            g.phrase_edit_id = None;
                            g.hover_idx = None;
                            ensure_phrase_visible(&mut g);
                        }
                        render_toolbox_window(hwnd, mutex);
                        force_foreground_focus(hwnd);
                    }
                }
                TbHitKind::PhraseDelete(id) => {
                    if let Ok(mut g) = mutex.lock() {
                        let rt_arc = g.runtime.clone();
                        if let Ok(mut rt) = rt_arc.lock() {
                            let _ = rt.toolbox_delete_phrase(id);
                            g.snapshot = rt.toolbox_snapshot();
                        };
                        ensure_phrase_visible(&mut g);
                    }
                    render_toolbox_window(hwnd, mutex);
                }
                TbHitKind::SymbolCat(idx) => {
                    if let Ok(mut g) = mutex.lock() {
                        g.sym_cat_idx = idx;
                        g.scroll_y = 0.0;
                        g.hover_idx = None;
                    }
                    render_toolbox_window(hwnd, mutex);
                }
            }
            return LRESULT(0);
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            if vk == VK_ESCAPE.0 {
                hide_phrase_editors(mutex);
                hide_clip_overlay(mutex);
                let mut hide_main = false;
                if let Ok(mut g) = mutex.lock() {
                    if g.phrase_editing {
                        g.phrase_editing = false;
                        g.phrase_edit_id = None;
                    } else {
                        g.visible = false;
                        g.clip_clear_confirm_until = None;
                        hide_main = true;
                    }
                }
                if hide_main {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                    return LRESULT(0);
                }
                render_toolbox_window(hwnd, mutex);
                force_foreground_focus(hwnd);
                return LRESULT(0);
            }
            let (is_calc, is_phrases_list) = mutex
                .lock()
                .map(|g| (g.tab == ToolboxTab::Calc, g.tab == ToolboxTab::Phrases && !g.phrase_editing))
                .unwrap_or((false, false));
            if is_phrases_list {
                let shift = (GetKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0;
                if vk == VK_DOWN.0 || (vk == VK_TAB.0 && !shift) {
                    let mut changed = false;
                    if let Ok(mut g) = mutex.lock() {
                        let len = g.snapshot.phrases.len();
                        if len > 0 {
                            g.phrase_sel_idx = (g.phrase_sel_idx + 1) % len;
                            ensure_phrase_visible(&mut g);
                            changed = true;
                        }
                    }
                    if changed {
                        render_toolbox_window(hwnd, mutex);
                    }
                    return LRESULT(0);
                }
                if vk == VK_UP.0 || (vk == VK_TAB.0 && shift) {
                    let mut changed = false;
                    if let Ok(mut g) = mutex.lock() {
                        let len = g.snapshot.phrases.len();
                        if len > 0 {
                            g.phrase_sel_idx = (g.phrase_sel_idx + len - 1) % len;
                            ensure_phrase_visible(&mut g);
                            changed = true;
                        }
                    }
                    if changed {
                        render_toolbox_window(hwnd, mutex);
                    }
                    return LRESULT(0);
                }
                if vk == VK_RETURN.0 {
                    let txt = mutex
                        .lock()
                        .ok()
                        .and_then(|g| g.snapshot.phrases.get(g.phrase_sel_idx).map(|p| p.content.clone()));
                    if let Some(content) = txt {
                        commit_and_hide(hwnd, mutex, content, false);
                    }
                    return LRESULT(0);
                }
                return LRESULT(0);
            }
            if is_calc {
                if vk == VK_BACK.0 {
                    if let Ok(mut g) = mutex.lock() {
                        g.calc_expr.pop();
                        recalc(&mut g);
                    }
                    render_toolbox_window(hwnd, mutex);
                    return LRESULT(0);
                }
                if vk == VK_DELETE.0 {
                    if let Ok(mut g) = mutex.lock() {
                        g.calc_expr.clear();
                        recalc(&mut g);
                    }
                    render_toolbox_window(hwnd, mutex);
                    return LRESULT(0);
                }
                if vk == VK_RETURN.0 {
                    let shift = (GetKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0;
                    let ctrl = (GetKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
                    let payload = if let Ok(g) = mutex.lock() {
                        if !g.calc_expr.trim().is_empty() && !g.calc_is_err {
                            let expr = g.calc_expr.trim().to_string();
                            let res = g.calc_result.clone();
                            let rt_arc = g.runtime.clone();
                            if let Ok(mut rt) = rt_arc.lock() {
                                let _ = rt.toolbox_eval_calc(&expr, true);
                            }
                            let out = if ctrl {
                                format!("{}={}", expr, res)
                            } else {
                                res
                            };
                            Some(out)
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some(res) = payload {
                        if shift {
                            let _ = crate::clipboard_watch::set_clipboard_text(&res);
                        } else {
                            commit_and_hide(hwnd, mutex, res, true);
                        }
                    }
                    return LRESULT(0);
                }
                let shift = (GetKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0;
                let ctrl = (GetKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
                if !ctrl {
                    if let Some(tok) = vk_to_calc_token(vk, shift) {
                        if let Ok(mut g) = mutex.lock() {
                            if tok == "=" {
                                if !g.calc_expr.trim().is_empty() {
                                    let expr = g.calc_expr.clone();
                                    let rt_arc = g.runtime.clone();
                                    if let Ok(mut rt) = rt_arc.lock() {
                                        if let Ok(item) = rt.toolbox_eval_calc(&expr, true) {
                                            g.calc_result = item.result;
                                            g.calc_is_err = false;
                                        }
                                    };
                                }
                            } else {
                                g.calc_expr.push_str(tok);
                                recalc(&mut g);
                            }
                            g.suppress_next_char = true;
                        }
                        render_toolbox_window(hwnd, mutex);
                        return LRESULT(0);
                    }
                }
            }
            return LRESULT(0);
        }
        WM_CHAR => {
            let suppressed = mutex
                .lock()
                .map(|mut g| {
                    let s = g.suppress_next_char;
                    g.suppress_next_char = false;
                    s
                })
                .unwrap_or(false);
            if suppressed {
                return LRESULT(0);
            }
            let code = wparam.0 as u32;
            let Some(ch) = char::from_u32(code) else {
                return LRESULT(0);
            };
            let is_calc = mutex.lock().map(|g| g.tab == ToolboxTab::Calc).unwrap_or(false);
            if is_calc
                && (ch.is_ascii_digit()
                    || matches!(
                        ch,
                        '.' | '+' | '-' | '*' | '/' | '(' | ')' | '%' | '^' | '×' | '÷'
                    ))
            {
                if let Ok(mut g) = mutex.lock() {
                    g.calc_expr.push(ch);
                    recalc(&mut g);
                }
                render_toolbox_window(hwnd, mutex);
                return LRESULT(0);
            }
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}
